//! Load that is disk, not CPU, and the Spotlight indexer behind much of it.
//!
//! On macOS (and Linux) the load average counts tasks waiting on disk I/O as
//! well as runnable ones. A load far above the core count while the CPU still
//! has room is a disk queue: indexers, file watchers and many processes
//! reading files at once. `diagnose` used to say only "overloaded"; these
//! findings say why and name the processes.
//!
//! The system's indexers run as other users (`mds_stores` as `_mds_stores`,
//! `mds` as root), so the sample loop cannot read their CPU; one `ps` run
//! (set-uid on macOS) can. It runs from the watch loop, and only while the
//! load is above the core count. Whether Spotlight indexes a folder is read
//! with `mdfind -onlyin <dir>`, stopped at its first result, and only while
//! the indexer is busy.
//!
//! Everything here is pure: the engine hands in what it read and gets
//! findings back. Nothing is changed: Spotlight's Search Privacy list is a
//! system setting, so the finding gives the steps and the user adds the
//! folders.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::consumers::Severity;
use crate::watch::{ApiRequest, Culprit, Evidence, Finding, FindingKind, Suggestion};

/// The load is "well above" the cores past this many tasks per core.
pub const DISK_BOUND_LOAD_PER_CORE: f64 = 1.5;
/// ... while the CPU is below this percent busy.
pub const DISK_BOUND_MAX_CPU_PCT: f32 = 80.0;
/// Past this many tasks per core the finding is high.
pub const DISK_BOUND_HIGH_PER_CORE: f64 = 3.0;
/// The Spotlight processes together use at least this much of one core.
pub const SPOTLIGHT_BUSY_PCT: f32 = 50.0;
/// ... and past this the finding is high.
pub const SPOTLIGHT_HIGH_PCT: f32 = 200.0;
/// How long a folder's indexed state is kept before it is read again.
pub const SPOTLIGHT_RECHECK_SECS: u64 = 6 * 3600;

/// Processes that mostly wait on the disk when they are busy: Spotlight's
/// indexer and importers, the file-system event daemon and git's file
/// watcher. Matched on the executable's base name.
pub const IO_HEAVY: &[&str] = &[
    "mds",
    "mds_stores",
    "mdworker",
    "mdworker_shared",
    "mdsync",
    "corespotlightd",
    "spotlightknowledged",
    "spotlightknowledged.updater",
    "spotlightknowledged.importer",
    "fseventsd",
];

/// The Spotlight members of [`IO_HEAVY`].
fn is_spotlight(name: &str) -> bool {
    name.starts_with("md") || name.contains("spotlight")
}

/// One process from `ps`: what any user's process uses, as `ps` reports it
/// (a decaying average of recent CPU, percent of one core).
#[derive(Debug, Clone, PartialEq)]
pub struct SysProc {
    pub pid: u32,
    pub cpu_pct: f32,
    /// The executable's base name.
    pub name: String,
}

/// Parse `ps -axo pid=,pcpu=,comm=`: `<pid> <pcpu> <path with spaces>`.
pub fn parse_ps(text: &str) -> Vec<SysProc> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid = it.next()?.parse().ok()?;
            let cpu = it.next()?.replace(',', ".").parse().ok()?;
            let comm: Vec<&str> = it.collect();
            if comm.is_empty() {
                return None;
            }
            let comm = comm.join(" ");
            let name = comm.rsplit('/').next().unwrap_or(&comm).to_string();
            Some(SysProc {
                pid,
                cpu_pct: cpu,
                name,
            })
        })
        .collect()
}

/// Whether the load looks disk-bound: well above the cores while the CPU
/// has room.
pub fn disk_bound(load1: f64, cores: usize, cpu_pct: f32) -> bool {
    cores > 0
        && load1 >= cores as f64 * DISK_BOUND_LOAD_PER_CORE
        && cpu_pct < DISK_BOUND_MAX_CPU_PCT
}

/// What the I/O-heavy processes use, one row per name, busiest first.
#[derive(Debug, Clone, PartialEq)]
pub struct IoGroup {
    pub name: String,
    pub count: usize,
    pub cpu_pct: f32,
}

/// Group `sys` (from `ps`) by I/O-heavy name and add `fsmonitors`, the
/// user's own `git fsmonitor--daemon` processes (pid, CPU).
pub fn io_groups(sys: &[SysProc], fsmonitors: &[(u32, f32)]) -> Vec<IoGroup> {
    let mut by: BTreeMap<String, (usize, f32)> = BTreeMap::new();
    for p in sys.iter().filter(|p| IO_HEAVY.contains(&p.name.as_str())) {
        let e = by.entry(p.name.clone()).or_default();
        e.0 += 1;
        e.1 += p.cpu_pct;
    }
    if !fsmonitors.is_empty() {
        by.insert(
            FSMONITOR.into(),
            (fsmonitors.len(), fsmonitors.iter().map(|f| f.1).sum()),
        );
    }
    let mut v: Vec<IoGroup> = by
        .into_iter()
        .map(|(name, (count, cpu_pct))| IoGroup {
            name,
            count,
            cpu_pct,
        })
        .collect();
    v.sort_by(|a, b| {
        b.cpu_pct
            .total_cmp(&a.cpu_pct)
            .then(b.count.cmp(&a.count))
            .then(a.name.cmp(&b.name))
    });
    v
}

/// How git's file watcher is named in the groups.
pub const FSMONITOR: &str = "git fsmonitor--daemon";

/// Spotlight's share: the CPU of its processes in `groups`.
pub fn spotlight_cpu(groups: &[IoGroup]) -> f32 {
    groups
        .iter()
        .filter(|g| is_spotlight(&g.name))
        .map(|g| g.cpu_pct)
        .sum()
}

fn group_words(g: &IoGroup) -> String {
    let cores = g.cpu_pct / 100.0;
    let n = if g.count > 1 {
        format!(" ×{}", g.count)
    } else {
        String::new()
    };
    format!("{}{n} {cores:.1} cores", g.name)
}

/// The folders to check against Spotlight: the code roots, `~/.claude`
/// (agent worktrees and transcripts), `~/Library/Developer` (Xcode's derived
/// data and simulators) and `~/Library/Caches`, those that exist. Worktree
/// folders sit inside the code roots or `~/.claude`, so they are covered.
pub fn spotlight_candidates(home: &Path, roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = roots.to_vec();
    for d in [".claude", "Library/Developer", "Library/Caches"] {
        v.push(home.join(d));
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for p in v {
        // A folder inside one already listed adds nothing; the home itself
        // (a root on some setups) is too wide to suggest excluding.
        if p == home || out.iter().any(|o| p.starts_with(o)) {
            continue;
        }
        out.retain(|o| !o.starts_with(&p));
        out.push(p);
    }
    out
}

/// Show `p` with `~` for the home.
fn tilde(p: &Path, home: &Path) -> String {
    match p.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

/// What the engine read for one assessment.
pub struct IoInput<'a> {
    pub now: u64,
    pub load1: f64,
    pub cores: usize,
    pub cpu_pct: f32,
    /// I/O-heavy processes, grouped ([`io_groups`]); empty when `ps` could
    /// not be read.
    pub groups: &'a [IoGroup],
    /// Folders Spotlight still indexes (from [`spotlight_candidates`]).
    pub indexed: &'a [PathBuf],
    pub home: &'a Path,
    /// The user's `git fsmonitor--daemon` processes, for the plan to stop
    /// the idle ones (`None` when there is none to offer).
    pub fsmonitor_plan: Option<ApiRequest>,
}

/// The findings: `disk_bound_load` when the load is disk-bound, and
/// `spotlight_indexing` when Spotlight is busy and still indexes developer
/// folders.
pub fn assess(i: &IoInput) -> Vec<Finding> {
    let mut out = Vec::new();
    let spot_cpu = spotlight_cpu(i.groups);
    let spotlight = (spot_cpu >= SPOTLIGHT_BUSY_PCT && !i.indexed.is_empty())
        .then(|| spotlight_finding(i, spot_cpu));
    if disk_bound(i.load1, i.cores, i.cpu_pct) {
        out.push(load_finding(i, spotlight.as_ref()));
    }
    out.extend(spotlight);
    out
}

fn load_finding(i: &IoInput, spotlight: Option<&Finding>) -> Finding {
    let per_core = i.load1 / i.cores.max(1) as f64;
    let severity = if per_core > DISK_BOUND_HIGH_PER_CORE {
        Severity::High
    } else {
        Severity::Medium
    };
    let busy: Vec<&IoGroup> = i
        .groups
        .iter()
        .filter(|g| g.cpu_pct >= 5.0 || (g.name == FSMONITOR && g.count >= 10))
        .take(6)
        .collect();
    let named = if busy.is_empty() {
        "Mulchie could not tell which processes wait on it (`ps` gave nothing it knows)."
            .to_string()
    } else {
        format!(
            "I/O-heavy now: {}.",
            busy.iter()
                .map(|g| group_words(g))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let mut suggested = Vec::new();
    if spotlight.is_some() {
        suggested.push(Suggestion::call(
            "Show the Spotlight finding: it says which folders to exclude",
            ApiRequest::get(format!(
                "/v1/findings?kind={}",
                FindingKind::SpotlightIndexing.code()
            )),
            true,
        ));
    }
    if let Some(r) = &i.fsmonitor_plan {
        suggested.push(Suggestion::call(
            "Plan stopping git's file watchers in worktrees no session uses",
            r.clone(),
            false,
        ));
    }
    suggested.push(Suggestion::call(
        "List the findings to see what else holds the disk",
        ApiRequest::get("/v1/findings"),
        true,
    ));
    Finding {
        id: FindingKind::DiskBoundLoad.code(),
        kind: FindingKind::DiskBoundLoad,
        category: FindingKind::DiskBoundLoad.category(),
        severity,
        title: format!(
            "Load {:.0} on {} cores is waiting on disk, not CPU (CPU {:.0}% busy)",
            i.load1, i.cores, i.cpu_pct
        ),
        why: format!(
            "The load average counts tasks waiting on disk as well as tasks that want a core. With the CPU at {:.0}%, most of the {:.0} waiting tasks are queued on the disk, so everything that reads files (builds, git, editors) is slow. Starting more builds or agent sessions adds to the queue. {named}",
            i.cpu_pct,
            (i.load1 - i.cores as f64).max(0.0)
        ),
        evidence: Evidence {
            cpu_pct: Some(i.cpu_pct),
            detail: Some(format!(
                "load {:.1} on {} cores ({per_core:.1} per core), CPU {:.0}%",
                i.load1, i.cores, i.cpu_pct
            )),
            culprits: busy
                .iter()
                .map(|g| Culprit {
                    kind: if g.name == FSMONITOR { "process" } else { "system" }.into(),
                    key: if g.name == FSMONITOR {
                        String::new()
                    } else {
                        format!("process:{}", g.name)
                    },
                    name: if g.count > 1 {
                        format!("{} ×{}", g.name, g.count)
                    } else {
                        g.name.clone()
                    },
                    cpu_pct: g.cpu_pct,
                    mem_bytes: 0,
                    swap_bytes: 0,
                })
                .collect(),
            ..Default::default()
        },
        suggested,
        first_seen_unix: i.now,
        last_seen_unix: i.now,
        dismissed: false,
        dismissed_until: None,
    }
}

fn spotlight_finding(i: &IoInput, spot_cpu: f32) -> Finding {
    let severity = if spot_cpu >= SPOTLIGHT_HIGH_PCT {
        Severity::High
    } else {
        Severity::Medium
    };
    let folders: Vec<String> = i.indexed.iter().map(|p| tilde(p, i.home)).collect();
    let n = folders.len();
    let busy: Vec<String> = i
        .groups
        .iter()
        .filter(|g| is_spotlight(&g.name) && g.cpu_pct >= 1.0)
        .map(group_words)
        .collect();
    Finding {
        id: FindingKind::SpotlightIndexing.code(),
        kind: FindingKind::SpotlightIndexing,
        category: FindingKind::SpotlightIndexing.category(),
        severity,
        title: format!(
            "Spotlight is indexing {n} developer folder{} while its indexer uses {:.1} cores",
            if n == 1 { "" } else { "s" },
            spot_cpu / 100.0
        ),
        why: format!(
            "Build output, caches, simulators and agent worktrees change all the time, so Spotlight re-reads them over and over and keeps the disk busy for every other program. Still indexed: {}. To stop it: open System Settings › Spotlight, click Search Privacy (on older macOS: the Privacy tab), click +, and add each folder (in the file dialog press ⌘⇧G and type the path, for example ~/Library/Caches; ⌘⇧. shows hidden folders such as ~/.claude). Spotlight stops indexing them and drops what it had. Mulchie does not change this setting: it is a system setting. A `.metadata_never_index` file is not honoured by recent macOS, so it is not suggested.",
            folders.join(", ")
        ),
        evidence: Evidence {
            cpu_pct: Some(spot_cpu),
            detail: Some(format!(
                "indexed: {}; Spotlight processes: {}",
                folders.join(", "),
                if busy.is_empty() {
                    "none above 1% of a core".into()
                } else {
                    busy.join(", ")
                }
            )),
            path: i.indexed.first().cloned(),
            ..Default::default()
        },
        suggested: vec![Suggestion::call(
            "After adding the folders, list the findings again: this one goes away once the indexer settles",
            ApiRequest::get("/v1/findings"),
            true,
        )],
        first_seen_unix: i.now,
        last_seen_unix: i.now,
        dismissed: false,
        dismissed_until: None,
    }
}

#[cfg(test)]
#[path = "iowait_tests.rs"]
mod tests;
