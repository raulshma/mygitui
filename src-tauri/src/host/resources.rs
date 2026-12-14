//! Host resources + pressure sampler (ADR 0010): the daemon-side source
//! for the footer's live Host readout and overload warning.
//!
//! Two deliberately separate signals (GLOSSARY.md):
//! - **Host resources** — raw numbers (CPU %, memory used/total, disk
//!   free/total per volume). Point-in-time except CPU%, which sysinfo
//!   reports as the delta since the previous refresh; the sampler's
//!   persistent `System` + 5 s cadence makes that delta an average
//!   utilization over the last interval instead of a per-request sleep.
//! - **Host pressure** — derived stall judgement per kind
//!   (`none|elevated|severe`), graded from stall signals where the OS
//!   exposes them (Linux PSI gated by actual CPU idleness, macOS
//!   `vm_pressure`), never from raw CPU% alone: a merely busy machine
//!   is working as intended. Windows has no PSI/vm_pressure equivalent
//!   wired here, so its CPU/IO pressure stays `none` (resources numbers
//!   still flow) — T3 Code ships the same limitation; the parity matrix
//!   (spec 04) labels it rather than hiding it.
//!
//! Thresholds use hysteresis (exit at 0.4× entry for graded signals,
//! 1.25× for disk free space) so levels don't flicker at a boundary.
//! `severeSince` stamps per kind drive the Client's "until it clears"
//! dismissal episode: a new severe episode gets a new stamp.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::Serialize;
use sysinfo::{Disks, System};
use ts_rs::TS;

/// Busy sampling cadence (pressure freshness) while a Client is
/// reading; Clients poll at 15 s, so the task drops to
/// [`SAMPLE_IDLE_SECS`] when nobody has read recently instead of
/// sampling forever at 5 s (incl. a macOS `sysctl` spawn per sample).
pub const SAMPLE_INTERVAL_SECS: u64 = 5;
/// Idle cadence: no `snapshot()` read within the fast window.
const SAMPLE_IDLE_SECS: u64 = 30;
/// A read inside this window keeps the 5 s cadence hot; past it the
/// loop sleeps the idle cadence (reads always sample-on-stale, so the
/// first read after idle is merely one sample deep, not 15 s stale).
const SAMPLE_FAST_WINDOW_SECS: u64 = 20;
/// A cached sample younger than this is served as-is.
const FRESH_MS: u64 = 4_000;
/// Disk enumeration cadence: mount lists + free space change slowly, so
/// the 5 s sampler reuses the cached list for up to a minute instead of
/// re-enumerating volumes (statvfs per mount) on every sample.
const DISKS_REFRESH: std::time::Duration = std::time::Duration::from_secs(60);
/// Disk list cap (a hung/fused mount list must not bloat the payload).
const MAX_DISKS: usize = 16;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// One volume's capacity from the disk enumeration.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct DiskResource {
    pub mount: String,
    pub label: Option<String>,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// The storage figure attached to a snapshot: the volume holding the
/// requested path (the active Checkout), else the daemon data volume.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct StorageResource {
    pub mount: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// Derived stall level for one resource kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "lowercase")]
pub enum PressureLevel {
    #[default]
    None,
    Elevated,
    Severe,
}

impl PressureLevel {
    fn rank(self) -> u8 {
        match self {
            PressureLevel::None => 0,
            PressureLevel::Elevated => 1,
            PressureLevel::Severe => 2,
        }
    }
}

fn max_level(a: PressureLevel, b: PressureLevel) -> PressureLevel {
    if a.rank() >= b.rank() {
        a
    } else {
        b
    }
}

/// Derived per-kind pressure + severe-episode stamps (epoch ms, `null`
/// while the kind is not severe).
#[derive(Debug, Clone, Default, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct HostPressure {
    pub cpu: PressureLevel,
    pub memory: PressureLevel,
    pub io: PressureLevel,
    pub disk: PressureLevel,
    pub cpu_severe_since_ms: Option<u64>,
    pub memory_severe_since_ms: Option<u64>,
    pub io_severe_since_ms: Option<u64>,
    pub disk_severe_since_ms: Option<u64>,
}

/// One `host.resources` reply.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct HostResources {
    pub sampled_at_ms: u64,
    /// Whole-machine utilization, % of total capacity (all cores).
    /// `None` only on the very first sample before the CPU delta primes.
    pub cpu_percent: Option<f64>,
    pub cpu_count: u32,
    pub memory_used_bytes: u64,
    pub memory_total_bytes: u64,
    /// 1-minute load average; `None` where the OS has none (Windows).
    pub load_average_one: Option<f64>,
    pub storage: Option<StorageResource>,
    pub disks: Vec<DiskResource>,
    pub pressure: HostPressure,
    /// `std::env::consts::OS` of the sampling Host — lets Clients label
    /// per-platform signal gaps (e.g. Windows CPU/IO pressure) in the UI.
    pub os: String,
}

// ---------------------------------------------------------------------------
// Pure grading (unit-tested without touching the host machine)
// ---------------------------------------------------------------------------

/// Grade a "higher is worse" signal with hysteresis: entering severe at
/// `sev`, leaving it only below `sev * 0.4` (likewise for elevated).
/// `prev_*` carry the previous level so a signal hovering at a boundary
/// doesn't flicker the chip.
pub fn grade_higher_worse(
    value: f64,
    elevated: f64,
    severe: f64,
    prev: PressureLevel,
) -> PressureLevel {
    if value >= severe {
        return PressureLevel::Severe;
    }
    if prev == PressureLevel::Severe && value >= severe * 0.4 {
        return PressureLevel::Severe;
    }
    if value >= elevated {
        return PressureLevel::Elevated;
    }
    if prev.rank() >= PressureLevel::Elevated.rank() && value >= elevated * 0.4 {
        return PressureLevel::Elevated;
    }
    PressureLevel::None
}

/// Grade memory from the *available* share (reclaimable cache counts as
/// available, matching sysinfo's `available_memory`).
pub fn grade_available_share(share: f64, prev: PressureLevel) -> PressureLevel {
    if share < 0.05 {
        return PressureLevel::Severe;
    }
    if prev == PressureLevel::Severe && share < 0.08 {
        return PressureLevel::Severe;
    }
    if share < 0.10 {
        return PressureLevel::Elevated;
    }
    if prev.rank() >= PressureLevel::Elevated.rank() && share < 0.15 {
        return PressureLevel::Elevated;
    }
    PressureLevel::None
}

/// Free-space thresholds (bytes): severe below min(5 GiB, 5%), elevated
/// below min(20 GiB, 15%) of the volume.
pub fn disk_thresholds(total_bytes: u64) -> (u64, u64) {
    let total = total_bytes as f64;
    let elevated = (20.0f64 * 1024.0 * 1024.0 * 1024.0).min(total * 0.15) as u64;
    let severe = (5.0f64 * 1024.0 * 1024.0 * 1024.0).min(total * 0.05) as u64;
    (elevated, severe)
}

pub fn grade_disk(free_bytes: u64, total_bytes: u64, prev: PressureLevel) -> PressureLevel {
    if total_bytes == 0 {
        return PressureLevel::None;
    }
    let (elevated, severe) = disk_thresholds(total_bytes);
    if free_bytes < severe {
        return PressureLevel::Severe;
    }
    if prev == PressureLevel::Severe && free_bytes < (severe as f64 * 1.25) as u64 {
        return PressureLevel::Severe;
    }
    if free_bytes < elevated {
        return PressureLevel::Elevated;
    }
    if prev.rank() >= PressureLevel::Elevated.rank() && free_bytes < (elevated as f64 * 1.25) as u64
    {
        return PressureLevel::Elevated;
    }
    PressureLevel::None
}

/// CPU pressure: PSI `some avg60` when present, else load-average per
/// CPU — either way gated on actual utilization. PSI/load also count
/// disk waits and foreign-cgroup throttling, so a machine whose CPUs
/// are mostly idle is *waiting*, not overloaded: below 90% busy the
/// grade is dropped entirely.
pub fn grade_cpu(
    cpu_percent: Option<f64>,
    load_per_cpu: Option<f64>,
    psi_some_avg60: Option<f64>,
    prev: PressureLevel,
) -> PressureLevel {
    let busy = cpu_percent.unwrap_or(100.0);
    if busy < 90.0 {
        return PressureLevel::None;
    }
    if let Some(psi) = psi_some_avg60 {
        return grade_higher_worse(psi, 25.0, 60.0, prev);
    }
    match load_per_cpu {
        Some(load) => grade_higher_worse(load, 1.5, 3.0, prev),
        None => PressureLevel::None,
    }
}

/// Memory pressure: available-share grading, raised by PSI `full`
/// (Linux) or `vm_pressure_level` (macOS) when the machine is actually
/// short of memory. The PSI grade is suppressed while ≥25% of RAM is
/// available — host-wide stall then is almost certainly an external
/// cgroup's problem, not this Host's.
pub fn grade_memory(
    available_share: f64,
    psi_full_avg60: Option<f64>,
    vm_pressure_level: Option<u32>,
    prev: PressureLevel,
) -> PressureLevel {
    let mut level = grade_available_share(available_share, prev);
    if let Some(full) = psi_full_avg60 {
        if available_share < 0.25 {
            level = max_level(level, grade_higher_worse(full, 2.0, 10.0, prev));
        }
    }
    if let Some(vm) = vm_pressure_level {
        level = max_level(level, level_from_vm_pressure(vm));
    }
    level
}

/// `kern.memorystatus_vm_pressure_level`: 1 = normal, 2 = warn, 4 = critical.
pub fn level_from_vm_pressure(level: u32) -> PressureLevel {
    if level >= 4 {
        PressureLevel::Severe
    } else if level >= 2 {
        PressureLevel::Elevated
    } else {
        PressureLevel::None
    }
}

/// IO pressure from PSI `full avg60` (Linux only; `None` elsewhere).
pub fn grade_io(psi_full_avg60: Option<f64>, prev: PressureLevel) -> PressureLevel {
    match psi_full_avg60 {
        Some(v) => grade_higher_worse(v, 10.0, 30.0, prev),
        None => PressureLevel::None,
    }
}

/// Parse one `/proc/pressure/<kind>` body into `(some avg60, full avg60)`
/// percentages. Pure so tests feed fixtures on any OS.
pub fn parse_psi(text: &str) -> Option<(f64, f64)> {
    let mut some = None;
    let mut full = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let label = parts.next()?;
        let avg60 = parts
            .filter_map(|tok| tok.strip_prefix("avg60="))
            .next()?
            .parse::<f64>()
            .ok()?;
        match label {
            "some" => some = Some(avg60),
            "full" => full = Some(avg60),
            _ => {}
        }
    }
    Some((some?, full?))
}

#[cfg(target_os = "linux")]
fn read_psi(kind: &str) -> Option<(f64, f64)> {
    let text = std::fs::read_to_string(format!("/proc/pressure/{kind}")).ok()?;
    parse_psi(&text)
}

#[cfg(not(target_os = "linux"))]
fn read_psi(_kind: &str) -> Option<(f64, f64)> {
    None
}

#[cfg(target_os = "macos")]
fn vm_pressure_level() -> Option<u32> {
    // Spawned sysctl is the only no-new-dependency route from Rust;
    // a failure under extreme pressure just drops this one signal
    // (the available-share grade still applies).
    let out = crate::process::command("/usr/sbin/sysctl")
        .args(["-n", "kern.memorystatus_vm_pressure_level"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u32>()
        .ok()
}

#[cfg(not(target_os = "macos"))]
fn vm_pressure_level() -> Option<u32> {
    None
}

/// Pick the storage volume for `path` (longest mount-point prefix),
/// falling back to `fallback`'s volume, then the shortest/root mount.
pub fn select_storage(
    disks: &[DiskResource],
    path: Option<&str>,
    fallback: &Path,
) -> Option<StorageResource> {
    let pick = |cand: &Path| -> Option<&DiskResource> {
        disks
            .iter()
            .filter(|d| cand.starts_with(Path::new(&d.mount)))
            .max_by_key(|d| d.mount.len())
    };
    let chosen = path
        .map(Path::new)
        .and_then(pick)
        .or_else(|| pick(fallback))
        .or_else(|| disks.iter().min_by_key(|d| d.mount.len()))?;
    Some(StorageResource {
        mount: chosen.mount.clone(),
        free_bytes: chosen.free_bytes,
        total_bytes: chosen.total_bytes,
    })
}

/// Maintain one severe-episode stamp across a level transition.
fn stamp_episode(prev: PressureLevel, next: PressureLevel, since: &mut Option<u64>, now: u64) {
    if next == PressureLevel::Severe && prev != PressureLevel::Severe {
        *since = Some(now);
    } else if next != PressureLevel::Severe {
        *since = None;
    }
}

// ---------------------------------------------------------------------------
// Sampler
// ---------------------------------------------------------------------------

struct SamplerInner {
    system: Option<System>,
    cpu_primed: bool,
    last_cpu_refresh: Option<Instant>,
    last_cpu_percent: Option<f64>,
    latest: Option<HostResources>,
    pressure: HostPressure,
    /// `(refreshed_at, disks)` — see [`DISKS_REFRESH`].
    disks_cache: Option<(Instant, Vec<DiskResource>)>,
}

impl SamplerInner {
    fn new() -> Self {
        Self {
            system: None,
            cpu_primed: false,
            last_cpu_refresh: None,
            last_cpu_percent: None,
            latest: None,
            pressure: HostPressure::default(),
            disks_cache: None,
        }
    }

    fn sample(&mut self, data_dir: &Path) {
        let now = now_ms();
        let mut system = self.system.take().unwrap_or_default();
        system.refresh_memory();
        // CPU%: first sample needs a second refresh after the minimum
        // interval to have any delta at all; later samples average over
        // the time since the previous refresh (5 s task cadence).
        let cpu_percent = if !self.cpu_primed {
            system.refresh_cpu_all();
            std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
            system.refresh_cpu_usage();
            self.cpu_primed = true;
            self.last_cpu_refresh = Some(Instant::now());
            let v = system.global_cpu_usage() as f64;
            self.last_cpu_percent = Some(v.clamp(0.0, 100.0));
            self.last_cpu_percent
        } else {
            let due = self
                .last_cpu_refresh
                .map(|t| t.elapsed() >= sysinfo::MINIMUM_CPU_UPDATE_INTERVAL)
                .unwrap_or(true);
            if due {
                system.refresh_cpu_usage();
                self.last_cpu_refresh = Some(Instant::now());
                let v = system.global_cpu_usage() as f64;
                self.last_cpu_percent = Some(v.clamp(0.0, 100.0));
            }
            self.last_cpu_percent
        };
        let cpu_count = {
            let n = system.cpus().len();
            if n > 0 {
                n as u32
            } else {
                std::thread::available_parallelism()
                    .map(|v| v.get() as u32)
                    .unwrap_or(0)
            }
        };
        let total_memory = system.total_memory();
        let available_memory = system.available_memory().min(total_memory);
        let memory_used = total_memory.saturating_sub(available_memory);
        let available_share = if total_memory > 0 {
            available_memory as f64 / total_memory as f64
        } else {
            1.0
        };
        #[cfg(not(target_os = "windows"))]
        let load_average_one = Some(System::load_average().one);
        #[cfg(target_os = "windows")]
        let load_average_one: Option<f64> = None;
        self.system = Some(system);

        // Disks: enumeration is the sampler's priciest step (a statvfs
        // per mount) and its inputs change slowly — reuse the cached
        // list for up to DISKS_REFRESH instead of re-enumerating at 5 s.
        let disks: Vec<DiskResource> = match &self.disks_cache {
            Some((at, list)) if at.elapsed() < DISKS_REFRESH => list.clone(),
            _ => {
                let list: Vec<DiskResource> = Disks::new_with_refreshed_list()
                    .list()
                    .iter()
                    .filter(|d| d.total_space() > 0)
                    .map(|d| {
                        let label = d.name().to_string_lossy().into_owned();
                        DiskResource {
                            mount: d.mount_point().display().to_string(),
                            label: if label.is_empty() { None } else { Some(label) },
                            free_bytes: d.available_space(),
                            total_bytes: d.total_space(),
                        }
                    })
                    .take(MAX_DISKS)
                    .collect();
                self.disks_cache = Some((Instant::now(), list.clone()));
                list
            }
        };

        // Pressure grading (previous levels carried for hysteresis).
        let prev = self.pressure.clone();
        let psi_cpu = read_psi("cpu").map(|(some, _)| some);
        let psi_mem_full = read_psi("memory").map(|(_, full)| full);
        let psi_io_full = read_psi("io").map(|(_, full)| full);
        let load_per_cpu = load_average_one.and_then(|one| {
            if cpu_count > 0 {
                Some(one / cpu_count as f64)
            } else {
                None
            }
        });
        let cpu = grade_cpu(cpu_percent, load_per_cpu, psi_cpu, prev.cpu);
        let memory = grade_memory(
            available_share,
            psi_mem_full,
            vm_pressure_level(),
            prev.memory,
        );
        let io = grade_io(psi_io_full, prev.io);
        let disk = match select_storage(&disks, None, data_dir) {
            Some(volume) => grade_disk(volume.free_bytes, volume.total_bytes, prev.disk),
            None => PressureLevel::None,
        };
        let mut pressure = HostPressure {
            cpu,
            memory,
            io,
            disk,
            ..prev.clone()
        };
        stamp_episode(prev.cpu, cpu, &mut pressure.cpu_severe_since_ms, now);
        stamp_episode(
            prev.memory,
            memory,
            &mut pressure.memory_severe_since_ms,
            now,
        );
        stamp_episode(prev.io, io, &mut pressure.io_severe_since_ms, now);
        stamp_episode(prev.disk, disk, &mut pressure.disk_severe_since_ms, now);
        self.pressure = pressure.clone();

        let storage = select_storage(&disks, None, data_dir);
        self.latest = Some(HostResources {
            sampled_at_ms: now,
            cpu_percent,
            cpu_count,
            memory_used_bytes: memory_used,
            memory_total_bytes: total_memory,
            load_average_one,
            storage,
            disks,
            pressure,
            os: std::env::consts::OS.to_string(),
        });
    }
}

/// Daemon-owned sampler: one task keeps the latest sample fresh
/// (5 s while read, 30 s idle — see `start`); `host.resources` reads
/// it (sampling synchronously only when no sample exists yet, e.g. a
/// freshly started daemon in tests).
pub struct ResourceSampler {
    inner: Mutex<SamplerInner>,
    data_dir: PathBuf,
    started: AtomicBool,
    /// Epoch ms of the last `snapshot()` read (0 = never): drives the
    /// busy/idle cadence split in `start`'s loop.
    last_read_ms: std::sync::atomic::AtomicU64,
}

impl ResourceSampler {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            inner: Mutex::new(SamplerInner::new()),
            data_dir,
            started: AtomicBool::new(false),
            last_read_ms: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Spawn the sampling loop (idempotent; needs a tokio runtime).
    /// Cadence: 5 s while a Client read landed inside
    /// [`SAMPLE_FAST_WINDOW_SECS`], else 30 s — a daemon with zero
    /// Clients no longer pays sysinfo refreshes (and, on macOS, a
    /// `sysctl` spawn) every 5 s forever. A read after idle samples
    /// synchronously when stale (see `snapshot`), so freshness is
    /// unchanged where it is observed.
    pub fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let sampler = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                sampler.sample_now();
                let last = sampler.last_read_ms.load(Ordering::Relaxed);
                let busy =
                    last > 0 && now_ms().saturating_sub(last) < SAMPLE_FAST_WINDOW_SECS * 1000;
                let secs = if busy {
                    SAMPLE_INTERVAL_SECS
                } else {
                    SAMPLE_IDLE_SECS
                };
                tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
            }
        });
    }

    fn sample_now(&self) {
        let data_dir = self.data_dir.clone();
        self.inner.lock().sample(&data_dir);
    }

    /// Latest sample, adjusted so `storage` names the volume holding
    /// `path` (the active Checkout) when given. Samples synchronously
    /// when the cache is empty or stale.
    pub fn snapshot(&self, path: Option<&str>) -> HostResources {
        self.last_read_ms.store(now_ms(), Ordering::Relaxed);
        let mut inner = self.inner.lock();
        let fresh = inner
            .latest
            .as_ref()
            .map(|s| now_ms().saturating_sub(s.sampled_at_ms) < FRESH_MS)
            .unwrap_or(false);
        if !fresh {
            let data_dir = self.data_dir.clone();
            inner.sample(&data_dir);
        }
        let mut snap = inner.latest.clone().expect("sampled above");
        if path.is_some() {
            if let Some(storage) = select_storage(&snap.disks, path, &self.data_dir) {
                snap.storage = Some(storage);
            }
        }
        snap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_psi_reads_avg60() {
        let text = "some avg10=1.50 avg60=2.25 avg300=3.00 total=12345\n\
                    full avg10=0.10 avg60=0.20 avg300=0.30 total=999\n";
        assert_eq!(parse_psi(text), Some((2.25, 0.20)));
        assert_eq!(parse_psi("some avg10=1.00 total=1\n"), None);
        assert_eq!(parse_psi(""), None);
    }

    #[test]
    fn grade_higher_worse_hysteresis() {
        // PSI full memory: elevated >=2, severe >=10, exit at 0.4x.
        assert_eq!(
            grade_higher_worse(12.0, 2.0, 10.0, PressureLevel::None),
            PressureLevel::Severe
        );
        assert_eq!(
            grade_higher_worse(5.0, 2.0, 10.0, PressureLevel::Severe),
            PressureLevel::Severe
        );
        assert_eq!(
            grade_higher_worse(3.0, 2.0, 10.0, PressureLevel::Severe),
            PressureLevel::Elevated
        );
        assert_eq!(
            grade_higher_worse(1.0, 2.0, 10.0, PressureLevel::Elevated),
            PressureLevel::Elevated
        );
        assert_eq!(
            grade_higher_worse(0.5, 2.0, 10.0, PressureLevel::Elevated),
            PressureLevel::None
        );
    }

    #[test]
    fn grade_available_share_bands() {
        assert_eq!(
            grade_available_share(0.04, PressureLevel::None),
            PressureLevel::Severe
        );
        assert_eq!(
            grade_available_share(0.06, PressureLevel::Severe),
            PressureLevel::Severe
        );
        assert_eq!(
            grade_available_share(0.09, PressureLevel::Severe),
            PressureLevel::Elevated
        );
        assert_eq!(
            grade_available_share(0.09, PressureLevel::None),
            PressureLevel::Elevated
        );
        assert_eq!(
            grade_available_share(0.14, PressureLevel::Elevated),
            PressureLevel::Elevated
        );
        assert_eq!(
            grade_available_share(0.20, PressureLevel::Elevated),
            PressureLevel::None
        );
    }

    #[test]
    fn grade_disk_thresholds_and_hysteresis() {
        let total: u64 = 100 * 1024 * 1024 * 1024; // 100 GiB: 5% = 5 GiB, 15% = 15 GiB caps bind at 5/20 GiB -> sev 5 GiB, elev 15 GiB
        let gib = 1024 * 1024 * 1024;
        assert_eq!(disk_thresholds(total).1, 5 * gib);
        assert_eq!(
            grade_disk(4 * gib, total, PressureLevel::None),
            PressureLevel::Severe
        );
        assert_eq!(
            grade_disk(6 * gib, total, PressureLevel::Severe),
            PressureLevel::Severe
        ); // < 6.25 GiB exit
        assert_eq!(
            grade_disk(10 * gib, total, PressureLevel::None),
            PressureLevel::Elevated
        );
        assert_eq!(
            grade_disk(17 * gib, total, PressureLevel::Elevated),
            PressureLevel::Elevated
        ); // < 18.75 GiB exit
        assert_eq!(
            grade_disk(50 * gib, total, PressureLevel::Elevated),
            PressureLevel::None
        );
        assert_eq!(grade_disk(0, 0, PressureLevel::Severe), PressureLevel::None);
    }

    #[test]
    fn cpu_pressure_requires_busy_cpus() {
        // Heavy PSI stall but CPUs 80% idle: waiting, not overloaded.
        assert_eq!(
            grade_cpu(Some(20.0), None, Some(80.0), PressureLevel::None),
            PressureLevel::None
        );
        assert_eq!(
            grade_cpu(Some(97.0), None, Some(80.0), PressureLevel::None),
            PressureLevel::Severe
        );
        // Load fallback (per-CPU loadavg).
        assert_eq!(
            grade_cpu(Some(95.0), Some(3.5), None, PressureLevel::None),
            PressureLevel::Severe
        );
        assert_eq!(
            grade_cpu(Some(95.0), Some(0.5), None, PressureLevel::None),
            PressureLevel::None
        );
        assert_eq!(
            grade_cpu(None, None, None, PressureLevel::None),
            PressureLevel::None
        );
    }

    #[test]
    fn memory_pressure_composition() {
        // PSI ignored while plenty available.
        assert_eq!(
            grade_memory(0.50, Some(50.0), None, PressureLevel::None),
            PressureLevel::None
        );
        // PSI bites when available is short.
        assert_eq!(
            grade_memory(0.08, Some(50.0), None, PressureLevel::None),
            PressureLevel::Severe
        );
        // vm_pressure critical wins over a calm share grade.
        assert_eq!(
            grade_memory(0.40, None, Some(4), PressureLevel::None),
            PressureLevel::Severe
        );
        assert_eq!(level_from_vm_pressure(1), PressureLevel::None);
        assert_eq!(level_from_vm_pressure(2), PressureLevel::Elevated);
    }

    #[test]
    fn select_storage_longest_prefix() {
        let disks = vec![
            DiskResource {
                mount: "/".into(),
                label: None,
                free_bytes: 10,
                total_bytes: 100,
            },
            DiskResource {
                mount: "/home".into(),
                label: None,
                free_bytes: 20,
                total_bytes: 100,
            },
            DiskResource {
                mount: "/home/me/data".into(),
                label: None,
                free_bytes: 30,
                total_bytes: 100,
            },
        ];
        let s = select_storage(
            &disks,
            Some("/home/me/data/repo"),
            Path::new("/nonexistent"),
        )
        .unwrap();
        assert_eq!(s.mount, "/home/me/data");
        // A path under only the root mount is on the root volume — the
        // fallback must not override a real prefix match.
        let s = select_storage(&disks, Some("/etc/repo"), Path::new("/home/me/data")).unwrap();
        assert_eq!(s.mount, "/");
        // No path: the fallback (daemon data dir) volume wins.
        let s = select_storage(&disks, None, Path::new("/home/me/data/x")).unwrap();
        assert_eq!(s.mount, "/home/me/data");
        let s = select_storage(&disks, None, Path::new("/var/lib")).unwrap();
        assert_eq!(s.mount, "/");
    }

    #[test]
    fn severe_episode_stamps() {
        let mut since = None;
        stamp_episode(PressureLevel::None, PressureLevel::Severe, &mut since, 100);
        assert_eq!(since, Some(100));
        stamp_episode(
            PressureLevel::Severe,
            PressureLevel::Severe,
            &mut since,
            200,
        );
        assert_eq!(since, Some(100));
        stamp_episode(
            PressureLevel::Severe,
            PressureLevel::Elevated,
            &mut since,
            300,
        );
        assert_eq!(since, None);
    }

    #[test]
    fn snapshot_smoke_and_wire_shape() {
        let dir = std::env::temp_dir().join(format!("mygitui-resources-{}", std::process::id()));
        let sampler = ResourceSampler::new(dir.clone());
        let snap = sampler.snapshot(None);
        assert!(snap.sampled_at_ms > 0);
        assert!(snap.cpu_count >= 1);
        assert!(snap.memory_total_bytes > 0);
        assert!(snap.cpu_percent.is_none_or(|v| (0.0..=100.0).contains(&v)));
        let v = serde_json::to_value(&snap).unwrap();
        for key in [
            "sampledAtMs",
            "cpuPercent",
            "cpuCount",
            "memoryUsedBytes",
            "memoryTotalBytes",
            "loadAverageOne",
            "storage",
            "disks",
            "pressure",
            "os",
        ] {
            assert!(v.get(key).is_some(), "missing {key} in {v}");
        }
        let pressure = &v["pressure"];
        for key in [
            "cpu",
            "memory",
            "io",
            "disk",
            "cpuSevereSinceMs",
            "memorySevereSinceMs",
        ] {
            assert!(
                pressure.get(key).is_some(),
                "missing pressure.{key} in {pressure}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
