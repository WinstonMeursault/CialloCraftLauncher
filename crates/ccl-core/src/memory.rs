//! Launch-time heap budgeting. No background sampling and no swap-as-RAM accounting.
use crate::config::{MAX_LAUNCH_MEMORY_MB, MIN_LAUNCH_MEMORY_MB};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{path::Path, str::FromStr};

const MIB: u64 = 1024 * 1024;

/// JSON/config/IPC accepts "auto" or an integer MiB limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MemoryPolicy {
    Auto(AutoMemory),
    Manual(u32),
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutoMemory {
    #[default]
    Auto,
}
impl Default for MemoryPolicy {
    fn default() -> Self {
        Self::AUTO
    }
}
impl MemoryPolicy {
    pub const AUTO: Self = Self::Auto(AutoMemory::Auto);
    pub fn validate(self) -> Result<(), String> {
        if let Self::Manual(mb) = self
            && !(MIN_LAUNCH_MEMORY_MB..=MAX_LAUNCH_MEMORY_MB).contains(&mb)
        {
            return Err(format!(
                "memory must be auto or {MIN_LAUNCH_MEMORY_MB}..={MAX_LAUNCH_MEMORY_MB} MiB"
            ));
        }
        Ok(())
    }
}
impl FromStr for MemoryPolicy {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let policy = if value == "auto" {
            Self::AUTO
        } else {
            Self::Manual(
                value
                    .parse()
                    .map_err(|_| "memory must be auto or an integer MiB limit".to_owned())?,
            )
        };
        policy.validate()?;
        Ok(policy)
    }
}

/// Bytes, not KiB; available includes reclaimable physical memory, never swap.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MemorySnapshot {
    pub total_bytes: u64,
    pub available_bytes: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pressure {
    Normal,
    Elevated,
    Critical,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoryDecision {
    pub policy: MemoryPolicy,
    pub max_memory_mb: u32,
    pub snapshot: Option<MemorySnapshot>,
    pub fallback: bool,
    pub warning: Option<String>,
    pub minecraft: String,
    pub mod_count: u32,
    pub demand_mb: u32,
    pub cap_mb: u32,
    pub pressure: Pressure,
}

impl MemoryDecision {
    pub fn description(&self) -> String {
        if matches!(self.policy, MemoryPolicy::Manual(_)) {
            return format!("Manual Java heap: {} MiB", self.max_memory_mb);
        }
        let (total, available) = self
            .snapshot
            .map(|s| (s.total_bytes / MIB, s.available_bytes / MIB))
            .unwrap_or_default();
        format!(
            "Auto heap: Minecraft {}, {} mod JARs, demand {} MiB, total {total} MiB, available {available} MiB, cap {} MiB, pressure {:?}, heap {} MiB{}",
            self.minecraft,
            self.mod_count,
            self.demand_mb,
            self.cap_mb,
            self.pressure,
            self.max_memory_mb,
            if self.fallback {
                " (detection fallback)"
            } else {
                ""
            }
        )
    }
}

fn demand(version: &str, count: u32) -> u32 {
    let mut parts = version.split(['.', '-']);
    let base = match (
        parts.next(),
        parts.next().and_then(|s| s.parse::<u32>().ok()),
    ) {
        (Some("1"), Some(0..=7)) => 1024,
        (Some("1"), Some(8..=12)) => 1536,
        (Some("1"), Some(13..=16)) => 2048,
        (Some("1"), Some(17..=19)) => 2560,
        _ => 3072,
    };
    let mut remaining = count;
    let mut budget: u32 = base;
    for (width, cost) in [(50, 20), (100, 16), (150, 12), (200, 8), (u32::MAX, 4)] {
        let n = remaining.min(width);
        budget = budget.saturating_add(n.saturating_mul(cost));
        remaining -= n;
    }
    budget
}

fn enabled_mods(directory: &Path) -> u32 {
    std::fs::read_dir(directory.join("mods"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
                && entry.path().is_file()
        })
        .count() as u32
}

fn pressure_from_available(snapshot: MemorySnapshot) -> Pressure {
    let available = snapshot.available_bytes / MIB;
    let total = snapshot.total_bytes / MIB;
    if available < 1024 || available * 10 < total {
        Pressure::Critical
    } else if available * 5 < total {
        Pressure::Elevated
    } else {
        Pressure::Normal
    }
}

fn system_pressure(snapshot: MemorySnapshot) -> Pressure {
    #[cfg(target_os = "macos")]
    {
        let mut level = 0i32;
        let mut size = std::mem::size_of_val(&level);
        // SAFETY: sysctl writes at most the supplied integer buffer length.
        if unsafe {
            libc::sysctlbyname(
                c"kern.memorystatus_vm_pressure_level".as_ptr(),
                (&mut level as *mut i32).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } == 0
        {
            match level {
                1 => return Pressure::Normal,
                2 => return Pressure::Elevated,
                4 => return Pressure::Critical,
                _ => {}
            }
        }
    }
    pressure_from_available(snapshot)
}

fn budget(
    policy: MemoryPolicy,
    minecraft: &str,
    mod_count: u32,
    snapshot: Option<MemorySnapshot>,
    pressure: Pressure,
) -> Result<MemoryDecision, String> {
    policy.validate()?;
    let mut decision = MemoryDecision {
        policy,
        minecraft: minecraft.into(),
        mod_count,
        snapshot,
        pressure,
        max_memory_mb: 2048,
        demand_mb: 0,
        cap_mb: 0,
        fallback: false,
        warning: None,
    };
    if let MemoryPolicy::Manual(mb) = policy {
        decision.max_memory_mb = mb;
        return Ok(decision);
    }
    decision.demand_mb = demand(minecraft, mod_count);
    let Some(stats) = snapshot.filter(|s| s.total_bytes > 0 && s.available_bytes <= s.total_bytes)
    else {
        decision.fallback = true;
        decision.warning = Some("Memory detection unavailable; using 2048 MiB.".into());
        return Ok(decision);
    };
    let limit = if cfg!(target_pointer_width = "32") {
        1536
    } else {
        16384
    };
    decision.cap_mb = (stats.total_bytes / MIB / 2).min(limit) as u32;
    let target = decision.demand_mb.min(decision.cap_mb);
    let adjusted = match pressure {
        Pressure::Elevated => target * 4 / 5,
        Pressure::Critical => (target * 4 / 5)
            .min((stats.available_bytes / MIB).saturating_sub(512).min(16384) as u32),
        _ => target,
    };
    decision.max_memory_mb = (adjusted / 256 * 256).max(MIN_LAUNCH_MEMORY_MB);
    if pressure == Pressure::Critical
        || decision.max_memory_mb * 4 < decision.demand_mb.saturating_mul(3)
    {
        decision.warning = Some("Limited memory for this instance. Close other applications if startup or gameplay is unstable.".into());
    }
    Ok(decision)
}

pub fn decide(
    policy: MemoryPolicy,
    snapshot: Result<MemorySnapshot, String>,
) -> Result<MemoryDecision, String> {
    let stats = snapshot.ok();
    budget(
        policy,
        "Unknown",
        0,
        stats,
        stats
            .map(pressure_from_available)
            .unwrap_or(Pressure::Unknown),
    )
}

pub fn resolve(policy: MemoryPolicy) -> Result<MemoryDecision, String> {
    resolve_instance(policy, "Unknown", None)
}

pub fn resolve_instance(
    policy: MemoryPolicy,
    minecraft: &str,
    mod_directory_parent: Option<&Path>,
) -> Result<MemoryDecision, String> {
    if matches!(policy, MemoryPolicy::Manual(_)) {
        return budget(policy, minecraft, 0, None, Pressure::Unknown);
    }
    let count = mod_directory_parent.map(enabled_mods).unwrap_or_default();
    let stats = probe().ok();
    budget(
        policy,
        minecraft,
        count,
        stats,
        stats.map(system_pressure).unwrap_or(Pressure::Unknown),
    )
}

/// Stable across display-name changes; callers use the actual instance ID, not a loader revision.
pub fn profile_key(directory: &Path, id: &str) -> Result<String, std::io::Error> {
    let canonical = std::fs::canonicalize(directory)?;
    let mut hash = Sha256::new();
    hash.update(canonical.to_string_lossy().as_bytes());
    hash.update([0]);
    hash.update(id.as_bytes());
    Ok(format!("memory:{:x}", hash.finalize()))
}

#[cfg(target_os = "windows")]
pub fn probe() -> Result<MemorySnapshot, String> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: zeroed POD with the documented structure size, valid for this call.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut status) == 0 {
            return Err("GlobalMemoryStatusEx failed".into());
        }
        Ok(MemorySnapshot {
            total_bytes: status.ullTotalPhys,
            available_bytes: status.ullAvailPhys.min(status.ullAvailPageFile),
        })
    }
}

#[cfg(target_os = "macos")]
pub fn probe() -> Result<MemorySnapshot, String> {
    // The libc crate omits port deallocation and deprecates its port helpers;
    // declare just these stable system ABI symbols rather than adding a runtime.
    unsafe extern "C" {
        fn mach_host_self() -> libc::mach_port_t;
        static mach_task_self_: libc::mach_port_t;
        fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::kern_return_t;
    }
    // SAFETY: native calls receive correctly sized initialized output buffers. The
    // send right returned by mach_host_self is released on every path.
    unsafe {
        let mut total: u64 = 0;
        let mut size = std::mem::size_of::<u64>();
        if libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut total as *mut u64).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return Err("Cannot read macOS physical memory".into());
        }
        let host = mach_host_self();
        let mut stats: libc::vm_statistics64 = std::mem::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        let result = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&mut stats as *mut libc::vm_statistics64).cast(),
            &mut count,
        );
        let page_size = libc::sysconf(libc::_SC_PAGESIZE);
        mach_port_deallocate(mach_task_self_, host);
        if result != libc::KERN_SUCCESS || page_size <= 0 {
            return Err(format!(
                "Cannot read macOS available memory (status {result}, count {count})"
            ));
        }
        mac_snapshot(&stats, count, page_size as u64, total)
    }
}

#[cfg(target_os = "macos")]
fn mac_snapshot(
    stats: &libc::vm_statistics64,
    count: u32,
    page_size: u64,
    total: u64,
) -> Result<MemorySnapshot, String> {
    // Older kernels return a shorter, valid revision. Only require the prefix we
    // actually read, not the size of the newest libc/SDK statistics structure.
    let needed = (std::mem::offset_of!(libc::vm_statistics64, inactive_count)
        + std::mem::size_of::<libc::natural_t>())
    .div_ceil(std::mem::size_of::<libc::integer_t>()) as u32;
    if count < needed || page_size == 0 {
        return Err("Truncated macOS memory statistics".into());
    }
    // XNU's free_count ALREADY includes speculative_count. vm_stat splits them
    // for display; adding speculative_count again would overstate capacity.
    let pages = u64::from(stats.free_count) + u64::from(stats.inactive_count);
    Ok(MemorySnapshot {
        total_bytes: total,
        available_bytes: pages.saturating_mul(page_size).min(total),
    })
}

#[cfg(target_os = "linux")]
pub fn probe() -> Result<MemorySnapshot, String> {
    let text = std::fs::read_to_string("/proc/meminfo")
        .map_err(|_| "Cannot read Linux memory statistics")?;
    let mut snapshot = parse_meminfo(&text)?;
    // Resolve the process's actual cgroup mount/root, including containers, and
    // apply ancestor limits as well as the leaf. Paths come only from procfs.
    let groups = std::fs::read_to_string("/proc/self/cgroup")
        .map_err(|_| "Cannot read cgroup membership")?;
    let mounts =
        std::fs::read_to_string("/proc/self/mountinfo").map_err(|_| "Cannot read cgroup mounts")?;
    for line in mounts.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let fields: Vec<_> = left.split_whitespace().collect();
        let fs: Vec<_> = right.split_whitespace().collect();
        if fields.len() < 5 || fs.len() < 3 {
            continue;
        }
        let v2 = fs[0] == "cgroup2";
        if !v2 && !(fs[0] == "cgroup" && fs[2].split(',').any(|c| c == "memory")) {
            continue;
        }
        for group in groups.lines() {
            let parts: Vec<_> = group.splitn(3, ':').collect();
            if parts.len() != 3
                || !(if v2 {
                    parts[1].is_empty()
                } else {
                    parts[1].split(',').any(|c| c == "memory")
                })
            {
                continue;
            }
            let root = proc_path(fields[3]);
            let mount = proc_path(fields[4]);
            let group = Path::new(parts[2]);
            let relative = group
                .strip_prefix(&root)
                .map_err(|_| "Cgroup path is outside its visible mount")?;
            if relative
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                return Err("Unsafe cgroup path".into());
            }
            let mut directory = mount.join(relative);
            loop {
                let (limit_name, usage_name) = if v2 {
                    ("memory.max", "memory.current")
                } else {
                    ("memory.limit_in_bytes", "memory.usage_in_bytes")
                };
                match std::fs::read_to_string(directory.join(limit_name)) {
                    Ok(limit) if limit.trim() != "max" => {
                        let limit: u64 = limit
                            .trim()
                            .parse()
                            .map_err(|_| "Invalid cgroup memory limit")?;
                        let usage = std::fs::read_to_string(directory.join(usage_name))
                            .map_err(|_| "Cannot read cgroup memory usage")?;
                        let usage: u64 = usage
                            .trim()
                            .parse()
                            .map_err(|_| "Invalid cgroup memory usage")?;
                        apply_limit(&mut snapshot, limit, usage);
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err("Cannot read cgroup memory limit".into()),
                }
                if directory == mount || !directory.pop() {
                    break;
                }
            }
        }
    }
    Ok(snapshot)
}
#[cfg(target_os = "linux")]
fn proc_path(value: &str) -> std::path::PathBuf {
    value
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
        .into()
}
#[cfg(any(target_os = "linux", test))]
fn parse_meminfo(text: &str) -> Result<MemorySnapshot, String> {
    let read = |name: &str| -> Result<u64, String> {
        let value = text
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .ok_or_else(|| format!("Missing {name}"))?;
        let fields: Vec<_> = value.split_whitespace().collect();
        if fields.len() != 2 || fields[1] != "kB" {
            return Err("Invalid memory statistic units".into());
        }
        fields[0]
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_mul(1024))
            .ok_or_else(|| "Invalid memory statistic".into())
    };
    Ok(MemorySnapshot {
        total_bytes: read("MemTotal:")?,
        available_bytes: read("MemAvailable:")?,
    })
}
#[cfg(any(target_os = "linux", test))]
fn apply_limit(snapshot: &mut MemorySnapshot, limit: u64, usage: u64) {
    snapshot.total_bytes = snapshot.total_bytes.min(limit);
    snapshot.available_bytes = snapshot
        .available_bytes
        .min(limit.saturating_sub(usage))
        .min(snapshot.total_bytes);
}
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
pub fn probe() -> Result<MemorySnapshot, String> {
    Err("Unsupported memory probe platform".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_pack_on_16_gib_uses_eight_gib_even_with_4_gib_available() {
        let result = budget(
            MemoryPolicy::AUTO,
            "1.20.1",
            515,
            Some(MemorySnapshot {
                total_bytes: 16384 * MIB,
                available_bytes: 4352 * MIB,
            }),
            Pressure::Normal,
        )
        .unwrap();
        assert_eq!(result.demand_mb, 9132);
        assert_eq!(result.max_memory_mb, 8192);
    }

    #[test]
    fn version_tiers_pressure_and_low_memory_are_advisory() {
        for (version, mb) in [
            ("1.7.10", 1024),
            ("1.12.2", 1536),
            ("1.16.5", 2048),
            ("1.19.4", 2560),
            ("1.20.1", 3072),
            ("26.1", 3072),
        ] {
            assert_eq!(demand(version, 0), mb);
        }
        assert_eq!(demand("1.20", 100), 4872);
        let calc = |total, available, count| {
            let stats = MemorySnapshot {
                total_bytes: total * MIB,
                available_bytes: available * MIB,
            };
            budget(
                MemoryPolicy::AUTO,
                "1.20",
                count,
                Some(stats),
                pressure_from_available(stats),
            )
            .unwrap()
        };
        assert_eq!(calc(16384, 8192, 0).max_memory_mb, 3072);
        assert_eq!(calc(16384, 2400, 515).max_memory_mb, 6400);
        assert_eq!(calc(32768, 16384, 515).max_memory_mb, 8960);
        assert_eq!(calc(65536, 32768, 5000).max_memory_mb, 16384);
        let low = calc(8192, 700, 515);
        assert_eq!(low.max_memory_mb, 256);
        assert!(low.warning.is_some());
        assert!(calc(8192, 6000, 515).warning.is_some());
    }

    #[test]
    fn counts_only_active_jars_in_runtime() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("mods");
        std::fs::create_dir_all(dir.join("directory.jar")).unwrap();
        for file in [
            "one.jar",
            "TWO.JAR",
            "disabled.jar.disabled",
            "partial.jar.part",
            "cached.jar.lock",
        ] {
            std::fs::write(dir.join(file), []).unwrap();
        }
        assert_eq!(enabled_mods(temp.path()), 2);
        assert_eq!(enabled_mods(&dir), 0);
    }
    #[test]
    fn manual_is_authoritative_and_probe_failure_is_reported() {
        assert_eq!(
            resolve(MemoryPolicy::Manual(32768)).unwrap().max_memory_mb,
            32768
        );
        assert!(resolve(MemoryPolicy::Manual(255)).is_err());
        let fallback = decide(MemoryPolicy::AUTO, Err("unavailable".into())).unwrap();
        assert!(fallback.fallback && fallback.warning.is_some());
        assert_eq!(fallback.max_memory_mb, 2048);
        assert!(serde_json::from_str::<MemoryPolicy>("\"inherit\"").is_err());
        assert_eq!("auto".parse::<MemoryPolicy>().unwrap(), MemoryPolicy::AUTO);
    }
    #[test]
    fn linux_units_and_container_headroom_are_not_swap_or_host_ram() {
        let mut s = parse_meminfo("MemTotal: 16777216 kB\nMemFree: 10 kB\nMemAvailable: 8388608 kB\nSwapFree: 99999999 kB").unwrap();
        apply_limit(&mut s, 4096 * MIB, 2048 * MIB);
        assert_eq!(s.available_bytes, 2048 * MIB);
        assert_eq!(s.total_bytes, 4096 * MIB);
        apply_limit(&mut s, 1024 * MIB, 2048 * MIB);
        assert_eq!(s.available_bytes, 0);
        assert!(parse_meminfo("MemTotal: 10 MB\nMemAvailable: 10 MB").is_err());
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn accepts_older_mach_replies_without_double_counting_speculative_pages() {
        // SAFETY: this C statistics struct consists of integer counters.
        let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        stats.free_count = 100;
        stats.inactive_count = 50;
        stats.speculative_count = 30; // already part of free_count
        let old_count = (std::mem::offset_of!(libc::vm_statistics64, decompressions)
            / std::mem::size_of::<libc::integer_t>()) as u32;
        assert!(old_count < libc::HOST_VM_INFO64_COUNT);
        assert_eq!(
            mac_snapshot(&stats, old_count, 4096, 1000 * 4096)
                .unwrap()
                .available_bytes,
            150 * 4096
        );
        assert!(mac_snapshot(&stats, 2, 4096, 1000 * 4096).is_err());
    }

    #[test]
    fn native_probe_reports_sensible_physical_values() {
        let s = probe().expect("native memory probe");
        assert!(s.total_bytes > 0 && s.available_bytes <= s.total_bytes);
    }
}
