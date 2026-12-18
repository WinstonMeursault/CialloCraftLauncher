//! Reader and writer for Modrinth `.mrpack` archives.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

const MAX_ENTRIES: usize = 100_000;
pub(crate) const MAX_FILE_SIZE: u64 = 8 * 1024 * 1024 * 1024;
pub(crate) const MAX_TOTAL_SIZE: u64 = 64 * 1024 * 1024 * 1024;
const MAX_MANIFEST_SIZE: u64 = 2 * 1024 * 1024;
const MANIFEST_NAME: &str = "modrinth.index.json";
static TEMP_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum FormatError {
    #[error("invalid Modrinth pack: {0}")]
    Invalid(String),
    #[error("unsupported Modrinth pack: {0}")]
    Unsupported(String),
    #[error("unsafe pack path `{0}`")]
    UnsafePath(String),
    #[error("invalid download URL `{url}`: {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("pack size limit exceeded: {0}")]
    TooLarge(String),
    #[error("archive contains duplicate or case-colliding path `{0}`")]
    Collision(String),
    #[error("output already exists: {0}")]
    Exists(String),
    #[error("operation cancelled")]
    Cancelled,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("ZIP error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("manifest JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub format_version: u32,
    pub game: String,
    pub version_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub files: Vec<PackFile>,
    pub dependencies: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackFile {
    pub path: String,
    pub hashes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Environment>,
    pub downloads: Vec<String>,
    pub file_size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Environment {
    pub client: EnvironmentValue,
    pub server: EnvironmentValue,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvironmentValue {
    Required,
    Optional,
    Unsupported,
}

#[derive(Debug)]
pub struct PackArchive {
    pub manifest: Manifest,
    /// Files from `overrides/` with `client-overrides/` already layered on top.
    pub overrides: BTreeMap<String, PathBuf>,
    pub(crate) skipped_root_files: Vec<String>,
    _temporary: tempfile::TempDir,
}

impl Manifest {
    pub fn validate(&self) -> Result<(), FormatError> {
        if self.format_version != 1 {
            return Err(FormatError::Unsupported(format!(
                "formatVersion {} (only version 1 is supported)",
                self.format_version
            )));
        }
        if self.game != "minecraft" {
            return Err(FormatError::Unsupported(format!("game `{}`", self.game)));
        }
        if self.version_id.trim().is_empty() {
            return Err(FormatError::Invalid("versionId must not be blank".into()));
        }
        if self.name.trim().is_empty() {
            return Err(FormatError::Invalid("name must not be blank".into()));
        }
        let minecraft = self
            .dependencies
            .get("minecraft")
            .ok_or_else(|| FormatError::Invalid("dependencies.minecraft is required".into()))?;
        if minecraft.trim().is_empty() {
            return Err(FormatError::Invalid(
                "dependencies.minecraft must not be blank".into(),
            ));
        }
        let loaders = ["fabric-loader", "quilt-loader", "forge", "neoforge"];
        let mut loader_count = 0;
        for (key, value) in &self.dependencies {
            if key != "minecraft" && !loaders.contains(&key.as_str()) {
                return Err(FormatError::Unsupported(format!("dependency `{key}`")));
            }
            if value.trim().is_empty() {
                return Err(FormatError::Invalid(format!(
                    "dependency `{key}` must not be blank"
                )));
            }
            if key != "minecraft" {
                loader_count += 1;
            }
        }
        if loader_count > 1 {
            return Err(FormatError::Invalid(
                "at most one mod loader dependency is allowed".into(),
            ));
        }

        let mut seen = HashSet::new();
        let mut download_size = 0u64;
        for file in &self.files {
            validate_content_path(&file.path)?;
            if file.file_size > MAX_FILE_SIZE {
                return Err(FormatError::TooLarge(format!(
                    "{} (8 GiB maximum)",
                    file.path
                )));
            }
            download_size = download_size
                .checked_add(file.file_size)
                .ok_or_else(|| FormatError::TooLarge("downloads total (64 GiB maximum)".into()))?;
            if download_size > MAX_TOTAL_SIZE {
                return Err(FormatError::TooLarge(
                    "downloads total (64 GiB maximum)".into(),
                ));
            }
            let key = file.path.to_lowercase();
            if !seen.insert(key) {
                return Err(FormatError::Collision(file.path.clone()));
            }
            for (algorithm, length) in [("sha1", 40), ("sha512", 128)] {
                let digest = file.hashes.get(algorithm).ok_or_else(|| {
                    FormatError::Invalid(format!("{} is missing {algorithm}", file.path))
                })?;
                if digest.len() != length || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(FormatError::Invalid(format!(
                        "{} has an invalid {algorithm} hash",
                        file.path
                    )));
                }
            }
            if file.downloads.is_empty() {
                return Err(FormatError::Invalid(format!(
                    "{} has no download URLs",
                    file.path
                )));
            }
            for url in &file.downloads {
                validate_https_url(url)?;
            }
        }
        validate_file_tree(self.files.iter().map(|f| f.path.as_str()))
    }
}

impl PackFile {
    pub fn client_required(&self, include_optional: bool) -> bool {
        match self.env.as_ref().map(|e| e.client) {
            None | Some(EnvironmentValue::Required) => true,
            Some(EnvironmentValue::Optional) => include_optional,
            Some(EnvironmentValue::Unsupported) => false,
        }
    }
}

/// Validate a path that will be written into an instance directory.
pub fn validate_content_path(path: &str) -> Result<(), FormatError> {
    if include_override(path, None)? {
        Ok(())
    } else {
        Err(FormatError::UnsafePath(path.to_owned()))
    }
}

/// Only embedded extras may be skipped. Manifest downloads and receipts require valid content.
pub(crate) fn include_override(
    path: &str,
    context: Option<&crate::TaskContext>,
) -> Result<bool, FormatError> {
    let unsafe_path = || FormatError::UnsafePath(path.to_owned());
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains(':')
        || path.contains('\0')
        || path
            .chars()
            .any(|c| c.is_control() || "<>\"|?*".contains(c))
    {
        return Err(unsafe_path());
    }
    let parts: Vec<_> = path.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == ".." || p.ends_with('.') || p.ends_with(' '))
    {
        return Err(unsafe_path());
    }
    for part in &parts {
        let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
        if matches!(
            stem.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        ) {
            return Err(unsafe_path());
        }
    }
    let first = parts[0].to_ascii_lowercase();
    let allowed_dir = [
        "mods",
        "resourcepacks",
        "shaderpacks",
        "config",
        "defaultconfigs",
        "datapacks",
        "saves",
        "kubejs",
        "schematics",
        "customskinloader",
        "hotai",
    ];
    let allowed_root_file = [
        "options.txt",
        "servers.dat",
        "servers.dat_old",
        "servers.dat_new",
        "optionsof.txt",
        "optionsshaders.txt",
        "usercache.json",
        "realms_persistence.json",
    ];
    if matches!(
        path.to_ascii_lowercase().as_str(),
        "pcl/setup.ini" | "pcl/config.json"
    ) {
        return skip_extra(path, context);
    }
    if first == "assets" || (parts.len() > 1 && !allowed_dir.contains(&first.as_str())) {
        return Err(unsafe_path());
    }
    let forbidden = [
        ".ccl",
        ".minecraft",
        "libraries",
        "versions",
        "logs",
        "crash-reports",
        "runtime",
        "natives",
        "launcher_profiles.json",
        "launcher_accounts.json",
        "accounts.json",
        "credentials",
        "scripts",
    ];
    if parts
        .iter()
        .any(|p| forbidden.contains(&p.to_ascii_lowercase().as_str()))
    {
        return Err(unsafe_path());
    }
    if parts.len() == 1 && !allowed_root_file.contains(&first.as_str()) {
        let extension = first.rsplit_once('.').map_or("", |(_, ext)| ext);
        if first.starts_with('.')
            || first.starts_with("launcher")
            || first.starts_with("hmcl")
            || first.starts_with("ccl.")
            || matches!(
                first.as_str(),
                "instance.cfg"
                    | "mmc-pack.json"
                    | "version.json"
                    | "manifest.json"
                    | "modrinth.index.json"
                    | "profiles.json"
                    | "config.json"
                    | "servers.json"
            )
            || [
                "account",
                "credential",
                "password",
                "token",
                "secret",
                "authlib",
            ]
            .iter()
            .any(|key| first.contains(key))
            || matches!(
                extension,
                "exe"
                    | "dll"
                    | "jar"
                    | "bat"
                    | "cmd"
                    | "com"
                    | "ps1"
                    | "sh"
                    | "command"
                    | "js"
                    | "vbs"
                    | "py"
                    | "so"
                    | "dylib"
                    | "lnk"
            )
        {
            return Err(unsafe_path());
        }
        let state_json = matches!(extension, "json" | "json5")
            && first.rsplit_once('.').is_some_and(|(stem, _)| {
                ["state", "config", "settings", "options", "preferences"]
                    .iter()
                    .any(|suffix| stem.ends_with(suffix))
            });
        if !state_json && !matches!(extension, "cfg" | "toml" | "ini" | "properties") {
            return skip_extra(path, context);
        }
    }
    Ok(true)
}

fn skip_extra(path: &str, context: Option<&crate::TaskContext>) -> Result<bool, FormatError> {
    if let Some(ctx) = context {
        ctx.emit(crate::TaskEvent::Log {
            stream: "stderr".into(),
            line: format!("Skipping pack extra: {path}"),
        })
        .map_err(|_| FormatError::Cancelled)?;
    }
    Ok(false)
}

pub(crate) const PACK_HOSTS: &[&str] = &[
    "cdn.modrinth.com",
    "github.com",
    "raw.githubusercontent.com",
    "gitlab.com",
    "edge.forgecdn.net",
    "mediafilez.forgecdn.net",
];

/// Validate URL syntax and HTTPS policy. Explicit extra hosts are exact host matches.
pub fn validate_download_url(url: &str, extra_hosts: &[String]) -> Result<(), FormatError> {
    let invalid = |reason: &str| FormatError::InvalidUrl {
        url: url.to_owned(),
        reason: reason.to_owned(),
    };
    let parsed = validate_https_url(url)?;
    let host = parsed
        .host_str()
        .ok_or_else(|| invalid("host is missing"))?
        .to_ascii_lowercase();
    if !PACK_HOSTS.contains(&host.as_str())
        && !extra_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host))
    {
        return Err(invalid("host is not in the download allowlist"));
    }
    Ok(())
}

fn validate_https_url(url: &str) -> Result<reqwest::Url, FormatError> {
    let invalid = |reason: &str| FormatError::InvalidUrl {
        url: url.to_owned(),
        reason: reason.to_owned(),
    };
    if url
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(invalid(
            "spaces and control characters must be percent-encoded",
        ));
    }
    let parsed = reqwest::Url::parse(url).map_err(|e| invalid(&e.to_string()))?;
    if parsed.scheme() != "https" {
        return Err(invalid("HTTPS is required"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid("userinfo is not allowed"));
    }
    if parsed.host_str().is_none() {
        return Err(invalid("host is missing"));
    }
    Ok(parsed)
}

pub fn read_pack(path: &Path) -> Result<PackArchive, FormatError> {
    read_pack_with_context(path, None)
}

pub(crate) fn read_pack_with_context(
    path: &Path,
    context: Option<&crate::TaskContext>,
) -> Result<PackArchive, FormatError> {
    read_pack_inner(path, context, true)
}

pub(crate) fn inspect_pack(path: &Path) -> Result<Manifest, FormatError> {
    Ok(inspect_with_skips(path)?.0)
}

pub(crate) fn inspect_with_skips(path: &Path) -> Result<(Manifest, Vec<String>), FormatError> {
    let pack = read_pack_inner(path, None, false)?;
    Ok((pack.manifest, pack.skipped_root_files))
}

fn read_pack_inner(
    path: &Path,
    context: Option<&crate::TaskContext>,
    extract: bool,
) -> Result<PackArchive, FormatError> {
    let file = fs::File::open(path)?;
    let mut zip = ZipArchive::new(file)?;
    if zip.len() > MAX_ENTRIES {
        return Err(FormatError::Invalid("archive has too many entries".into()));
    }
    let temporary = tempfile::tempdir()?;
    let mut names = HashSet::new();
    let mut total = 0u64;
    let mut manifest_bytes = None;
    let mut overrides = BTreeMap::new();
    let mut client_overrides = BTreeMap::new();
    let mut skipped_root_files = Vec::new();
    for i in 0..zip.len() {
        let entry = zip.by_index(i)?;
        let name = entry.name()?.into_owned();
        let is_dir = entry.is_dir();
        let clean = name.strip_suffix('/').unwrap_or(&name);
        if clean.is_empty()
            || clean.starts_with('/')
            || clean.contains('\\')
            || clean.contains(':')
            || clean
                .split('/')
                .any(|p| p.is_empty() || p == "." || p == "..")
        {
            return Err(FormatError::UnsafePath(name));
        }
        let folded = clean.to_lowercase();
        if !names.insert(folded.clone()) {
            return Err(FormatError::Collision(name));
        }
        if let Some(mode) = entry.unix_mode()
            && mode & 0o170000 == 0o120000
        {
            return Err(FormatError::Invalid(format!(
                "symbolic link entry `{name}` is forbidden"
            )));
        }
        let size = entry.size();
        if !is_dir && size > MAX_FILE_SIZE {
            return Err(FormatError::TooLarge(format!("{name} (8 GiB maximum)")));
        }
        total = total
            .checked_add(size)
            .ok_or_else(|| FormatError::TooLarge(name.clone()))?;
        if total > MAX_TOTAL_SIZE {
            return Err(FormatError::TooLarge(
                "archive total (64 GiB maximum)".into(),
            ));
        }
        if is_dir {
            continue;
        }
        if name == MANIFEST_NAME {
            if size > MAX_MANIFEST_SIZE {
                return Err(FormatError::TooLarge("manifest (2 MiB maximum)".into()));
            }
            let mut data = Vec::new();
            entry.take(MAX_MANIFEST_SIZE + 1).read_to_end(&mut data)?;
            if data.len() as u64 != size {
                return Err(FormatError::Invalid(format!(
                    "entry `{name}` has inconsistent size"
                )));
            }
            manifest_bytes = Some(data);
        } else {
            let (relative, layer) = if let Some(relative) = name.strip_prefix("overrides/") {
                (relative, 0)
            } else if let Some(relative) = name.strip_prefix("client-overrides/") {
                (relative, 1)
            } else if let Some(relative) = name.strip_prefix("server-overrides/") {
                (relative, 2)
            } else {
                return Err(FormatError::Invalid(format!(
                    "unexpected archive entry `{name}`"
                )));
            };
            if !include_override(relative, context)? {
                if layer != 2 {
                    skipped_root_files.push(relative.to_owned());
                }
                continue;
            }
            if layer != 2 {
                let target = temporary.path().join(i.to_string());
                if extract {
                    extract_file(entry, &target, size, context)?;
                }
                if layer == 0 {
                    overrides.insert(relative.to_owned(), target);
                } else {
                    client_overrides.insert(relative.to_owned(), target);
                }
            }
        }
    }
    let manifest: Manifest = serde_json::from_slice(
        &manifest_bytes
            .ok_or_else(|| FormatError::Invalid("missing root modrinth.index.json".into()))?,
    )?;
    manifest.validate()?;
    let download_size = manifest.files.iter().try_fold(0u64, |total, file| {
        total
            .checked_add(file.file_size)
            .ok_or_else(|| FormatError::TooLarge("archive total (64 GiB maximum)".into()))
    })?;
    if total
        .checked_add(download_size)
        .is_none_or(|size| size > MAX_TOTAL_SIZE)
    {
        return Err(FormatError::TooLarge(
            "archive total (64 GiB maximum)".into(),
        ));
    }
    validate_override_collisions(&overrides, &client_overrides)?;
    overrides.extend(client_overrides);
    validate_combined_tree(&manifest, &overrides)?;
    Ok(PackArchive {
        manifest,
        overrides,
        skipped_root_files,
        _temporary: temporary,
    })
}

pub fn write_pack(
    path: &Path,
    manifest: &Manifest,
    overrides: &BTreeMap<String, PathBuf>,
) -> Result<(), FormatError> {
    write_pack_with_context(path, manifest, overrides, None)
}

pub(crate) fn write_pack_with_context(
    path: &Path,
    manifest: &Manifest,
    overrides: &BTreeMap<String, PathBuf>,
    context: Option<&crate::TaskContext>,
) -> Result<(), FormatError> {
    manifest.validate()?;
    validate_combined_tree(manifest, overrides)?;
    validate_file_tree(overrides.keys().map(String::as_str))?;
    let mut total = 0u64;
    for (name, data) in overrides {
        validate_content_path(name)?;
        if fs::metadata(data)?.len() > MAX_FILE_SIZE {
            return Err(FormatError::TooLarge(format!("{name} (8 GiB maximum)")));
        }
        total += fs::metadata(data)?.len();
    }
    let download_size: u64 = manifest.files.iter().map(|file| file.file_size).sum();
    if overrides.len() + 1 > MAX_ENTRIES || total + download_size > MAX_TOTAL_SIZE {
        return Err(FormatError::TooLarge(
            "archive total (64 GiB maximum)".into(),
        ));
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if total > fs2::available_space(parent)? {
        return Err(FormatError::Invalid(
            "insufficient disk space to write pack".into(),
        ));
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| FormatError::Invalid("output path has no file name".into()))?
        .to_string_lossy();
    let mut temp_path = None;
    let mut temp_file = None;
    for _ in 0..16 {
        let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), id));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                temp_path = Some(candidate);
                temp_file = Some(file);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let temp_path = temp_path
        .ok_or_else(|| FormatError::Invalid("could not allocate temporary output".into()))?;
    let result = (|| -> Result<(), FormatError> {
        let mut writer = ZipWriter::new(temp_file.take().expect("temporary file allocated"));
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let manifest_bytes = serde_json::to_vec_pretty(manifest)?;
        if manifest_bytes.len() as u64 > MAX_MANIFEST_SIZE {
            return Err(FormatError::TooLarge("manifest (2 MiB maximum)".into()));
        }
        writer.start_file(MANIFEST_NAME, options)?;
        writer.write_all(&manifest_bytes)?;
        for (name, data) in overrides {
            let source = fs::File::open(data)?;
            let size = source.metadata()?.len();
            writer.start_file(
                format!("overrides/{name}"),
                options.large_file(size > u32::MAX as u64),
            )?;
            stream_exact(source, &mut writer, size, context)?;
        }
        let file = writer.finish()?;
        file.sync_all()?;
        match fs::hard_link(&temp_path, path) {
            Ok(()) => {
                fs::remove_file(&temp_path)?;
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(FormatError::Exists(path.display().to_string()))
            }
            Err(e) => Err(e.into()),
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// Copy with bounded memory and verify both truncated and oversized ZIP payloads.
pub(crate) fn stream_exact(
    mut source: impl Read,
    mut target: impl Write,
    size: u64,
    context: Option<&crate::TaskContext>,
) -> Result<(), FormatError> {
    if size > MAX_FILE_SIZE {
        return Err(FormatError::TooLarge("file (8 GiB maximum)".into()));
    }
    let mut remaining = size;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if context.is_some_and(|ctx| ctx.cancellation.is_cancelled()) {
            return Err(FormatError::Cancelled);
        }
        let length = buffer.len().min(remaining.saturating_add(1) as usize);
        let read = source.read(&mut buffer[..length])?;
        if read == 0 {
            if remaining != 0 {
                return Err(FormatError::Invalid("entry has inconsistent size".into()));
            }
            return Ok(());
        }
        if read as u64 > remaining {
            return Err(FormatError::Invalid("entry has inconsistent size".into()));
        }
        target.write_all(&buffer[..read])?;
        remaining -= read as u64;
    }
}

pub(crate) fn extract_file(
    source: impl Read,
    path: &Path,
    size: u64,
    context: Option<&crate::TaskContext>,
) -> Result<(), FormatError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if size > fs2::available_space(parent)? {
        return Err(FormatError::Invalid(format!(
            "insufficient disk space to extract {} (requires {size} bytes)",
            path.display()
        )));
    }
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let result = stream_exact(source, file, size, context);
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

fn validate_file_tree<'a>(paths: impl Iterator<Item = &'a str>) -> Result<(), FormatError> {
    let mut nodes = HashMap::<String, (String, bool)>::new();
    for path in paths {
        let parts: Vec<_> = path.split('/').collect();
        for i in 1..=parts.len() {
            let prefix = parts[..i].join("/");
            let folded = prefix.to_lowercase();
            let is_file = i == parts.len();
            if let Some((previous, was_file)) = nodes.get(&folded) {
                if previous != &prefix || *was_file || is_file {
                    return Err(FormatError::Collision(path.to_owned()));
                }
            } else {
                nodes.insert(folded, (prefix, is_file));
            }
        }
    }
    Ok(())
}

fn validate_combined_tree<T>(
    manifest: &Manifest,
    overrides: &BTreeMap<String, T>,
) -> Result<(), FormatError> {
    let paths: HashSet<&str> = manifest
        .files
        .iter()
        .map(|f| f.path.as_str())
        .chain(overrides.keys().map(String::as_str))
        .collect();
    validate_file_tree(paths.into_iter())
}

fn validate_override_collisions(
    a: &BTreeMap<String, PathBuf>,
    b: &BTreeMap<String, PathBuf>,
) -> Result<(), FormatError> {
    let mut keys: HashMap<String, String> =
        a.keys().map(|s| (s.to_lowercase(), s.clone())).collect();
    for key in b.keys() {
        if let Some(previous) = keys.get(&key.to_lowercase()) {
            if previous != key {
                return Err(FormatError::Collision(key.clone()));
            }
        } else {
            keys.insert(key.to_lowercase(), key.clone());
        }
    }
    let merged: HashSet<&str> = a.keys().chain(b.keys()).map(String::as_str).collect();
    validate_file_tree(merged.into_iter())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn manifest(files: Vec<PackFile>) -> Manifest {
        Manifest {
            format_version: 1,
            game: "minecraft".into(),
            version_id: "v1".into(),
            name: "Pack".into(),
            summary: None,
            files,
            dependencies: [("minecraft".into(), "1.20.1".into())].into(),
        }
    }
    fn pack_file(path: &str) -> PackFile {
        PackFile {
            path: path.into(),
            hashes: [
                ("sha1".into(), "a".repeat(40)),
                ("sha512".into(), "b".repeat(128)),
            ]
            .into(),
            env: None,
            downloads: vec!["https://cdn.modrinth.com/data/a.jar".into()],
            file_size: 1,
        }
    }
    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in entries {
            writer
                .start_file(*name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn rejects_directory_case_aliases_and_cross_layer_file_parents() {
        assert!(validate_file_tree(["config/Foo/a", "config/foo/b"].into_iter()).is_err());
        for files in [["config/a/b", "config/a"], ["config/a", "config/a/b"]] {
            assert!(validate_file_tree(files.into_iter()).is_err());
        }
        let m = manifest(vec![pack_file("config/a")]);
        let overrides = [("config/a/b".into(), b"data".to_vec())].into();
        assert!(validate_combined_tree(&m, &overrides).is_err());
        let legal = [("config/a".into(), b"replacement".to_vec())].into();
        assert!(validate_combined_tree(&m, &legal).is_ok());
    }

    #[test]
    fn root_extras_never_bypass_sensitive_or_required_path_checks() {
        for name in [
            "TrashSlotSaveState.json",
            "MyModConfig.JSON",
            "mod.toml",
            "mod.ini",
            "mod.cfg",
            "mod.properties",
            "modSettings.json5",
        ] {
            assert!(validate_content_path(name).is_ok(), "{name}");
        }
        for name in [
            "../x.json",
            "CON.cfg",
            "accounts.json",
            "HMCLAccounts.json",
            "launcher_profiles.json",
            "authTokenConfig.json",
            ".ccl",
            "hmclversion.cfg",
            "run.PS1",
            "launch.sh",
            "run.cmd",
            "scripts/start.sh",
        ] {
            assert!(include_override(name, None).is_err(), "{name}");
        }
        for name in ["notes.txt", "1.21.1.json", "misc.bin"] {
            assert!(!include_override(name, None).unwrap());
            assert!(validate_content_path(name).is_err());
            assert!(manifest(vec![pack_file(name)]).validate().is_err());
        }
    }

    #[test]
    fn validates_path_policy_and_windows_names() {
        for path in [
            "../mods/a.jar",
            "/mods/a.jar",
            "C:/mods/a.jar",
            "mods\\a.jar",
            "mods/CON.txt",
            "logs/latest.log",
            "scripts/run.sh",
            "mods/a. ",
            "mods/a?.jar",
            "config/a\u{1f}b",
        ] {
            assert!(validate_content_path(path).is_err(), "{path}");
        }
        assert!(validate_content_path("mods/a.jar").is_ok());
        assert!(validate_content_path("options.txt").is_ok());
    }

    #[test]
    fn validates_dependencies_hashes_and_environment_selection() {
        let mut m = manifest(vec![pack_file("mods/a.jar")]);
        m.dependencies.insert("quilt-loader".into(), "0.20".into());
        assert!(m.validate().is_ok());
        let mut m = manifest(vec![pack_file("mods/a.jar")]);
        m.dependencies.insert("forge".into(), "47".into());
        m.dependencies.insert("neoforge".into(), "20".into());
        assert!(m.validate().is_err());
        let mut file = pack_file("mods/optional.jar");
        file.env = Some(Environment {
            client: EnvironmentValue::Optional,
            server: EnvironmentValue::Required,
        });
        assert!(!file.client_required(false));
        assert!(file.client_required(true));
        file.env.as_mut().unwrap().client = EnvironmentValue::Unsupported;
        assert!(!file.client_required(true));
    }

    #[test]
    fn url_policy_allows_custom_https_host_explicitly() {
        assert!(validate_download_url("http://github.com/a", &[]).is_err());
        assert!(validate_download_url("https://evil.example/a", &[]).is_err());
        assert!(validate_download_url("https://mods.example/a", &["mods.example".into()]).is_ok());
        let mut custom = manifest(vec![pack_file("mods/a.jar")]);
        custom.files[0].downloads = vec!["https://mods.example/a".into()];
        assert!(custom.validate().is_ok());
    }

    #[test]
    fn rejects_archive_traversal_and_case_collisions() {
        let json = serde_json::to_vec(&manifest(vec![])).unwrap();
        let malicious = make_zip(&[(MANIFEST_NAME, &json), ("overrides/../mods/a", b"x")]);
        assert!(read_pack_bytes(&malicious).is_err());
        let collision = make_zip(&[
            (MANIFEST_NAME, &json),
            ("overrides/config/A.txt", b"a"),
            ("overrides/config/a.txt", b"b"),
        ]);
        assert!(matches!(
            read_pack_bytes(&collision),
            Err(FormatError::Collision(_))
        ));
    }

    #[test]
    fn client_layer_wins_and_server_layer_is_validated_but_ignored() {
        let json = serde_json::to_vec(&manifest(vec![])).unwrap();
        let bytes = make_zip(&[
            (MANIFEST_NAME, &json),
            ("overrides/options.txt", b"base"),
            ("client-overrides/options.txt", b"client"),
            ("server-overrides/options.txt", b"server"),
        ]);
        // Same path in layers is a valid replacement.
        let archive = read_pack_bytes(&bytes).unwrap();
        assert_eq!(
            fs::read(&archive.overrides["options.txt"]).unwrap(),
            b"client"
        );
    }

    #[test]
    fn streamed_extraction_rejects_mismatches_cancels_and_removes_partial_files() {
        use crate::{CancellationToken, TaskContext};
        use std::io::Cursor;
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("partial");
        for (bytes, size) in [(vec![1], 2), (vec![1, 2], 1)] {
            assert!(extract_file(Cursor::new(bytes), &target, size, None).is_err());
            assert!(!target.exists());
        }
        struct CancellingReader(crate::CancellationToken);
        impl Read for CancellingReader {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                assert!(bytes.len() <= 64 * 1024);
                bytes.fill(7);
                self.0.cancel();
                Ok(bytes.len())
            }
        }
        let token = CancellationToken::default();
        let context = TaskContext::new(token.clone(), std::sync::Arc::new(|_| {}));
        assert!(matches!(
            extract_file(CancellingReader(token), &target, 256 * 1024, Some(&context)),
            Err(FormatError::Cancelled)
        ));
        assert!(!target.exists());
        let available = fs2::available_space(directory.path()).unwrap();
        let error = extract_file(Cursor::new([]), &target, available + 1, None).unwrap_err();
        assert!(error.to_string().contains("insufficient disk space"));
        assert!(!target.exists());
    }

    #[test]
    fn oversized_modrinth_manifest_is_rejected_and_temporary_overrides_are_owned() {
        let bytes = make_zip(&[(MANIFEST_NAME, &vec![b' '; MAX_MANIFEST_SIZE as usize + 1])]);
        assert!(matches!(
            read_pack_bytes(&bytes),
            Err(FormatError::TooLarge(_))
        ));
        let json = serde_json::to_vec(&manifest(vec![])).unwrap();
        let bytes = make_zip(&[(MANIFEST_NAME, &json), ("overrides/options.txt", b"data")]);
        let pack = read_pack_bytes(&bytes).unwrap();
        let path = pack.overrides["options.txt"].clone();
        assert_eq!(fs::read(&path).unwrap(), b"data");
        drop(pack);
        assert!(!path.exists());
    }

    #[test]
    fn writer_roundtrips_and_never_overwrites() {
        let dir = std::env::temp_dir().join(format!(
            "mrpack-test-{}",
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pack.mrpack");
        let source = dir.join("source.txt");
        fs::write(&source, b"ok").unwrap();
        let overrides = [("options.txt".into(), source)].into();
        write_pack(&path, &manifest(vec![pack_file("mods/a.jar")]), &overrides).unwrap();
        assert!(matches!(
            write_pack(&path, &manifest(vec![]), &BTreeMap::new()),
            Err(FormatError::Exists(_))
        ));
        let loaded = read_pack(&path).unwrap();
        assert_eq!(fs::read(&loaded.overrides["options.txt"]).unwrap(), b"ok");
        fs::remove_dir_all(dir).unwrap();
    }

    fn read_pack_bytes(bytes: &[u8]) -> Result<PackArchive, FormatError> {
        let path = std::env::temp_dir().join(format!(
            "mrpack-read-{}.zip",
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, bytes)?;
        let result = read_pack(&path);
        let _ = fs::remove_file(path);
        result
    }
}
