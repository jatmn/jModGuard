//! This process's own cgroup CPU and memory.
//!
//! Readings come from cgroup v2 (`memory.current`, `memory.stat`,
//! `memory.max`, `cpu.stat`) or the v1 files when those are absent.
//! Membership is `/proc/self/cgroup` resolved with mount roots from
//! `/proc/self/mountinfo`. Host-wide memory and processor totals are not
//! reported or used as estimates; the host's `MemTotal` only identifies a v1
//! limit that caps nothing. Nothing here writes a database or calls a provider.

use serde::{Deserialize, Serialize};
use std::cell::OnceCell;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant, SystemTime};

const MAX_CGROUP_FILE_BYTES: usize = 64 * 1024;
/// How often the background sampler publishes [`latest_container_sample`].
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
/// cgroup v1 reports "no limit" as a page-rounded value at least this large.
const V1_UNLIMITED_BYTES: u64 = 1 << 62;
const TRUNCATED: &str = "…(truncated)";
const KEY_MEMORY_FILES: [&str; 5] = [
    "memory.stat",
    "memory.current",
    "memory.max",
    "memory.usage_in_bytes",
    "memory.limit_in_bytes",
];
const KEY_CPU_FILES: [&str; 5] = [
    "cpu.stat",
    "cpu.max",
    "cpuacct.usage",
    "cpu.cfs_quota_us",
    "cpu.cfs_period_us",
];
const LAYOUT_LINE_BYTES: usize = 2048;

static LATEST: Mutex<LatestSample> = Mutex::new(LatestSample {
    sample: ContainerSample::unavailable(),
    at: None,
    scopes: CgroupScopes {
        memory: Vec::new(),
        cpu: Vec::new(),
    },
});

struct LatestSample {
    sample: ContainerSample,
    at: Option<SystemTime>,
    scopes: CgroupScopes,
}

/// Private status metadata. Each lineage starts at the directory that supplied
/// the metric and stops at the mount boundary. Only comparisons belong in the API.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupScopes {
    memory: Vec<u64>,
    cpu: Vec<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CgroupRelation {
    Shared,
    Overlapping,
    Disjoint,
    /// Both scope identities are available, with inconclusive ancestry.
    Unverified,
    /// At least one scope lacks an identity.
    Unknown,
}

impl CgroupScopes {
    pub fn is_empty(&self) -> bool {
        self.memory.is_empty() && self.cpu.is_empty()
    }

    pub fn memory_relation(&self, other: &Self) -> CgroupRelation {
        scope_relation(&self.memory, &other.memory)
    }

    pub fn cpu_relation(&self, other: &Self) -> CgroupRelation {
        scope_relation(&self.cpu, &other.cpu)
    }
}

fn scope_relation(left: &[u64], right: &[u64]) -> CgroupRelation {
    let (Some(left_group), Some(right_group)) = (left.first(), right.first()) else {
        return CgroupRelation::Unknown;
    };
    if left_group == right_group {
        CgroupRelation::Shared
    } else if left.contains(right_group) || right.contains(left_group) {
        CgroupRelation::Overlapping
    } else if left.iter().any(|ancestor| right.contains(ancestor)) {
        CgroupRelation::Disjoint
    } else {
        CgroupRelation::Unverified
    }
}

/// Memory in use, and which input measured it (see [`MemorySource`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryUse {
    pub program_bytes: u64,
    pub limit: MemoryLimit,
    #[serde(default)]
    pub source: MemorySource,
}

/// Where a [`MemoryUse`] came from. Older senders omit it and mean `CgroupStat`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemorySource {
    /// cgroup usage minus inactive file cache from `memory.stat`.
    #[default]
    CgroupStat,
    /// `memory.current` or v1 `memory.usage_in_bytes` when `memory.stat` is
    /// missing or unreadable. This includes page cache.
    CgroupUsage,
}

/// `memory.max`. The v2 token `max`, and a v1 limit of at least 2^62 bytes
/// or of at least the host's total memory, mean the cgroup has no limit. An
/// absent limit file also means no limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryLimit {
    Bytes(u64),
    Unlimited,
}

/// Cumulative CPU time from `cpu.stat` `usage_usec` or v1 `cpuacct.usage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuCounter {
    pub usage: Duration,
}

/// The CPU quota from `cpu.max` (v2) or `cpu.cfs_quota_us` and
/// `cpu.cfs_period_us` (v1). `max` or a negative v1 quota means no quota.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CpuLimit {
    /// Quota in thousandths of one CPU (`1500` is 1.5 CPUs).
    Millicores(u64),
    Unlimited,
}

/// One directory's memory and CPU counters. `None` means that file set was not readable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CgroupReading {
    pub memory: Option<MemoryUse>,
    pub cpu: Option<CpuCounter>,
}

/// Cached container use. CPU is in tenths of a percent (`124` is 12.4%) and
/// stays `None` until two background samples exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerSample {
    pub memory: Option<MemoryUse>,
    pub cpu_tenths: Option<u32>,
}

impl ContainerSample {
    pub const fn unavailable() -> Self {
        Self {
            memory: None,
            cpu_tenths: None,
        }
    }
}

/// Read memory and CPU counters from cgroup directories.
///
/// Pass the same directory twice when v2 files, or a v1 memory and cpuacct
/// pair, live together. A missing or unreadable layout yields `None` fields.
/// The host's total memory is not known here, so only the v1 sentinel marks
/// a v1 limit as no limit.
pub fn read_cgroup(memory_dir: Option<&Path>, cpu_dir: Option<&Path>) -> CgroupReading {
    CgroupReading {
        memory: memory_dir.and_then(|dir| read_memory(dir, || None)),
        cpu: cpu_dir.and_then(read_cpu),
    }
}

/// Read this process's cgroup. Unreadable layouts yield an empty reading.
pub fn read_process_cgroup() -> CgroupReading {
    read_proc_cgroup(Path::new("/proc"), Path::new("/sys/fs/cgroup"))
}

fn read_proc_cgroup(proc: &Path, mount_root: &Path) -> CgroupReading {
    read_scoped_proc_cgroup(proc, mount_root, &mut CgroupLayout::default()).counters
}

#[derive(Default)]
struct ScopedReading {
    counters: CgroupReading,
    scopes: CgroupScopes,
}

#[derive(Default)]
struct CgroupLayout {
    membership: String,
    mountinfo: String,
    memory_dirs: Vec<CgroupDir>,
    cpu_dirs: Vec<CgroupDir>,
}

impl CgroupLayout {
    fn refresh(&mut self, membership: String, mountinfo: String) {
        if self.membership != membership || self.mountinfo != mountinfo {
            (self.memory_dirs, self.cpu_dirs) = cgroup_dirs(&membership, &mountinfo);
            self.membership = membership;
            self.mountinfo = mountinfo;
        }
    }
}

fn read_scoped_proc_cgroup(
    proc: &Path,
    mount_root: &Path,
    layout: &mut CgroupLayout,
) -> ScopedReading {
    // Only a v1 numeric limit needs MemTotal. Read it at most once per
    // sample even when trying more than one candidate directory.
    let host_total = OnceCell::new();
    let host_total = || *host_total.get_or_init(|| host_memory_total(proc));
    let Some(membership) = read_limited(&proc.join("self/cgroup")) else {
        return ScopedReading {
            counters: read_mount_root(mount_root, host_total),
            ..ScopedReading::default()
        };
    };
    let Some(mountinfo) = read_limited(&proc.join("self/mountinfo")) else {
        return ScopedReading::default();
    };
    // Check both proc files on every sample. Only their parsed layout can
    // be reused; counters and inode identities must come from live reads.
    layout.refresh(membership, mountinfo);
    let boot_id = read_limited(&proc.join("sys/kernel/random/boot_id"));
    read_resolved_cgroup(
        &layout.memory_dirs,
        &layout.cpu_dirs,
        host_total,
        boot_id.as_deref(),
    )
}

/// This process's cgroup CPU quota. `None` when no quota file is readable.
/// The host's processor count is never used in its place.
pub fn read_process_cpu_limit() -> Option<CpuLimit> {
    read_proc_cpu_limit(Path::new("/proc"), Path::new("/sys/fs/cgroup"))
}

fn read_proc_cpu_limit(proc: &Path, mount_root: &Path) -> Option<CpuLimit> {
    let Some(text) = read_limited(&proc.join("self/cgroup")) else {
        return read_cpu_limit(mount_root);
    };
    let mountinfo = read_limited(&proc.join("self/mountinfo"))?;
    let (_, cpu_dirs) = cgroup_dirs(&text, &mountinfo);
    first_reading(&cpu_dirs, read_cpu_limit).map(|(_, limit)| limit)
}

// `MemTotal` in bytes, only to recognise a v1 limit that caps nothing. It is
// never reported. Unreadable or malformed means unknown, not a cap.
fn host_memory_total(proc: &Path) -> Option<u64> {
    let text = read_limited(&proc.join("meminfo"))?;
    let line = text.lines().find(|line| line.starts_with("MemTotal:"))?;
    match line.split_whitespace().collect::<Vec<_>>()[..] {
        [_, kib, "kB"] => kib.parse::<u64>().ok()?.checked_mul(1024),
        _ => None,
    }
}

/// Latest sample for this process.
///
/// Copies an in-memory snapshot. Does not open cgroup files and does not wait
/// for the sampler. CPU is `None` until a percentage exists.
pub fn latest_container_sample() -> ContainerSample {
    let guard = LATEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.sample
}

/// When the sampler last published, `None` before its first pass.
pub fn latest_container_sample_at() -> Option<SystemTime> {
    LATEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .at
}

pub(crate) fn latest_status_sample() -> (ContainerSample, Option<SystemTime>, CgroupScopes) {
    let latest = LATEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    (latest.sample, latest.at, latest.scopes.clone())
}

/// Start the process-local sampler. Later calls do nothing.
///
/// About every five seconds a blocking thread reads this process's cgroup and
/// publishes [`latest_container_sample`]. Call this from a Tokio runtime.
pub fn spawn_container_usage_sampler() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        tokio::spawn(sample_loop());
    });
}

struct Observation {
    reading: ScopedReading,
    at: Instant,
}

#[derive(Default)]
enum CpuRate {
    #[default]
    AwaitingBaseline,
    Tracking {
        usage: Duration,
        at: Instant,
        scope: Option<u64>,
    },
}

enum CpuStep {
    Percent(u32),
    Pending,
    Unchanged,
}

impl CpuRate {
    fn reset(&mut self) {
        *self = Self::AwaitingBaseline;
    }

    fn observe(&mut self, usage: Duration, at: Instant, scope: Option<u64>) -> CpuStep {
        let (previous_usage, previous_at) = match *self {
            Self::Tracking {
                usage,
                at,
                scope: previous_scope,
            } if previous_scope == scope => (usage, at),
            _ => {
                *self = Self::Tracking { usage, at, scope };
                return CpuStep::Pending;
            }
        };
        let wall = at.saturating_duration_since(previous_at);
        if wall.is_zero() {
            return CpuStep::Unchanged;
        }
        if usage < previous_usage {
            *self = Self::Tracking { usage, at, scope };
            return CpuStep::Pending;
        }
        let tenths = usage_tenths(usage.saturating_sub(previous_usage), wall);
        *self = Self::Tracking { usage, at, scope };
        CpuStep::Percent(tenths)
    }
}

fn usage_tenths(usage: Duration, wall: Duration) -> u32 {
    let wall_ns = wall.as_nanos();
    if wall_ns == 0 {
        return 0;
    }
    let tenths = usage.as_nanos().saturating_mul(1_000) / wall_ns;
    u32::try_from(tenths).unwrap_or(u32::MAX)
}

fn fold_sample(
    rate: &mut CpuRate,
    previous_cpu: Option<u32>,
    reading: CgroupReading,
    cpu_scope: Option<u64>,
    at: Instant,
) -> ContainerSample {
    let cpu_tenths = match reading.cpu {
        Some(counter) => match rate.observe(counter.usage, at, cpu_scope) {
            CpuStep::Percent(tenths) => Some(tenths),
            CpuStep::Pending => None,
            CpuStep::Unchanged => previous_cpu,
        },
        None => {
            rate.reset();
            None
        }
    };
    ContainerSample {
        memory: reading.memory,
        cpu_tenths,
    }
}

fn publish(sample: ContainerSample, scopes: CgroupScopes) {
    let mut guard = LATEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = LatestSample {
        sample,
        at: Some(SystemTime::now()),
        scopes,
    };
}

fn observe_process(layout: &mut CgroupLayout) -> Observation {
    static LAYOUT: Once = Once::new();
    LAYOUT.call_once(|| {
        let layout = memory_layout(Path::new("/proc"), Path::new("/sys/fs/cgroup"));
        tracing::info!("{}", layout.line());
    });
    let reading = read_scoped_proc_cgroup(Path::new("/proc"), Path::new("/sys/fs/cgroup"), layout);
    report_memory_source(reading.counters.memory);
    Observation {
        reading,
        at: Instant::now(),
    }
}

async fn sample_loop() {
    let mut layout = CgroupLayout::default();
    let mut rate = CpuRate::default();
    let mut cpu_tenths = None;
    let mut tick = tokio::time::interval(SAMPLE_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = crate::shutdown_signal() => break,
            _ = tick.tick() => {}
        }
        let (next_layout, observed) = tokio::task::spawn_blocking(move || {
            let observed = observe_process(&mut layout);
            (layout, observed)
        })
        .await
        .unwrap_or_else(|_| {
            (
                CgroupLayout::default(),
                Observation {
                    reading: ScopedReading::default(),
                    at: Instant::now(),
                },
            )
        });
        layout = next_layout;
        let sample = fold_sample(
            &mut rate,
            cpu_tenths,
            observed.reading.counters,
            observed.reading.scopes.cpu.first().copied(),
            observed.at,
        );
        cpu_tenths = sample.cpu_tenths;
        publish(sample, observed.reading.scopes);
    }
}

/// Counters at a cgroup mount when `/proc/self/cgroup` itself cannot be read.
fn read_mount_root(mount: &Path, host_total: impl FnOnce() -> Option<u64>) -> CgroupReading {
    CgroupReading {
        memory: read_memory(mount, host_total),
        cpu: read_cpu(mount),
    }
}

enum MountKind {
    Unified,
    Controllers {
        memory: bool,
        cpu: bool,
        cpuacct: bool,
    },
}

struct MountedCgroup {
    root: String,
    point: PathBuf,
    kind: MountKind,
}

impl MountedCgroup {
    fn is_unified(&self) -> bool {
        matches!(self.kind, MountKind::Unified)
    }

    fn is_v1_memory(&self) -> bool {
        matches!(self.kind, MountKind::Controllers { memory: true, .. })
    }

    fn is_v1_cpu(&self) -> bool {
        match self.kind {
            MountKind::Controllers { cpu, cpuacct, .. } => cpu || cpuacct,
            MountKind::Unified => false,
        }
    }

    fn has_cpuacct(&self) -> bool {
        matches!(self.kind, MountKind::Controllers { cpuacct: true, .. })
    }
}

struct CgroupEntry {
    unified: bool,
    memory: bool,
    cpu: bool,
    path: String,
}

fn read_resolved_cgroup(
    memory_dirs: &[CgroupDir],
    cpu_dirs: &[CgroupDir],
    host_total: impl Fn() -> Option<u64>,
    boot_id: Option<&str>,
) -> ScopedReading {
    let memory = first_reading(memory_dirs, |dir| read_memory(dir, &host_total));
    let cpu = first_reading(cpu_dirs, read_cpu);
    let boot_id = boot_id.map(str::trim).filter(|id| {
        id.len() == 36
            && id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    });
    let lineage = |dir: &CgroupDir| boot_id.map(|id| dir.lineage(id)).unwrap_or_default();
    let memory_scope = memory.map(|(dir, _)| lineage(dir)).unwrap_or_default();
    let cpu_scope = cpu
        .map(|(dir, _)| {
            if memory.is_some_and(|(memory_dir, _)| memory_dir == dir) {
                memory_scope.clone()
            } else {
                lineage(dir)
            }
        })
        .unwrap_or_default();
    ScopedReading {
        counters: CgroupReading {
            memory: memory.map(|(_, memory)| memory),
            cpu: cpu.map(|(_, cpu)| cpu),
        },
        scopes: CgroupScopes {
            memory: memory_scope,
            cpu: cpu_scope,
        },
    }
}

#[derive(Clone, PartialEq, Eq)]
struct CgroupDir {
    path: PathBuf,
    mount: PathBuf,
}

impl CgroupDir {
    #[cfg(target_os = "linux")]
    fn lineage(&self, boot_id: &str) -> Vec<u64> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        use std::os::unix::fs::MetadataExt;

        const MAX_ANCESTORS: usize = 32;
        let mut lineage = Vec::new();
        let mut device = None;
        for ancestor in self.path.ancestors().take(MAX_ANCESTORS) {
            let Ok(metadata) = std::fs::metadata(ancestor) else {
                break;
            };
            if !metadata.is_dir() || device.is_some_and(|dev| metadata.dev() != dev) {
                break;
            }
            device = Some(metadata.dev());
            let mut token = DefaultHasher::new();
            (boot_id, metadata.dev(), metadata.ino()).hash(&mut token);
            lineage.push(token.finish());
            if ancestor == self.mount {
                break;
            }
        }
        lineage
    }

    #[cfg(not(target_os = "linux"))]
    fn lineage(&self, _boot_id: &str) -> Vec<u64> {
        Vec::new()
    }
}

// The first candidate that yields a reading, shared by the reader and the layout line.
fn first_reading<T>(
    dirs: &[CgroupDir],
    read: impl Fn(&Path) -> Option<T>,
) -> Option<(&CgroupDir, T)> {
    dirs.iter().find_map(|dir| Some((dir, read(&dir.path)?)))
}

// The directory supplying the reading, or the first candidate when none does.
fn supplying_dir<T>(dirs: &[CgroupDir], read: impl Fn(&Path) -> Option<T>) -> Option<PathBuf> {
    first_reading(dirs, read)
        .map(|(dir, _)| dir)
        .or(dirs.first())
        .map(|dir| dir.path.clone())
}

/// Candidate memory and CPU directories, in reading order.
fn cgroup_dirs(cgroup_text: &str, mountinfo: &str) -> (Vec<CgroupDir>, Vec<CgroupDir>) {
    let mounts = parse_mountinfo(mountinfo);
    let mut memory_dirs = Vec::new();
    let mut cpu_dirs = Vec::new();
    for raw in cgroup_text.lines() {
        let Some(entry) = parse_cgroup_line(raw) else {
            continue;
        };
        if entry.unified {
            let matched = longest_root_mounts(&mounts, &entry.path, MountedCgroup::is_unified);
            let dirs = mount_dirs(&matched, &entry.path);
            memory_dirs.extend_from_slice(&dirs);
            cpu_dirs.extend(dirs);
            continue;
        }
        if entry.memory {
            let matched = longest_root_mounts(&mounts, &entry.path, MountedCgroup::is_v1_memory);
            memory_dirs.extend(mount_dirs(&matched, &entry.path));
        }
        if entry.cpu {
            let matched = longest_root_mounts(&mounts, &entry.path, MountedCgroup::is_v1_cpu);
            let ordered = prefer_cpuacct(&matched);
            cpu_dirs.extend(mount_dirs(&ordered, &entry.path));
        }
    }
    // A nested bind can keep the same device number across its mount boundary.
    for dir in memory_dirs.iter_mut().chain(&mut cpu_dirs) {
        if let Some(boundary) = mounts
            .iter()
            .map(|mount| &mount.point)
            .filter(|point| dir.path.starts_with(point) && point.starts_with(&dir.mount))
            .max_by_key(|point| point.as_os_str().len())
        {
            dir.mount.clone_from(boundary);
        }
    }
    (memory_dirs, cpu_dirs)
}

fn parse_mountinfo(text: &str) -> Vec<MountedCgroup> {
    let mut mounts = Vec::new();
    for raw in text.lines() {
        if let Some(mount) = parse_mount_line(raw) {
            mounts.push(mount);
        }
    }
    mounts
}

// Field 4 is the root and field 5 is the mount point. Optional fields end at "-".
fn parse_mount_line(raw: &str) -> Option<MountedCgroup> {
    let fields: Vec<&str> = raw.split_whitespace().collect();
    let dash = fields.iter().position(|field| *field == "-")?;
    if dash < 6 || dash + 3 >= fields.len() {
        return None;
    }
    let root_raw = unescape_mount_field(fields[3])?;
    let point_raw = unescape_mount_field(fields[4])?;
    let root = normalize_mount_path(&root_raw)?;
    let point = normalize_mount_path(&point_raw)?;
    if !root.starts_with('/') || !point.starts_with('/') {
        return None;
    }
    let kind = match fields[dash + 1] {
        "cgroup2" => MountKind::Unified,
        "cgroup" => {
            let (memory, cpu, cpuacct) = super_controllers(fields[dash + 3]);
            MountKind::Controllers {
                memory,
                cpu,
                cpuacct,
            }
        }
        _ => return None,
    };
    Some(MountedCgroup {
        root,
        point: PathBuf::from(point),
        kind,
    })
}

fn unescape_mount_field(field: &str) -> Option<String> {
    let bytes = field.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'\\' {
            decoded.push(bytes[index]);
            index += 1;
            continue;
        }
        let digits = bytes.get(index + 1..index + 4)?;
        let mut value = 0u16;
        for digit in digits {
            if !matches!(*digit, b'0'..=b'7') {
                return None;
            }
            value = value * 8 + u16::from(*digit - b'0');
        }
        decoded.push(u8::try_from(value).ok()?);
        index += 4;
    }
    String::from_utf8(decoded).ok()
}

fn normalize_mount_path(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    if path == "/" {
        return Some("/".to_string());
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        Some("/".to_string())
    } else {
        Some(trimmed.to_string())
    }
}

// Controllers are exact super-option tokens, not mount-point path names.
fn super_controllers(opts: &str) -> (bool, bool, bool) {
    let mut memory = false;
    let mut cpu = false;
    let mut cpuacct = false;
    for token in opts.split(',') {
        match token {
            "memory" => memory = true,
            "cpu" => cpu = true,
            "cpuacct" => cpuacct = true,
            _ => {}
        }
    }
    (memory, cpu, cpuacct)
}

fn parse_cgroup_line(raw: &str) -> Option<CgroupEntry> {
    let line = raw.trim();
    if line.is_empty() {
        return None;
    }
    let (id, rest) = line.split_once(':')?;
    let (controllers, path) = rest.split_once(':')?;
    if id == "0" && controllers.is_empty() {
        return Some(CgroupEntry {
            unified: true,
            memory: false,
            cpu: false,
            path: path.to_string(),
        });
    }
    let memory = controller_listed(controllers, "memory");
    let cpu = controller_listed(controllers, "cpu") || controller_listed(controllers, "cpuacct");
    if !(memory || cpu) {
        return None;
    }
    Some(CgroupEntry {
        unified: false,
        memory,
        cpu,
        path: path.to_string(),
    })
}

fn controller_listed(controllers: &str, wanted: &str) -> bool {
    for name in controllers.split(',') {
        if name == wanted {
            return true;
        }
    }
    false
}

fn cgroup_relative<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let path = path.trim();
    if !path.starts_with('/') || !root.starts_with('/') {
        return None;
    }
    if root == "/" {
        return Some(path);
    }
    if path == root {
        return Some("/");
    }
    let rest = path.strip_prefix(root)?;
    rest.starts_with('/').then_some(rest)
}

// Only the longest matching root. A shorter root is not a fallback.
fn longest_root_mounts<'a>(
    mounts: &'a [MountedCgroup],
    cgroup_path: &str,
    mut accept: impl FnMut(&MountedCgroup) -> bool,
) -> Vec<&'a MountedCgroup> {
    let mut best_len = 0usize;
    let mut matched = Vec::new();
    for mount in mounts {
        if !accept(mount) || cgroup_relative(cgroup_path, &mount.root).is_none() {
            continue;
        }
        let len = mount.root.len();
        if len > best_len {
            best_len = len;
            matched.clear();
        }
        if len == best_len {
            matched.push(mount);
        }
    }
    matched
}

// Same-root CPU mounts: cpuacct before a cpu-only mount, in mountinfo order.
fn prefer_cpuacct<'a>(mounts: &[&'a MountedCgroup]) -> Vec<&'a MountedCgroup> {
    let mut preferred = Vec::new();
    let mut rest = Vec::new();
    for mount in mounts {
        if mount.has_cpuacct() {
            preferred.push(*mount);
        } else {
            rest.push(*mount);
        }
    }
    preferred.extend(rest);
    preferred
}

fn mount_dirs(mounts: &[&MountedCgroup], cgroup_path: &str) -> Vec<CgroupDir> {
    let mut dirs = Vec::new();
    for mount in mounts {
        let Some(relative) = cgroup_relative(cgroup_path, &mount.root) else {
            continue;
        };
        if let Some(dir) = join_cgroup(&mount.point, relative) {
            dirs.push(CgroupDir {
                path: dir,
                mount: mount.point.clone(),
            });
        }
    }
    dirs
}

fn join_cgroup(mount: &Path, proc_path: &str) -> Option<PathBuf> {
    let relative = proc_path.trim();
    if !relative.starts_with('/') {
        return None;
    }
    let relative = relative.trim_start_matches('/');
    if relative.is_empty() {
        return Some(mount.to_path_buf());
    }
    let mut out = mount.to_path_buf();
    for part in relative.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        out.push(part);
    }
    Some(out)
}

fn read_memory(dir: &Path, host_total: impl FnOnce() -> Option<u64>) -> Option<MemoryUse> {
    let v2_path = dir.join("memory.current");
    if let Some(text) = read_limited(&v2_path) {
        return parse_v2_memory(dir, &text);
    }
    if v2_path.exists() {
        return memory_input(None, "memory.current");
    }
    let v1_path = dir.join("memory.usage_in_bytes");
    let name = missing_memory_usage_name(
        v1_path.exists(),
        dir.join("memory.stat").exists(),
        dir.join("cgroup.controllers").exists(),
    );
    let text = memory_input(read_limited(&v1_path), name)?;
    parse_v1_memory(dir, &text, host_total)
}

fn missing_memory_usage_name(
    has_v1_usage: bool,
    has_stat: bool,
    has_controllers: bool,
) -> &'static str {
    if has_controllers || (has_stat && !has_v1_usage) {
        "memory.current"
    } else {
        "memory.usage_in_bytes"
    }
}

// The boolean distinguishes verified absence from unreadable/invalid input.
static FIRST_MISSING: OnceLock<(&'static str, bool)> = OnceLock::new();

// Remember only a fixed file/key name, never the resolved cgroup path or contents.
fn memory_input<T>(value: Option<T>, name: &'static str) -> Option<T> {
    if value.is_none() {
        let _ = FIRST_MISSING.set((name, false));
    }
    value
}

// Log once, the first time memory is unavailable or needed a fallback source.
fn report_memory_source(memory: Option<MemoryUse>) {
    static REPORTED: Once = Once::new();
    let source = memory.map(|memory| memory.source);
    if source != Some(MemorySource::CgroupStat) {
        REPORTED.call_once(|| {
            let (name, absent) = FIRST_MISSING.get().copied().unwrap_or(("none", false));
            if name == "memory.stat" && absent && source == Some(MemorySource::CgroupUsage) {
                tracing::info!(
                    name,
                    ?source,
                    "container memory fallback: memory.stat absent; usage includes page cache"
                );
            } else {
                let outcome = source.map_or("unavailable", |_| "fallback");
                tracing::warn!(
                    name,
                    ?source,
                    "container memory {outcome}: cgroup file or key missing, unreadable, or invalid"
                );
            }
        });
    }
}

fn read_memory_limit(dir: &Path, name: &'static str) -> Option<MemoryLimit> {
    let path = dir.join(name);
    if let Some(text) = read_limited(&path) {
        return memory_input(parse_memory_max(&text), name);
    }
    // An unreadable existing file is not evidence of an unlimited cgroup.
    if matches!(path.try_exists(), Ok(false)) {
        return Some(MemoryLimit::Unlimited);
    }
    memory_input(None, name)
}

// A missing optional stat file is expected on some hosts. Keep failed reads
// distinct so an existing unreadable file still produces a warning.
fn read_memory_stat(dir: &Path) -> Option<String> {
    let path = dir.join("memory.stat");
    let stat = read_limited(&path);
    if stat.is_none() {
        let absent = matches!(path.try_exists(), Ok(false));
        let _ = FIRST_MISSING.set(("memory.stat", absent));
    }
    stat
}

fn parse_v2_memory(dir: &Path, current_text: &str) -> Option<MemoryUse> {
    let current = memory_input(parse_u64_token(current_text), "memory.current")?;
    let Some(stat) = read_memory_stat(dir) else {
        return usage_only(current, read_memory_limit(dir, "memory.max")?);
    };
    // Type-based file/shmem counters cannot reconstruct the inactive file list:
    // file-backed unevictable pages are in file but not active/inactive_file,
    // and the combined unevictable counter does not identify their share.
    // Keep memory unavailable when the actual inactive_file counter is absent.
    memory_use(current, &stat, read_memory_limit(dir, "memory.max")?, None)
}

fn parse_v1_memory(
    dir: &Path,
    current_text: &str,
    host_total: impl FnOnce() -> Option<u64>,
) -> Option<MemoryUse> {
    let current = memory_input(parse_u64_token(current_text), "memory.usage_in_bytes")?;
    let Some(stat) = read_memory_stat(dir) else {
        return usage_only(current, read_v1_memory_limit(dir, host_total)?);
    };
    let fallback = stat_value(&stat, "total_inactive_file");
    memory_use(
        current,
        &stat,
        read_v1_memory_limit(dir, host_total)?,
        fallback,
    )
}

// Only v1 reports "no limit" as a huge page-rounded number; v2 uses `max`.
// A v1 limit at or above the host's memory is the host ceiling, not a cap.
// Accepted known limits: (a) where the host meminfo file reports the
// container's own cap as MemTotal (LXCFS, gVisor), a real cap equal to it
// shows as no limit; (b) a cgroup v2 numeric memory.max at or above host
// memory is still shown, because only v1 uses the host-total check.
fn read_v1_memory_limit(
    dir: &Path,
    host_total: impl FnOnce() -> Option<u64>,
) -> Option<MemoryLimit> {
    match read_memory_limit(dir, "memory.limit_in_bytes")? {
        MemoryLimit::Bytes(bytes)
            if bytes >= V1_UNLIMITED_BYTES || host_total().is_some_and(|total| bytes >= total) =>
        {
            Some(MemoryLimit::Unlimited)
        }
        limit => Some(limit),
    }
}

// Without memory.stat there is no inactive file counter; report labeled raw usage.
fn usage_only(current: u64, limit: MemoryLimit) -> Option<MemoryUse> {
    Some(MemoryUse {
        program_bytes: current,
        limit,
        source: MemorySource::CgroupUsage,
    })
}

fn memory_use(
    current: u64,
    stat_text: &str,
    limit: MemoryLimit,
    fallback: Option<u64>,
) -> Option<MemoryUse> {
    // Keep malformed primary counters unavailable; fallback is for absent keys.
    let inactive = if stat_text
        .lines()
        .any(|line| line.split_whitespace().next() == Some("inactive_file"))
    {
        stat_value(stat_text, "inactive_file")
    } else {
        fallback
    };
    let inactive = memory_input(inactive, "inactive_file")?;
    Some(MemoryUse {
        program_bytes: current.saturating_sub(inactive),
        limit,
        source: MemorySource::CgroupStat,
    })
}

fn read_cpu(dir: &Path) -> Option<CpuCounter> {
    if let Some(text) = read_limited(&dir.join("cpu.stat"))
        && let Some(usec) = stat_value(&text, "usage_usec")
    {
        return Some(CpuCounter {
            usage: Duration::from_micros(usec),
        });
    }
    let nanos = parse_u64_token(&read_limited(&dir.join("cpuacct.usage"))?)?;
    Some(CpuCounter {
        usage: Duration::from_nanos(nanos),
    })
}

fn read_cpu_limit(dir: &Path) -> Option<CpuLimit> {
    if let Some(text) = read_limited(&dir.join("cpu.max")) {
        return parse_cpu_max(&text);
    }
    let quota: i64 = read_limited(&dir.join("cpu.cfs_quota_us"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    if quota < 0 {
        return Some(CpuLimit::Unlimited);
    }
    let period = parse_u64_token(&read_limited(&dir.join("cpu.cfs_period_us"))?)?;
    cpu_millicores(u64::try_from(quota).ok()?, period)
}

fn parse_cpu_max(text: &str) -> Option<CpuLimit> {
    let mut parts = text.split_whitespace();
    let quota = parts.next()?;
    let period = match parts.next() {
        Some(period) => period.parse().ok()?,
        None => 100_000,
    };
    if quota == "max" {
        return Some(CpuLimit::Unlimited);
    }
    cpu_millicores(quota.parse().ok()?, period)
}

fn cpu_millicores(quota: u64, period: u64) -> Option<CpuLimit> {
    if quota == 0 || period == 0 {
        return None;
    }
    Some(CpuLimit::Millicores(quota.saturating_mul(1000) / period))
}

fn read_limited(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.by_ref()
        .take(u64::from(u32::try_from(MAX_CGROUP_FILE_BYTES).ok()? + 1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_CGROUP_FILE_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn parse_u64_token(text: &str) -> Option<u64> {
    text.split_whitespace().next()?.parse().ok()
}

fn parse_memory_max(text: &str) -> Option<MemoryLimit> {
    let token = text.split_whitespace().next()?;
    if token == "max" {
        return Some(MemoryLimit::Unlimited);
    }
    Some(MemoryLimit::Bytes(token.parse().ok()?))
}

fn stat_value(text: &str, key: &str) -> Option<u64> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        if name == key {
            return parts.next()?.parse().ok();
        }
    }
    None
}

/// Startup diagnostic fields, logged by [`MemoryLayout::line`] as one line.
struct MemoryLayout {
    proc_cgroup: String,
    mounts: String,
    dir: String,
    files: String,
    key_files: String,
    cpu_dir: String,
    cpu_files: String,
    cpu_key_files: String,
}

impl MemoryLayout {
    // At most 2 KiB including names and separators. The raw /proc text comes
    // last, so truncation removes it before the resolved directories and files.
    fn line(&self) -> String {
        let line = format!(
            "cgroup memory layout cgroup_dir={:?} memory_files={:?} key_files={:?} \
             cpu_dir={:?} cpu_files={:?} cpu_key_files={:?} proc_self_cgroup={:?} cgroup_mounts={:?}",
            self.dir,
            self.files,
            self.key_files,
            self.cpu_dir,
            self.cpu_files,
            self.cpu_key_files,
            self.proc_cgroup,
            self.mounts,
        );
        one_line(&line, LAYOUT_LINE_BYTES)
    }
}

fn memory_layout(proc: &Path, mount_root: &Path) -> MemoryLayout {
    let cgroup = read_limited(&proc.join("self/cgroup"));
    let mountinfo = read_limited(&proc.join("self/mountinfo"));
    // Name the directories read_process_cgroup reads from. Reading the
    // candidates here records the same first missing input as that read.
    let (dir, cpu_dir) = match (&cgroup, &mountinfo) {
        (None, _) => (
            Some(mount_root.to_path_buf()),
            Some(mount_root.to_path_buf()),
        ),
        (Some(text), Some(info)) => {
            let (memory_dirs, cpu_dirs) = cgroup_dirs(text, info);
            (
                // The host total only changes the limit, never which dir reads.
                supplying_dir(&memory_dirs, |dir| read_memory(dir, || None)),
                supplying_dir(&cpu_dirs, read_cpu),
            )
        }
        (Some(_), None) => (None, None),
    };
    let mounts = mountinfo.as_deref().map_or("unreadable".into(), |info| {
        let lines = info.lines().filter(|line| {
            let fstype = line
                .split(" - ")
                .nth(1)
                .unwrap_or("")
                .split_whitespace()
                .next();
            matches!(fstype, Some("cgroup" | "cgroup2"))
        });
        lines.collect::<Vec<_>>().join("\n")
    });
    let none = || ("none".to_string(), "none".to_string());
    let (files, key_files) = dir
        .as_deref()
        .map_or_else(none, |dir| dir_files(dir, &["memory"], &KEY_MEMORY_FILES));
    let (cpu_files, cpu_key_files) = cpu_dir.as_deref().map_or_else(none, |dir| {
        dir_files(dir, &["cpu.", "cpuacct."], &KEY_CPU_FILES)
    });
    let shown = |dir: Option<PathBuf>| dir.map_or("none".into(), |dir| dir.display().to_string());
    MemoryLayout {
        proc_cgroup: one_line(cgroup.as_deref().unwrap_or("unreadable"), 512),
        mounts: one_line(&mounts, 768),
        dir: one_line(&shown(dir), 256),
        files: one_line(&files, 320),
        key_files: one_line(&key_files, 320),
        cpu_dir: one_line(&shown(cpu_dir), 256),
        cpu_files: one_line(&cpu_files, 320),
        cpu_key_files: one_line(&cpu_key_files, 256),
    }
}

// Sorted names with a listed prefix, and each key file's state: missing,
// unreadable, or readable with its counter value.
fn dir_files(dir: &Path, prefixes: &[&str], keys: &[&'static str]) -> (String, String) {
    let names = std::fs::read_dir(dir).map(|entries| {
        let names = entries.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
        let mut names: Vec<String> = names
            .filter(|name| prefixes.iter().any(|prefix| name.starts_with(prefix)))
            .collect();
        names.sort();
        names.join(",")
    });
    let states = keys.iter().map(|name| {
        let path = dir.join(name);
        let state = match (read_limited(&path), path.try_exists()) {
            (Some(text), _) => key_value(name, &text)
                .filter(|value| !value.is_empty())
                .map_or("readable".into(), |value| format!("readable:{value}")),
            (None, Ok(false)) => "missing".into(),
            (None, _) => "unreadable".into(),
        };
        format!("{name}={state}")
    });
    (
        names.unwrap_or_else(|_| "unreadable".into()),
        states.collect::<Vec<_>>().join(" "),
    )
}

// The counters the readers use from stat files; other files' leading tokens.
fn key_value(name: &str, text: &str) -> Option<String> {
    let key = match name {
        "cpu.stat" => "usage_usec",
        "memory.stat" if stat_value(text, "inactive_file").is_some() => "inactive_file",
        "memory.stat" => "total_inactive_file",
        _ => {
            return Some(
                text.split_whitespace()
                    .take(4)
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
    };
    stat_value(text, key).map(|value| format!("{key}={value}"))
}

// Joins lines with " | ", blanks other control characters and caps the byte length.
fn one_line(text: &str, cap: usize) -> String {
    let line = text
        .trim()
        .replace('\n', " | ")
        .replace(char::is_control, " ");
    if line.len() <= cap {
        return line;
    }
    let mut end = cap.saturating_sub(TRUNCATED.len());
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{TRUNCATED}", &line[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn read_mounted_cgroup(
        cgroup_text: &str,
        mountinfo: &str,
        host_total: Option<u64>,
    ) -> CgroupReading {
        read_scoped_cgroup(cgroup_text, mountinfo, host_total, None).counters
    }

    fn read_scoped_cgroup(
        cgroup_text: &str,
        mountinfo: &str,
        host_total: Option<u64>,
        boot_id: Option<&str>,
    ) -> ScopedReading {
        let (memory_dirs, cpu_dirs) = cgroup_dirs(cgroup_text, mountinfo);
        read_resolved_cgroup(&memory_dirs, &cpu_dirs, || host_total, boot_id)
    }

    struct TempTree {
        path: PathBuf,
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn temp_tree() -> TempTree {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("jmg-cgroup-{n}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TempTree { path }
    }

    fn write_files(dir: &Path, files: &[(&str, &str)]) {
        for (name, body) in files {
            let path = dir.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, body).unwrap();
        }
    }

    fn v2_mount_line(root: &str, point: &Path) -> String {
        let point = point.to_str().unwrap();
        format!(
            "21 1 0:21 {root} {point} rw,nosuid,nodev,noexec,relatime shared:1 master:2 - cgroup2 cgroup rw,nsdelegate"
        )
    }

    fn v1_mount_line(root: &str, point: &Path, controllers: &str) -> String {
        let point = point.to_str().unwrap();
        format!(
            "36 35 0:31 {root} {point} rw,nosuid,nodev,noexec,relatime shared:1 master:2 - cgroup cgroup rw,{controllers}"
        )
    }

    #[test]
    fn v2_layout_parses_max_and_subtracts_inactive_file() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.current", "1000\n"),
                ("memory.stat", "anon 10\ninactive_file 100\nactive_file 5\n"),
                ("memory.max", "  max\n"),
                (
                    "cpu.stat",
                    "usage_usec 5000\nuser_usec 4000\nsystem_usec 1000\n",
                ),
            ],
        );
        let reading = read_cgroup(Some(&tree.path), Some(&tree.path));
        let memory = reading.memory.unwrap();
        assert_eq!(memory.program_bytes, 900);
        assert_eq!(memory.limit, MemoryLimit::Unlimited);
        assert_eq!(memory.source, MemorySource::CgroupStat);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_micros(5_000));
    }

    #[test]
    fn v2_numeric_limit_and_saturated_subtraction() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.current", "100\n"),
                ("memory.stat", "inactive_file 150\n"),
                ("memory.max", "8192\n"),
            ],
        );
        let memory = read_cgroup(Some(&tree.path), None).memory.unwrap();
        assert_eq!(memory.program_bytes, 0);
        assert_eq!(memory.limit, MemoryLimit::Bytes(8192));
    }

    #[test]
    fn v1_layout_parses_max_cpuacct_and_subtracts_inactive_file() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.usage_in_bytes", "3000\n"),
                ("memory.stat", "rss 2000\ninactive_file 250\n"),
                ("memory.limit_in_bytes", "max\n"),
                ("cpuacct.usage", "1500000\n"),
            ],
        );
        let reading = read_cgroup(Some(&tree.path), Some(&tree.path));
        let memory = reading.memory.unwrap();
        assert_eq!(memory.program_bytes, 2_750);
        assert_eq!(memory.limit, MemoryLimit::Unlimited);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_nanos(1_500_000));
    }

    #[test]
    fn v1_page_rounded_limit_is_unlimited_and_the_value_below_it_is_not() {
        let unlimited = temp_tree();
        write_files(
            &unlimited.path,
            &[
                ("memory.usage_in_bytes", "10\n"),
                ("memory.stat", "inactive_file 1\n"),
                ("memory.limit_in_bytes", "9223372036854771712\n"),
            ],
        );
        assert_eq!(
            read_cgroup(Some(&unlimited.path), None)
                .memory
                .unwrap()
                .limit,
            MemoryLimit::Unlimited
        );

        let limited = temp_tree();
        let below = (V1_UNLIMITED_BYTES - 1).to_string();
        write_files(
            &limited.path,
            &[
                ("memory.usage_in_bytes", "10\n"),
                ("memory.stat", "inactive_file 1\n"),
                ("memory.limit_in_bytes", &below),
            ],
        );
        assert_eq!(
            read_cgroup(Some(&limited.path), None).memory.unwrap().limit,
            MemoryLimit::Bytes(V1_UNLIMITED_BYTES - 1)
        );
    }

    #[test]
    fn v2_numeric_limit_at_the_v1_sentinel_is_a_real_limit() {
        for stat in [Some("inactive_file 1\n"), None] {
            let tree = temp_tree();
            let mut files = vec![
                ("memory.current", "10\n"),
                ("memory.max", "9223372036854771712\n"),
            ];
            files.extend(stat.map(|stat| ("memory.stat", stat)));
            write_files(&tree.path, &files);
            assert_eq!(
                read_cgroup(Some(&tree.path), None).memory.unwrap().limit,
                MemoryLimit::Bytes(9_223_372_036_854_771_712),
                "memory.stat present: {}",
                stat.is_some()
            );
        }
    }

    // The paused clock supplies a fixed sample instant.
    #[tokio::test(start_paused = true)]
    async fn neither_layout_readable_is_unavailable() {
        let empty = temp_tree();
        let reading = read_cgroup(Some(&empty.path), Some(&empty.path));
        assert_eq!(reading, CgroupReading::default());
        let sample = fold_sample(
            &mut CpuRate::default(),
            None,
            reading,
            None,
            tokio::time::Instant::now().into_std(),
        );
        assert_eq!(sample, ContainerSample::unavailable());

        let unrelated = temp_tree();
        write_files(
            &unrelated.path,
            &[("meminfo", "MemTotal: 1\n"), ("stat", "cpu 1 2 3\n")],
        );
        assert_eq!(
            read_cgroup(Some(&unrelated.path), Some(&unrelated.path)),
            CgroupReading::default()
        );
        assert_eq!(
            read_cgroup(Some(Path::new("/no/such/jmodguard-cgroup")), None),
            CgroupReading::default()
        );
    }

    #[test]
    fn v2_missing_memory_max_is_unlimited() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.current", "1000\n"),
                ("memory.stat", "inactive_file 100\n"),
            ],
        );
        assert_eq!(
            read_cgroup(Some(&tree.path), None).memory,
            Some(MemoryUse {
                program_bytes: 900,
                limit: MemoryLimit::Unlimited,
                source: MemorySource::CgroupStat,
            })
        );
    }

    #[test]
    fn v2_missing_inactive_file_with_unevictable_pages_is_unavailable() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.current", "1000\n"),
                (
                    "memory.stat",
                    "anon 600\nfile 400\nshmem 300\nactive_file 50\nunevictable 50\ninactive_file 0\n",
                ),
                ("memory.max", "2048\n"),
                ("cpu.stat", "usage_usec 5000\n"),
            ],
        );
        assert_eq!(
            read_cgroup(Some(&tree.path), None).memory,
            Some(MemoryUse {
                program_bytes: 1000,
                limit: MemoryLimit::Bytes(2048),
                source: MemorySource::CgroupStat,
            })
        );
        // The 50 file-backed unevictable bytes are in file, but are neither
        // active nor inactive file cache. Removing only the primary counter
        // must not turn them into a cache deduction.
        write_files(
            &tree.path,
            &[(
                "memory.stat",
                "anon 600\nfile 400\nshmem 300\nactive_file 50\nunevictable 50\n",
            )],
        );
        let reading = read_cgroup(Some(&tree.path), Some(&tree.path));
        assert_eq!(reading.memory, None);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_micros(5000));
    }

    #[test]
    fn missing_inactive_file_does_not_pretend_current_is_program_use() {
        let tree = temp_tree();
        // Neither partial nor complete type-based counters establish the list.
        for stat in [
            "anon 1000\n",
            "file 400\n",
            "active_file 150\n",
            "anon 600\nfile 400\nactive_file 50\n",
            "anon 600\nfile 400\nactive_file 50\nshmem 300\n",
            "anon 600\nfile 400\nactive_file 50\nshmem 300\nunevictable 0\n",
        ] {
            write_files(
                &tree.path,
                &[
                    ("memory.current", "1000\n"),
                    ("memory.stat", stat),
                    ("memory.max", "max\n"),
                ],
            );
            assert!(
                read_cgroup(Some(&tree.path), None).memory.is_none(),
                "{stat}"
            );
        }
    }

    #[test]
    fn missing_memory_usage_diagnostic_matches_layout() {
        for (has_v1_usage, has_stat, has_controllers, expected) in [
            (false, true, false, "memory.current"),
            (false, false, true, "memory.current"),
            (false, true, true, "memory.current"),
            (true, true, false, "memory.usage_in_bytes"),
            (true, false, false, "memory.usage_in_bytes"),
            (false, false, false, "memory.usage_in_bytes"),
        ] {
            assert_eq!(
                missing_memory_usage_name(has_v1_usage, has_stat, has_controllers),
                expected
            );
        }
    }

    #[test]
    fn root_with_only_memory_stat_and_cpu_stat_keeps_memory_unavailable() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                (
                    "memory.stat",
                    "anon 600\nfile 400\nactive_file 150\ninactive_file 250\n",
                ),
                ("cpu.stat", "usage_usec 5000\n"),
            ],
        );
        // Root memory.stat alone must not be treated as container usage.
        let reading = read_mount_root(&tree.path, || None);
        assert_eq!(reading.memory, None);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_micros(5000));
    }

    #[test]
    fn v1_missing_limit_is_unlimited() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.usage_in_bytes", "1000\n"),
                ("memory.stat", "inactive_file 100\n"),
            ],
        );
        assert_eq!(
            read_cgroup(Some(&tree.path), None).memory,
            Some(MemoryUse {
                program_bytes: 900,
                limit: MemoryLimit::Unlimited,
                source: MemorySource::CgroupStat,
            })
        );
    }

    #[test]
    fn v1_missing_inactive_file_uses_total_inactive_file() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.usage_in_bytes", "1000\n"),
                ("memory.stat", "rss 700\ntotal_inactive_file 250\n"),
                ("memory.limit_in_bytes", "2048\n"),
            ],
        );
        assert_eq!(
            read_cgroup(Some(&tree.path), None).memory,
            Some(MemoryUse {
                program_bytes: 750,
                limit: MemoryLimit::Bytes(2048),
                source: MemorySource::CgroupStat,
            })
        );
    }

    #[test]
    fn v2_inconsistent_file_counters_do_not_invent_memory_usage() {
        let tree = temp_tree();
        for stat in [
            "file 100\nactive_file 150\nshmem 0\n",
            "file 1500\nactive_file 100\nshmem 0\n",
            "file 400\nactive_file 50\nshmem 500\n",
        ] {
            write_files(
                &tree.path,
                &[
                    ("memory.current", "1000\n"),
                    ("memory.stat", stat),
                    ("memory.max", "max\n"),
                ],
            );
            assert_eq!(read_cgroup(Some(&tree.path), None).memory, None, "{stat}");
        }
    }

    #[test]
    fn v2_primary_inactive_file_ignores_shmem() {
        let tree = temp_tree();
        for shmem in ["", "shmem 300\n", "shmem 500\n"] {
            let stat = format!("file 400\nactive_file 50\ninactive_file 100\n{shmem}");
            write_files(
                &tree.path,
                &[("memory.current", "1000\n"), ("memory.stat", &stat)],
            );
            assert_eq!(
                read_cgroup(Some(&tree.path), None)
                    .memory
                    .unwrap()
                    .program_bytes,
                900
            );
        }
    }

    #[test]
    fn present_invalid_or_unreadable_memory_limits_stay_unavailable() {
        for (current, limit) in [
            ("memory.current", "memory.max"),
            ("memory.usage_in_bytes", "memory.limit_in_bytes"),
        ] {
            let tree = temp_tree();
            for text in ["invalid\n", ""] {
                write_files(
                    &tree.path,
                    &[
                        (current, "1000\n"),
                        ("memory.stat", "inactive_file 100\n"),
                        (limit, text),
                    ],
                );
                assert!(read_cgroup(Some(&tree.path), None).memory.is_none());
            }
            std::fs::remove_file(tree.path.join(limit)).unwrap();
            std::fs::create_dir(tree.path.join(limit)).unwrap();
            assert!(read_cgroup(Some(&tree.path), None).memory.is_none());
        }
    }

    #[test]
    fn v2_proc_path_is_used_and_a_different_root_is_not() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("app/memory.current", "1000\n"),
                ("app/memory.stat", "inactive_file 100\n"),
                ("app/memory.max", "max\n"),
                ("app/cpu.stat", "usage_usec 9\n"),
                ("memory.current", "5\n"),
                ("memory.stat", "inactive_file 0\n"),
                ("memory.max", "9\n"),
                ("cpu.stat", "usage_usec 1\n"),
            ],
        );
        let info = format!("{}\n", v2_mount_line("/", &tree.path));
        let reading = read_mounted_cgroup("0::/app\n", &info, None);
        assert_eq!(reading.memory.unwrap().program_bytes, 900);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_micros(9));

        let elsewhere = read_mounted_cgroup("0::/other\n", &info, None);
        assert_eq!(elsewhere, CgroupReading::default());
    }

    #[test]
    fn v1_proc_controllers_select_their_directories() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory/app/memory.usage_in_bytes", "80\n"),
                ("memory/app/memory.stat", "inactive_file 30\n"),
                ("memory/app/memory.limit_in_bytes", "4096\n"),
                ("cpuacct/app/cpuacct.usage", "2000\n"),
            ],
        );
        let info = format!(
            "{}\n{}\n",
            v1_mount_line("/", &tree.path.join("memory"), "memory"),
            v1_mount_line("/", &tree.path.join("cpuacct"), "cpuacct"),
        );
        let reading = read_mounted_cgroup("2:cpu,cpuacct:/app\n1:memory:/app\n", &info, None);
        assert_eq!(reading.memory.unwrap().program_bytes, 50);
        assert_eq!(reading.memory.unwrap().limit, MemoryLimit::Bytes(4096));
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_nanos(2_000));
    }

    #[test]
    fn proc_parent_segments_are_rejected() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.current", "1000\n"),
                ("memory.stat", "inactive_file 1\n"),
                ("memory.max", "max\n"),
            ],
        );
        let info = format!("{}\n", v2_mount_line("/", &tree.path));
        let reading = read_mounted_cgroup("0::/../outside\n", &info, None);
        assert_eq!(reading, CgroupReading::default());
    }

    #[test]
    fn unreadable_proc_can_use_the_mount_root() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.current", "40\n"),
                ("memory.stat", "inactive_file 10\n"),
                ("memory.max", "max\n"),
            ],
        );
        let reading = read_mount_root(&tree.path, || None);
        assert_eq!(reading.memory.unwrap().program_bytes, 30);
    }

    #[tokio::test(start_paused = true)]
    async fn first_cpu_sample_is_not_a_percentage() {
        let mut rate = CpuRate::default();
        let started = tokio::time::Instant::now().into_std();
        let baseline = CgroupReading {
            memory: Some(MemoryUse {
                program_bytes: 900,
                limit: MemoryLimit::Unlimited,
                source: MemorySource::CgroupStat,
            }),
            cpu: Some(CpuCounter {
                usage: Duration::from_millis(1_000),
            }),
        };
        let (ready, running) = std::sync::mpsc::sync_channel(0);
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            ready.send(()).unwrap();
            let first = fold_sample(&mut rate, None, baseline, Some(1), started);
            done.send((rate, first))
        });
        running.recv().unwrap();
        let (mut rate, first) = result
            .recv_timeout(Duration::from_millis(200))
            .expect("the first reading must not wait for a second sample");
        assert_eq!(first.cpu_tenths, None);
        assert_eq!(first.memory.unwrap().program_bytes, 900);

        let next = CgroupReading {
            memory: baseline.memory,
            cpu: Some(CpuCounter {
                usage: Duration::from_millis(1_250),
            }),
        };
        let second = fold_sample(
            &mut rate,
            first.cpu_tenths,
            next,
            Some(1),
            started + Duration::from_secs(1),
        );
        assert_eq!(second.cpu_tenths, Some(250));

        let reset = CgroupReading {
            memory: None,
            cpu: Some(CpuCounter {
                usage: Duration::from_millis(1),
            }),
        };
        let third = fold_sample(
            &mut rate,
            second.cpu_tenths,
            reset,
            Some(1),
            started + Duration::from_secs(2),
        );
        assert_eq!(third.cpu_tenths, None);
        let moved = fold_sample(
            &mut rate,
            third.cpu_tenths,
            next,
            Some(2),
            started + Duration::from_secs(3),
        );
        assert_eq!(moved.cpu_tenths, None, "a new cgroup needs a new baseline");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn warmed_sampler_reads_live_counters_and_recovers_after_layout_changes() {
        let proc = temp_tree();
        let tree = temp_tree();
        let mount = tree.path.join("mount");
        let remount = tree.path.join("remount");
        let parent = mount.join("parent");
        let worker = parent.join("worker");
        let other = mount.join("other");
        for (dir, cpu) in [
            (&worker, "usage_usec 5000\n"),
            (&other, "usage_usec 5000000\n"),
            (&remount, "usage_usec 8000000\n"),
        ] {
            write_files(
                dir,
                &[
                    ("memory.current", "1000\n"),
                    ("memory.stat", "inactive_file 100\n"),
                    ("memory.max", "max\n"),
                    ("cpu.stat", cpu),
                ],
            );
        }
        write_files(
            &proc.path,
            &[
                ("self/cgroup", "0::/parent/worker\n"),
                ("self/mountinfo", &v2_mount_line("/", &mount)),
                (
                    "sys/kernel/random/boot_id",
                    "aabbccdd-aabb-ccdd-aabb-aabbccddaabb\n",
                ),
            ],
        );

        let mut layout = CgroupLayout::default();
        let mut rate = CpuRate::default();
        let start = tokio::time::Instant::now().into_std();
        let mut observe = |layout: &mut CgroupLayout, seconds| {
            let reading = read_scoped_proc_cgroup(&proc.path, &mount, layout);
            let sample = fold_sample(
                &mut rate,
                None,
                reading.counters,
                reading.scopes.cpu.first().copied(),
                start + Duration::from_secs(seconds),
            );
            (sample, reading.scopes)
        };
        let (initial, initial_scopes) = observe(&mut layout, 0);
        assert_eq!(initial.cpu_tenths, None);
        assert_eq!(initial_scopes.cpu, initial_scopes.memory);
        assert_eq!(initial_scopes.cpu.len(), 3);
        let cached_memory_dirs = layout.memory_dirs.as_ptr();
        let cached_cpu_dirs = layout.cpu_dirs.as_ptr();

        write_files(
            &worker,
            &[
                ("cpu.stat", "usage_usec 1005000\n"),
                ("memory.current", "1200\n"),
            ],
        );
        let (warm, warm_scopes) = observe(&mut layout, 5);
        assert_eq!(warm.cpu_tenths, Some(200));
        assert_eq!(warm.memory.unwrap().program_bytes, 1100);
        assert_eq!(warm_scopes, initial_scopes);
        // Resolving a new layout allocates replacement vectors before dropping these.
        assert_eq!(
            layout.memory_dirs.as_ptr(),
            cached_memory_dirs,
            "warm sample must reuse memory directories"
        );
        assert_eq!(
            layout.cpu_dirs.as_ptr(),
            cached_cpu_dirs,
            "warm sample must reuse CPU directories"
        );

        // The resolved path and leaf identity stay the same but an ancestor
        // was replaced. Lineage must change without losing the CPU baseline.
        let retired = tree.path.join("retired");
        std::fs::rename(&parent, &retired).unwrap();
        std::fs::create_dir(&parent).unwrap();
        std::fs::rename(retired.join("worker"), &worker).unwrap();
        write_files(&worker, &[("cpu.stat", "usage_usec 2005000\n")]);
        let (reparented, updated_scopes) = observe(&mut layout, 10);
        assert_eq!(reparented.cpu_tenths, Some(200));
        assert_eq!(updated_scopes.cpu[0], initial_scopes.cpu[0]);
        assert_ne!(updated_scopes.cpu[1], initial_scopes.cpu[1]);
        assert_eq!(updated_scopes.cpu, updated_scopes.memory);

        write_files(&proc.path, &[("self/cgroup", "0::/other\n")]);
        let (moved, moved_scopes) = observe(&mut layout, 15);
        assert_eq!(moved.cpu_tenths, None);
        assert_eq!(
            moved_scopes.cpu_relation(&updated_scopes),
            CgroupRelation::Disjoint
        );

        write_files(
            &proc.path,
            &[("self/mountinfo", &v2_mount_line("/other", &remount))],
        );
        let (mounted, mounted_scopes) = observe(&mut layout, 20);
        assert_eq!(mounted.cpu_tenths, None);
        assert_eq!(mounted_scopes.cpu.len(), 1);
        assert_ne!(mounted_scopes.cpu[0], moved_scopes.cpu[0]);
        write_files(&remount, &[("cpu.stat", "usage_usec 9000000\n")]);
        assert_eq!(observe(&mut layout, 25).0.cpu_tenths, Some(200));

        std::fs::remove_file(proc.path.join("self/mountinfo")).unwrap();
        let (unavailable, scopes) = observe(&mut layout, 30);
        assert_eq!(unavailable, ContainerSample::unavailable());
        assert!(scopes.is_empty());
        write_files(
            &proc.path,
            &[("self/mountinfo", &v2_mount_line("/other", &remount))],
        );
        assert_eq!(observe(&mut layout, 35), (mounted, mounted_scopes));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scope_comparison_uses_the_counter_directories_and_visible_ancestry() {
        let root = temp_tree();
        let files = [
            ("memory.current", "100\n"),
            ("cpu.stat", "usage_usec 1000\n"),
        ];
        for dir in ["/", "/bot", "/api", "/bot/child"] {
            write_files(&root.path.join(dir.trim_start_matches('/')), &files);
        }
        let boot = Some("aabbccdd-aabb-ccdd-aabb-aabbccddaabb");
        let mount = v2_mount_line("/", &root.path);
        let read = |path| read_scoped_cgroup(path, &mount, None, boot).scopes;
        let bot = read("0::/bot\n");
        let api = read("0::/api\n");
        let child = read("0::/bot/child\n");
        assert_eq!(bot.memory_relation(&api), CgroupRelation::Disjoint);
        assert_eq!(bot.cpu_relation(&api), CgroupRelation::Disjoint);
        assert_eq!(bot.memory_relation(&child), CgroupRelation::Overlapping);

        let bot_mount = v2_mount_line("/bot", &root.path.join("bot"));
        let api_mount = v2_mount_line("/api", &root.path.join("api"));
        let private_bot = read_scoped_cgroup("0::/bot\n", &bot_mount, None, boot).scopes;
        let private_api = read_scoped_cgroup("0::/api\n", &api_mount, None, boot).scopes;
        assert_eq!(bot.cpu_relation(&private_bot), CgroupRelation::Shared);
        assert_eq!(
            private_bot.cpu_relation(&private_api),
            CgroupRelation::Unverified
        );
        assert_eq!(
            private_bot.memory_relation(&private_api),
            CgroupRelation::Unverified
        );
        let no_boot = read_scoped_cgroup("0::/bot\n", &mount, None, None).scopes;
        assert_eq!(bot.memory_relation(&no_boot), CgroupRelation::Unknown);

        let other_boot = read_scoped_cgroup(
            "0::/bot\n",
            &mount,
            None,
            Some("dddddddd-dddd-dddd-dddd-dddddddddddd"),
        )
        .scopes;
        assert_eq!(bot.cpu_relation(&other_boot), CgroupRelation::Unverified);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn v1_scope_comparison_keeps_memory_and_cpu_controllers_separate() {
        let root = temp_tree();
        let memory = root.path.join("memory");
        let cpu = root.path.join("cpu");
        write_files(
            &memory.join("shared"),
            &[("memory.usage_in_bytes", "100\n")],
        );
        for name in ["bot", "api"] {
            write_files(&cpu.join(name), &[("cpuacct.usage", "100\n")]);
        }
        let mount = [
            v1_mount_line("/", &memory, "memory"),
            v1_mount_line("/", &cpu, "cpuacct"),
        ]
        .join("\n");
        let boot = Some("aabbccdd-aabb-ccdd-aabb-aabbccddaabb");
        let bot =
            read_scoped_cgroup("1:memory:/shared\n2:cpuacct:/bot\n", &mount, None, boot).scopes;
        let api =
            read_scoped_cgroup("1:memory:/shared\n2:cpuacct:/api\n", &mount, None, boot).scopes;
        assert_eq!(bot.memory_relation(&api), CgroupRelation::Shared);
        assert_eq!(bot.cpu_relation(&api), CgroupRelation::Disjoint);
    }

    #[test]
    fn latest_sample_does_not_wait_and_starts_unavailable() {
        let (ready, running) = std::sync::mpsc::sync_channel(0);
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            ready.send(()).unwrap();
            done.send(latest_container_sample())
        });
        running.recv().unwrap();
        let sample = result
            .recv_timeout(Duration::from_millis(200))
            .expect("the cached reading must be available before the sampler starts");
        assert_eq!(sample, ContainerSample::unavailable());
    }

    #[test]
    fn host_memory_is_consulted_only_for_numeric_v1_limits_and_host_proc_is_never_reported() {
        // Host /proc/meminfo and /proc/stat must never fabricate container memory or CPU readings.
        let empty_cgroup = temp_tree();
        let proc = temp_tree();
        write_files(
            &proc.path,
            &[
                ("meminfo", "MemTotal:       33554432 kB\nMemFree: 1024 kB\n"),
                ("stat", "cpu  100 200 300 400\n"),
                ("self/cgroup", "0::/\n"),
                (
                    "self/mountinfo",
                    &format!("{}\n", v2_mount_line("/", &empty_cgroup.path)),
                ),
            ],
        );
        assert_eq!(
            read_proc_cgroup(&proc.path, &empty_cgroup.path),
            CgroupReading::default(),
            "host /proc/meminfo and /proc/stat must not synthesize cgroup counters"
        );
        assert_eq!(
            read_proc_cpu_limit(&proc.path, &empty_cgroup.path),
            None,
            "host /proc/stat must not synthesize a cgroup CPU quota"
        );

        // cgroup v2 never consults host_total, even when memory.max exceeds host memory.
        for (max, expected) in [
            ("max\n", MemoryLimit::Unlimited),
            ("536870912\n", MemoryLimit::Bytes(512 << 20)),
            ("68719476736\n", MemoryLimit::Bytes(64 * GIB)),
        ] {
            let v2 = temp_tree();
            write_files(
                &v2.path,
                &[
                    ("memory.current", "1000\n"),
                    ("memory.stat", "inactive_file 100\n"),
                    ("memory.max", max),
                ],
            );
            let calls = AtomicU64::new(0);
            let dirs = [CgroupDir {
                path: v2.path.clone(),
                mount: v2.path.clone(),
            }];
            let reading = read_resolved_cgroup(
                &dirs,
                &[],
                || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Some(32 * GIB)
                },
                None,
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "v2 limit {max:?} must not consult host memory"
            );
            let memory = reading.counters.memory.unwrap();
            assert_eq!(memory.program_bytes, 900);
            assert_eq!(memory.limit, expected);
        }

        // cgroup v1 sentinel / max / absent limits do not consult host_total.
        for limit in [None, Some("max\n"), Some(V1_SENTINEL)] {
            let v1 = temp_tree();
            let mut files = vec![
                ("memory.usage_in_bytes", "1000\n"),
                ("memory.stat", "inactive_file 100\n"),
            ];
            if let Some(limit) = limit {
                files.push(("memory.limit_in_bytes", limit));
            }
            write_files(&v1.path, &files);
            let calls = AtomicU64::new(0);
            let dirs = [CgroupDir {
                path: v1.path.clone(),
                mount: v1.path.clone(),
            }];
            let reading = read_resolved_cgroup(
                &dirs,
                &[],
                || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Some(32 * GIB)
                },
                None,
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "v1 non-numeric/sentinel limit {limit:?} must not consult host memory"
            );
            assert_eq!(
                reading.counters.memory.unwrap().limit,
                MemoryLimit::Unlimited
            );
        }

        // A numeric v1 limit below the sentinel consults host_total once only to classify Unlimited vs Bytes.
        for (limit, expected) in [
            ("536870912\n", MemoryLimit::Bytes(512 << 20)),
            ("34359738368\n", MemoryLimit::Unlimited),
        ] {
            let v1 = temp_tree();
            write_files(
                &v1.path,
                &[
                    ("memory.usage_in_bytes", "1000\n"),
                    ("memory.stat", "inactive_file 100\n"),
                    ("memory.limit_in_bytes", limit),
                ],
            );
            let calls = AtomicU64::new(0);
            let dirs = [CgroupDir {
                path: v1.path.clone(),
                mount: v1.path.clone(),
            }];
            let reading = read_resolved_cgroup(
                &dirs,
                &[],
                || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Some(32 * GIB)
                },
                None,
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "v1 numeric limit {limit:?} consults host memory once"
            );
            let memory = reading.counters.memory.unwrap();
            assert_eq!(memory.program_bytes, 900);
            assert_eq!(memory.limit, expected);
        }
    }

    #[test]
    fn process_cgroup_read_does_not_panic() {
        let _ = read_process_cgroup();
        let _ = read_process_cpu_limit();
    }

    #[test]
    fn cpu_limit_reads_v2_cpu_max_and_v1_cfs_quota() {
        let v2 = temp_tree();
        write_files(&v2.path, &[("cpu.max", "150000 100000\n")]);
        assert_eq!(read_cpu_limit(&v2.path), Some(CpuLimit::Millicores(1500)));
        write_files(&v2.path, &[("cpu.max", "max 100000\n")]);
        assert_eq!(read_cpu_limit(&v2.path), Some(CpuLimit::Unlimited));

        let v1 = temp_tree();
        write_files(
            &v1.path,
            &[
                ("cpu.cfs_quota_us", "50000\n"),
                ("cpu.cfs_period_us", "100000\n"),
            ],
        );
        assert_eq!(read_cpu_limit(&v1.path), Some(CpuLimit::Millicores(500)));
        write_files(&v1.path, &[("cpu.cfs_quota_us", "-1\n")]);
        assert_eq!(read_cpu_limit(&v1.path), Some(CpuLimit::Unlimited));

        let missing = temp_tree();
        assert_eq!(
            read_cpu_limit(&missing.path),
            None,
            "no quota file is unknown, not unlimited"
        );
        assert_eq!(parse_cpu_max("0 100000"), None);
    }

    #[test]
    fn cpu_limit_follows_the_process_cgroup_directory() {
        let tree = temp_tree();
        let proc = tree.path.join("proc");
        let mount = tree.path.join("cgroup");
        write_files(
            &mount,
            &[
                ("cpu.max", "max 100000\n"),
                ("app/cpu.max", "200000 100000\n"),
            ],
        );
        write_files(
            &proc,
            &[
                ("self/cgroup", "0::/app\n"),
                (
                    "self/mountinfo",
                    &format!("{}\n", v2_mount_line("/", &mount)),
                ),
            ],
        );
        assert_eq!(
            read_proc_cpu_limit(&proc, &mount),
            Some(CpuLimit::Millicores(2000))
        );
    }

    #[test]
    fn v2_private_namespace_reads_the_mount_point() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.current", "1000\n"),
                ("memory.stat", "inactive_file 100\n"),
                ("memory.max", "max\n"),
                ("cpu.stat", "usage_usec 9\n"),
            ],
        );
        write_files(
            &tree.path.join("self"),
            &[
                ("memory.current", "4000\n"),
                ("memory.stat", "inactive_file 0\n"),
                ("memory.max", "10\n"),
                ("cpu.stat", "usage_usec 3\n"),
            ],
        );
        let info = format!("{}\n", v2_mount_line("/", &tree.path));
        let reading = read_mounted_cgroup("0::/\n", &info, None);
        assert_eq!(reading.memory.unwrap().program_bytes, 900);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_micros(9));
    }

    #[test]
    fn v1_docker_bind_resolves_to_the_mount_point() {
        let tree = temp_tree();
        let memory = tree.path.join("memory");
        let cpuacct = tree.path.join("cpuacct");
        write_files(
            &memory,
            &[
                ("memory.usage_in_bytes", "3000\n"),
                ("memory.stat", "inactive_file 250\n"),
                ("memory.limit_in_bytes", "max\n"),
            ],
        );
        write_files(&cpuacct, &[("cpuacct.usage", "1500000\n")]);
        write_files(
            &memory.join("docker/0123456789abcdef"),
            &[
                ("memory.usage_in_bytes", "9000\n"),
                ("memory.stat", "inactive_file 100\n"),
                ("memory.limit_in_bytes", "4096\n"),
            ],
        );
        write_files(
            &cpuacct.join("docker/0123456789abcdef"),
            &[("cpuacct.usage", "42\n")],
        );
        let info = format!(
            "{}\n{}\n",
            v1_mount_line("/docker/0123456789abcdef", &memory, "memory"),
            v1_mount_line("/docker/0123456789abcdef", &cpuacct, "cpuacct"),
        );
        let reading = read_mounted_cgroup(
            "1:memory:/docker/0123456789abcdef\n2:cpuacct:/docker/0123456789abcdef\n",
            &info,
            None,
        );
        let got = reading.memory.unwrap();
        assert_eq!(got.program_bytes, 2_750);
        assert_eq!(got.limit, MemoryLimit::Unlimited);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_nanos(1_500_000));
    }

    #[test]
    fn v2_subtree_strips_the_mount_root() {
        let tree = temp_tree();
        write_files(
            &tree.path.join("bot"),
            &[
                ("memory.current", "1000\n"),
                ("memory.stat", "inactive_file 100\n"),
                ("memory.max", "max\n"),
                ("cpu.stat", "usage_usec 9\n"),
            ],
        );
        write_files(
            &tree.path,
            &[
                ("memory.current", "5\n"),
                ("memory.stat", "inactive_file 0\n"),
                ("memory.max", "9\n"),
                ("cpu.stat", "usage_usec 1\n"),
            ],
        );
        write_files(
            &tree.path.join("workload/bot"),
            &[
                ("memory.current", "50\n"),
                ("memory.stat", "inactive_file 5\n"),
                ("memory.max", "99\n"),
                ("cpu.stat", "usage_usec 7\n"),
            ],
        );
        let info = format!("{}\n", v2_mount_line("/workload", &tree.path));
        let reading = read_mounted_cgroup("0::/workload/bot\n", &info, None);
        assert_eq!(reading.memory.unwrap().program_bytes, 900);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_micros(9));
    }

    #[test]
    fn v2_path_outside_mount_root_is_unavailable() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.current", "1000\n"),
                ("memory.stat", "inactive_file 100\n"),
                ("memory.max", "max\n"),
                ("cpu.stat", "usage_usec 9\n"),
            ],
        );
        write_files(
            &tree.path.join("other"),
            &[
                ("memory.current", "50\n"),
                ("memory.stat", "inactive_file 5\n"),
                ("memory.max", "99\n"),
                ("cpu.stat", "usage_usec 7\n"),
            ],
        );
        let info = format!("{}\n", v2_mount_line("/workload", &tree.path));
        let reading = read_mounted_cgroup("0::/other\n", &info, None);
        assert_eq!(reading, CgroupReading::default());
    }

    #[test]
    fn mountinfo_without_cgroup_mount_is_unavailable() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.current", "1000\n"),
                ("memory.stat", "inactive_file 100\n"),
                ("memory.max", "max\n"),
                ("cpu.stat", "usage_usec 9\n"),
            ],
        );
        write_files(
            &tree.path.join("workload/bot"),
            &[
                ("memory.current", "50\n"),
                ("memory.stat", "inactive_file 5\n"),
                ("memory.max", "99\n"),
                ("cpu.stat", "usage_usec 7\n"),
            ],
        );
        let point = tree.path.to_str().unwrap();
        let info =
            format!("21 1 8:1 / {point} rw,relatime shared:1 master:2 - ext4 /dev/sda1 rw\n");
        let reading = read_mounted_cgroup("0::/workload/bot\n", &info, None);
        assert_eq!(reading, CgroupReading::default());
        assert_eq!(
            read_mounted_cgroup("0::/workload/bot\n", "", None),
            CgroupReading::default()
        );
    }

    #[test]
    fn v1_memory_path_outside_mount_root_is_unavailable() {
        let tree = temp_tree();
        let memory = tree.path.join("memory");
        write_files(
            &memory,
            &[
                ("memory.usage_in_bytes", "3000\n"),
                ("memory.stat", "inactive_file 250\n"),
                ("memory.limit_in_bytes", "max\n"),
            ],
        );
        write_files(
            &memory.join("other"),
            &[
                ("memory.usage_in_bytes", "9000\n"),
                ("memory.stat", "inactive_file 100\n"),
                ("memory.limit_in_bytes", "4096\n"),
            ],
        );
        let info = format!(
            "{}\n",
            v1_mount_line("/docker/0123456789abcdef", &memory, "memory")
        );
        let reading = read_mounted_cgroup("1:memory:/other\n", &info, None);
        assert!(reading.memory.is_none());
        assert_eq!(reading, CgroupReading::default());
    }

    #[test]
    fn unreadable_longest_mount_root_does_not_fall_back() {
        let tree = temp_tree();
        let parent = tree.path.join("parent");
        let specific = tree.path.join("specific");
        write_files(
            &parent.join("workload/bot"),
            &[
                ("memory.current", "5000\n"),
                ("memory.stat", "inactive_file 0\n"),
                ("memory.max", "max\n"),
                ("cpu.stat", "usage_usec 4\n"),
            ],
        );
        std::fs::create_dir_all(&specific).unwrap();
        let longest_first = format!(
            "{}\n{}\n",
            v2_mount_line("/workload", &specific),
            v2_mount_line("/", &parent),
        );
        let missing = read_mounted_cgroup("0::/workload/bot\n", &longest_first, None);
        assert_eq!(missing, CgroupReading::default());

        write_files(
            &specific.join("bot"),
            &[
                ("memory.current", "1000\n"),
                ("memory.stat", "inactive_file 100\n"),
                ("memory.max", "max\n"),
                ("cpu.stat", "usage_usec 9\n"),
            ],
        );
        let longest_second = format!(
            "{}\n{}\n",
            v2_mount_line("/", &parent),
            v2_mount_line("/workload", &specific),
        );
        let reading = read_mounted_cgroup("0::/workload/bot\n", &longest_second, None);
        assert_eq!(reading.memory.unwrap().program_bytes, 900);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_micros(9));
    }

    #[test]
    fn cpuacct_mount_is_preferred_over_an_earlier_cpu_mount() {
        let tree = temp_tree();
        write_files(
            &tree.path.join("cpu/app"),
            &[("cpu.stat", "usage_usec 111\n")],
        );
        write_files(
            &tree.path.join("cpuacct/app"),
            &[("cpuacct.usage", "1500000\n")],
        );
        let preferred = format!(
            "{}\n{}\n",
            v1_mount_line("/", &tree.path.join("cpu"), "cpu"),
            v1_mount_line("/", &tree.path.join("cpuacct"), "cpuacct"),
        );
        let reading = read_mounted_cgroup("2:cpu:/app\n", &preferred, None);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_nanos(1_500_000));

        std::fs::create_dir_all(tree.path.join("empty-acct")).unwrap();
        let fallback = format!(
            "{}\n{}\n",
            v1_mount_line("/", &tree.path.join("empty-acct"), "cpuacct"),
            v1_mount_line("/", &tree.path.join("cpu"), "cpu"),
        );
        let reading = read_mounted_cgroup("2:cpu:/app\n", &fallback, None);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_micros(111));
    }

    #[test]
    fn mountinfo_octal_escapes_are_decoded() {
        let tree = temp_tree();
        let spaced = tree.path.join("a b");
        write_files(
            &spaced,
            &[
                ("memory.current", "1000\n"),
                ("memory.stat", "inactive_file 100\n"),
                ("memory.max", "max\n"),
                ("cpu.stat", "usage_usec 9\n"),
            ],
        );
        write_files(
            &tree.path,
            &[
                ("memory.current", "5\n"),
                ("memory.stat", "inactive_file 0\n"),
                ("memory.max", "9\n"),
                ("cpu.stat", "usage_usec 1\n"),
            ],
        );
        let point = tree.path.to_str().unwrap();
        let info = format!(
            "21 1 0:21 /work\\040load/ {point}/a\\040b rw,relatime shared:1 master:2 - cgroup2 cgroup rw\n"
        );
        let reading = read_mounted_cgroup("0::/work load\n", &info, None);
        assert_eq!(reading.memory.unwrap().program_bytes, 900);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_micros(9));
    }

    #[test]
    fn truncated_or_non_octal_mountinfo_escape_skips_the_line() {
        let tree = temp_tree();
        write_files(
            &tree.path,
            &[
                ("memory.current", "1000\n"),
                ("memory.stat", "inactive_file 100\n"),
                ("memory.max", "max\n"),
                ("cpu.stat", "usage_usec 9\n"),
            ],
        );
        write_files(
            &tree.path.join("decoy"),
            &[
                ("memory.current", "5\n"),
                ("memory.stat", "inactive_file 0\n"),
                ("memory.max", "9\n"),
                ("cpu.stat", "usage_usec 1\n"),
            ],
        );
        let point = tree.path.to_str().unwrap();
        let decoy_path = tree.path.join("decoy");
        let decoy = decoy_path.to_str().unwrap();
        let only_truncated =
            format!("21 1 0:21 /\\04 {point} rw,relatime shared:1 master:2 - cgroup2 cgroup rw\n");
        assert_eq!(
            read_mounted_cgroup("0::/\n", &only_truncated, None),
            CgroupReading::default()
        );
        let only_non_octal =
            format!("21 1 0:21 /\\018 {point} rw,relatime shared:1 master:2 - cgroup2 cgroup rw\n");
        assert_eq!(
            read_mounted_cgroup("0::/\n", &only_non_octal, None),
            CgroupReading::default()
        );
        let mixed = format!(
            "20 1 0:20 /\\04 {decoy} rw,relatime shared:1 master:2 - cgroup2 cgroup rw\n\
             21 1 0:21 /\\018 {decoy} rw,relatime shared:1 master:2 - cgroup2 cgroup rw\n\
             22 1 0:22 / {point} rw,relatime shared:1 master:2 - cgroup2 cgroup rw\n"
        );
        let reading = read_mounted_cgroup("0::/\n", &mixed, None);
        assert_eq!(reading.memory.unwrap().program_bytes, 900);
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_micros(9));
    }

    #[test]
    fn controller_is_super_option_not_mount_point_name() {
        let tree = temp_tree();
        write_files(
            &tree.path.join("memory/app"),
            &[
                ("memory.usage_in_bytes", "9000\n"),
                ("memory.stat", "inactive_file 100\n"),
                ("memory.limit_in_bytes", "4096\n"),
                ("cpuacct.usage", "2000\n"),
            ],
        );
        let info = format!(
            "{}\n",
            v1_mount_line("/", &tree.path.join("memory"), "cpuacct")
        );
        let reading = read_mounted_cgroup("1:memory:/app\n2:cpuacct:/app\n", &info, None);
        assert!(reading.memory.is_none());
        assert_eq!(reading.cpu.unwrap().usage, Duration::from_nanos(2_000));
    }

    // A fresh process isolates production's once-per-process diagnostics from
    // other filesystem cases, even when run by the ordinary Cargo harness.
    #[test]
    fn memory_source_log_levels() {
        let Ok(case) = std::env::var("JMODGUARD_MEMORY_LOG_CASE") else {
            for case in [
                "absent-v1",
                "absent-v2",
                "unreadable",
                "invalid",
                "unavailable",
            ] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "cgroup::tests::memory_source_log_levels",
                        "--nocapture",
                    ])
                    .env("JMODGUARD_MEMORY_LOG_CASE", case)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{case}: {} {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };
        let tree = temp_tree();
        let usage = if case == "absent-v1" {
            "memory.usage_in_bytes"
        } else {
            "memory.current"
        };
        write_files(&tree.path, &[(usage, "1000\n")]);
        match case.as_str() {
            "unreadable" => std::fs::create_dir(tree.path.join("memory.stat")).unwrap(),
            "invalid" => write_files(&tree.path, &[("memory.stat", "inactive_file invalid\n")]),
            "unavailable" => write_files(&tree.path, &[(usage, "invalid\n")]),
            _ => {}
        }
        let capture = LogLevels::default();
        let _guard = tracing::subscriber::set_default(capture.clone());
        for _ in 0..2 {
            let memory = read_cgroup(Some(&tree.path), None).memory;
            if case.starts_with("absent") || case == "unreadable" {
                assert_eq!(memory.unwrap().source, MemorySource::CgroupUsage);
                assert_eq!(memory.unwrap().program_bytes, 1000);
            } else {
                assert!(memory.is_none());
            }
            report_memory_source(memory);
        }
        let expected = if case.starts_with("absent") {
            tracing::Level::INFO
        } else {
            tracing::Level::WARN
        };
        assert_eq!(
            *capture.0.lock().unwrap(),
            vec![expected],
            "log once per process"
        );
    }

    #[derive(Clone, Default)]
    struct LogLevels(std::sync::Arc<std::sync::Mutex<Vec<tracing::Level>>>);

    impl tracing::Subscriber for LogLevels {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if event.metadata().target() == "jmodguard_runtime::cgroup" {
                self.0.lock().unwrap().push(*event.metadata().level());
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    #[test]
    fn missing_memory_stat_uses_usage_and_limit_files() {
        let (v1_usage, v1_limit) = ("memory.usage_in_bytes", "memory.limit_in_bytes");
        for (usage, limit, text, bytes) in [
            ("memory.current", "memory.max", "4096", Some(4096)),
            ("memory.current", "memory.max", "max", None),
            (v1_usage, v1_limit, "4096", Some(4096)),
            (v1_usage, v1_limit, "9223372036854771712", None),
        ] {
            let tree = temp_tree();
            write_files(&tree.path, &[(usage, "1000\n"), (limit, text)]);
            let memory = read_cgroup(Some(&tree.path), None).memory.unwrap();
            let want = bytes.map_or(MemoryLimit::Unlimited, MemoryLimit::Bytes);
            assert_eq!((memory.program_bytes, memory.limit), (1000, want));
            assert_eq!(memory.source, MemorySource::CgroupUsage);
            write_files(&tree.path, &[(limit, "invalid\n")]);
            assert_eq!(read_cgroup(Some(&tree.path), None).memory, None);
        }
    }

    #[test]
    fn memory_reading_agrees_across_limit_and_stat_boundaries() {
        for (v1, usage, limit_file) in [
            (true, "memory.usage_in_bytes", "memory.limit_in_bytes"),
            (false, "memory.current", "memory.max"),
        ] {
            for (stat, expected_usage) in [
                (None, Some((10, MemorySource::CgroupUsage))),
                (Some("inactive_file 4"), Some((6, MemorySource::CgroupStat))),
                (
                    Some("inactive_file 11"),
                    Some((0, MemorySource::CgroupStat)),
                ),
                (Some("file 100"), None),
            ] {
                let tree = temp_tree();
                write_files(&tree.path, &[(usage, "10")]);
                if let Some(stat) = stat {
                    write_files(&tree.path, &[("memory.stat", stat)]);
                }
                for limit in [
                    None,
                    Some(0),
                    Some(63),
                    Some(64),
                    Some(65),
                    Some((1u64 << 62) - 1),
                    Some(1 << 62),
                    Some(u64::MAX),
                ] {
                    if let Some(limit) = limit {
                        write_files(&tree.path, &[(limit_file, &limit.to_string())]);
                    }
                    for host in [None, Some(64)] {
                        let cap =
                            limit.filter(|&n| !v1 || (n < 1 << 62 && host.is_none_or(|h| n < h)));
                        let expected = expected_usage.map(|(program_bytes, source)| MemoryUse {
                            program_bytes,
                            source,
                            limit: cap.map_or(MemoryLimit::Unlimited, MemoryLimit::Bytes),
                        });
                        assert_eq!(
                            read_memory(&tree.path, || host),
                            expected,
                            "v1 {v1}, limit {limit:?}, host {host:?}, stat {stat:?}"
                        );
                    }
                }
            }
        }
    }

    // A v1 memory controller mounted at `cgroup_dir`, with an optional
    // host `MemTotal` line, as read through the production /proc layout.
    fn v1_proc_fixture(cgroup_dir: &Path, meminfo: Option<&str>) -> TempTree {
        let proc = temp_tree();
        let info = format!("{}\n", v1_mount_line("/", cgroup_dir, "memory"));
        write_files(
            &proc.path,
            &[("self/cgroup", "1:memory:/\n"), ("self/mountinfo", &info)],
        );
        if let Some(meminfo) = meminfo {
            write_files(&proc.path, &[("meminfo", meminfo)]);
        }
        proc
    }

    const GIB: u64 = 1 << 30;
    const V1_SENTINEL: &str = "9223372036854771712";

    fn v1_limit_on_host(limit: &str, meminfo: Option<&str>, with_stat: bool) -> MemoryLimit {
        let cgroup = temp_tree();
        let mut files = vec![
            ("memory.usage_in_bytes", "90000000\n"),
            ("memory.limit_in_bytes", limit),
        ];
        if with_stat {
            files.push(("memory.stat", "total_inactive_file 1000\n"));
        }
        write_files(&cgroup.path, &files);
        let proc = v1_proc_fixture(&cgroup.path, meminfo);
        let memory = read_proc_cgroup(&proc.path, &cgroup.path).memory.unwrap();
        let used = if with_stat { 89_999_000 } else { 90_000_000 };
        assert_eq!(memory.program_bytes, used);
        memory.limit
    }

    #[test]
    fn v1_limit_at_or_above_host_memory_is_no_limit() {
        // Bunny reports a 32 GiB v1 limit on a host with 32 GiB of memory.
        let host_32_gib = "MemTotal:       33554432 kB\nMemFree: 1 kB\n";
        // A real 32 GiB host reports slightly less than 32 GiB as MemTotal.
        let host_just_under = "MemFree: 1 kB\nMemTotal: 32803456 kB\n";
        for with_stat in [true, false] {
            for (limit, meminfo) in [
                ("34359738368\n", host_32_gib),
                ("34359738368\n", host_just_under),
                ("68719476736\n", host_32_gib),
                (V1_SENTINEL, host_32_gib),
            ] {
                assert_eq!(
                    v1_limit_on_host(limit, Some(meminfo), with_stat),
                    MemoryLimit::Unlimited,
                    "limit {limit:?} on {meminfo:?}, memory.stat present: {with_stat}"
                );
            }
            // A cap below the host's memory is still a real limit.
            for (limit, bytes) in [
                ("536870912\n", 512 << 20),
                ("34359734272\n", 32 * GIB - 4096),
            ] {
                assert_eq!(
                    v1_limit_on_host(limit, Some(host_32_gib), with_stat),
                    MemoryLimit::Bytes(bytes),
                    "limit {limit:?}, memory.stat present: {with_stat}"
                );
            }
        }
    }

    #[test]
    fn mount_root_fallback_applies_the_host_memory() {
        // Without /proc/self/cgroup the reader uses the mount root directly.
        let cgroup = temp_tree();
        write_files(
            &cgroup.path,
            &[
                ("memory.usage_in_bytes", "10\n"),
                ("memory.limit_in_bytes", "34359738368\n"),
            ],
        );
        let proc = temp_tree();
        write_files(&proc.path, &[("meminfo", "MemTotal: 33554432 kB\n")]);
        let memory = read_proc_cgroup(&proc.path, &cgroup.path).memory.unwrap();
        assert_eq!(memory.limit, MemoryLimit::Unlimited);
    }

    #[test]
    fn unknown_host_memory_keeps_v1_limits_and_the_sentinel() {
        for meminfo in [
            None,
            Some("MemFree: 1 kB\n"),
            Some("MemTotal: 1\n"),
            Some("MemTotal: 33554432 MB\n"),
            Some("MemTotal: 18446744073709551615 kB\n"),
        ] {
            assert_eq!(
                v1_limit_on_host("34359738368\n", meminfo, true),
                MemoryLimit::Bytes(32 * GIB),
                "{meminfo:?}"
            );
            assert_eq!(
                v1_limit_on_host("536870912\n", meminfo, false),
                MemoryLimit::Bytes(512 << 20),
                "{meminfo:?}"
            );
            assert_eq!(
                v1_limit_on_host(V1_SENTINEL, meminfo, true),
                MemoryLimit::Unlimited,
                "{meminfo:?}"
            );
        }
    }

    #[test]
    fn v2_limits_ignore_host_memory() {
        let host = "MemTotal: 33554432 kB\n";
        for (max, want) in [
            ("max\n", MemoryLimit::Unlimited),
            ("536870912\n", MemoryLimit::Bytes(512 << 20)),
        ] {
            let cgroup = temp_tree();
            write_files(
                &cgroup.path,
                &[
                    ("memory.current", "10\n"),
                    ("memory.stat", "inactive_file 1\n"),
                    ("memory.max", max),
                ],
            );
            let proc = proc_fixture(&cgroup.path);
            write_files(&proc.path, &[("meminfo", host)]);
            let memory = read_proc_cgroup(&proc.path, &cgroup.path).memory.unwrap();
            assert_eq!((memory.program_bytes, memory.limit), (9, want), "{max:?}");
        }
    }

    fn proc_fixture(cgroup_dir: &Path) -> TempTree {
        let proc = temp_tree();
        let info = format!("{}\n", v2_mount_line("/", cgroup_dir));
        write_files(
            &proc.path,
            &[("self/cgroup", "0::/\n"), ("self/mountinfo", &info)],
        );
        proc
    }

    #[test]
    fn memory_layout_is_one_capped_line_naming_the_dir_and_files() {
        let cgroup = temp_tree();
        write_files(
            &cgroup.path,
            &[("memory.current", "1\n"), ("memory.max", "max\n")],
        );
        std::fs::create_dir(cgroup.path.join("memory.stat")).unwrap();
        let proc = proc_fixture(&cgroup.path);
        let layout = memory_layout(&proc.path, &cgroup.path);
        assert_eq!(layout.dir, cgroup.path.display().to_string());
        assert_eq!(layout.files, "memory.current,memory.max,memory.stat");
        let states = "memory.stat=unreadable memory.current=readable:1 memory.max=readable:max";
        assert!(layout.key_files.starts_with(states), "{}", layout.key_files);
        assert!(layout.key_files.ends_with("memory.limit_in_bytes=missing"));
        assert_eq!(layout.proc_cgroup, "0::/");
        assert!(layout.mounts.contains(" - cgroup2 "), "{}", layout.mounts);

        write_files(
            &proc.path,
            &[("self/cgroup", "0::/x\n".repeat(500).as_str())],
        );
        std::fs::remove_file(proc.path.join("self/mountinfo")).unwrap();
        let layout = memory_layout(&proc.path, &cgroup.path);
        assert!(layout.proc_cgroup.ends_with(TRUNCATED) && layout.proc_cgroup.len() == 512);
        assert!(!layout.proc_cgroup.contains('\n'));
        assert_eq!(
            [layout.mounts, layout.dir, layout.cpu_dir],
            ["unreadable", "none", "none"]
        );
        assert!(one_line(&"é\n".repeat(2000), 2048).len() <= 2048);
    }

    #[test]
    fn memory_layout_names_the_candidate_that_supplies_memory() {
        let (unreadable, used, proc) = (temp_tree(), temp_tree(), temp_tree());
        write_files(
            &used.path,
            &[
                ("memory.current", "7\n"),
                ("memory.stat", "inactive_file 2\n"),
                ("memory.max", "max\n"),
            ],
        );
        let info = format!(
            "{}\n{}\n",
            v2_mount_line("/", &unreadable.path),
            v2_mount_line("/", &used.path)
        );
        write_files(
            &proc.path,
            &[("self/cgroup", "0::/\n"), ("self/mountinfo", &info)],
        );
        let memory = read_mounted_cgroup("0::/\n", &info, None).memory;
        assert!(memory.is_some());
        assert_eq!(memory, read_cgroup(Some(&used.path), None).memory);
        let layout = memory_layout(&proc.path, &unreadable.path);
        assert_eq!(layout.dir, used.path.display().to_string());
        assert_eq!(layout.files, "memory.current,memory.max,memory.stat");

        // When no candidate yields memory, the first candidate is reported.
        std::fs::remove_file(used.path.join("memory.current")).unwrap();
        assert_eq!(read_mounted_cgroup("0::/\n", &info, None).memory, None);
        let layout = memory_layout(&proc.path, &unreadable.path);
        assert_eq!(layout.dir, unreadable.path.display().to_string());
    }

    #[test]
    fn memory_layout_line_reports_cpu_files_and_counters() {
        let cgroup = temp_tree();
        write_files(
            &cgroup.path,
            &[
                ("memory.current", "4096\n"),
                ("memory.max", "8192\n"),
                ("memory.stat", "inactive_file 1\n"),
                ("cpu.stat", "usage_usec 5000\nuser_usec 4000\n"),
                ("cpu.max", "max 100000\n"),
                ("cpu.weight", "100\n"),
            ],
        );
        let proc = proc_fixture(&cgroup.path);
        let line = memory_layout(&proc.path, &cgroup.path).line();
        let dir = format!("cpu_dir={:?}", cgroup.path.display().to_string());
        for want in [
            dir.as_str(),
            "cpu_files=\"cpu.max,cpu.stat,cpu.weight\"",
            "cpu.stat=readable:usage_usec=5000",
            "cpu.max=readable:max,100000",
            "cpuacct.usage=missing",
            "memory.current=readable:4096",
            "memory.max=readable:8192",
        ] {
            assert!(line.contains(want), "{want}: {line}");
        }

        let (memory, cpu) = (temp_tree(), temp_tree());
        write_files(
            &memory.path,
            &[
                ("app/memory.usage_in_bytes", "3000\n"),
                ("app/memory.limit_in_bytes", "9223372036854771712\n"),
                ("app/memory.stat", "total_inactive_file 5\n"),
            ],
        );
        write_files(
            &cpu.path,
            &[
                ("app/cpuacct.usage", "1500000\n"),
                ("app/cpu.cfs_quota_us", "-1\n"),
                ("app/cpu.cfs_period_us", "100000\n"),
            ],
        );
        let info = format!(
            "{}\n{}\n",
            v1_mount_line("/", &memory.path, "memory"),
            v1_mount_line("/", &cpu.path, "cpu,cpuacct")
        );
        write_files(
            &proc.path,
            &[
                ("self/cgroup", "2:cpu,cpuacct:/app\n1:memory:/app\n"),
                ("self/mountinfo", &info),
            ],
        );
        let line = memory_layout(&proc.path, &cgroup.path).line();
        let memory_dir = format!(
            "cgroup_dir={:?}",
            memory.path.join("app").display().to_string()
        );
        let cpu_dir = format!("cpu_dir={:?}", cpu.path.join("app").display().to_string());
        for want in [
            memory_dir.as_str(),
            cpu_dir.as_str(),
            "cpu_files=\"cpu.cfs_period_us,cpu.cfs_quota_us,cpuacct.usage\"",
            "cpuacct.usage=readable:1500000",
            "cpu.cfs_quota_us=readable:-1",
            "cpu.cfs_period_us=readable:100000",
            "cpu.stat=missing",
            "memory.usage_in_bytes=readable:3000",
            "memory.limit_in_bytes=readable:9223372036854771712",
        ] {
            assert!(line.contains(want), "{want}: {line}");
        }
    }

    #[test]
    fn memory_layout_line_caps_the_whole_line_on_a_char_boundary() {
        let deep = format!("{}/{}", "é".repeat(100), "ü".repeat(100));
        for pad in 0..4 {
            let cgroup = temp_tree();
            let mut files = vec![(format!("{deep}/memory.current"), "1\n".to_string())];
            for index in 0..20 {
                let name = format!("{deep}/memory.{}{index}", "ß".repeat(100));
                files.push((name, "1\n".to_string()));
            }
            let files: Vec<(&str, &str)> = files
                .iter()
                .map(|(n, b)| (n.as_str(), b.as_str()))
                .collect();
            write_files(&cgroup.path, &files);
            let mut proc_cgroup = format!("0::/{deep}\n{}", "x".repeat(pad));
            proc_cgroup.push_str(&format!("1:name=systemd:/{}\n", "é".repeat(50)).repeat(20));
            let mut info = format!("{}\n", v2_mount_line("/", &cgroup.path));
            for index in 0..30 {
                let point = format!("/{}/{index}", "ü".repeat(40));
                info.push_str(&format!("30 1 0:30 /zz {point} rw - cgroup2 cgroup rw\n"));
            }
            let proc = temp_tree();
            write_files(
                &proc.path,
                &[("self/cgroup", &proc_cgroup), ("self/mountinfo", &info)],
            );
            let line = memory_layout(&proc.path, &cgroup.path).line();
            assert!(line.len() <= 2048, "{} bytes: {line}", line.len());
            assert!(std::str::from_utf8(line.as_bytes()).is_ok());
            assert!(!line.contains(['\n', '\r']), "{line}");
            assert!(line.starts_with("cgroup memory layout "), "{line}");
            assert!(line.ends_with(TRUNCATED), "{line}");
            assert!(
                line.contains(" cgroup_dir=\"") && line.contains(" cpu_dir=\""),
                "{line}"
            );
        }
    }
}
