//! Processes many worktrees leave behind, gathered so one plan ends them.
//!
//! - `fsmonitor_sprawl`: git starts one `fsmonitor--daemon` per worktree
//!   (`core.fsmonitor`), and each keeps watching its worktree after the
//!   agent there is done. Forty of them keep the file-event daemon and the
//!   disk busy. The finding plans SIGTERM for the daemons of worktrees where
//!   nothing else runs; git starts one again the next time a command runs
//!   there.
//! - `removed_directory_processes`: two or more processes whose working
//!   directory was deleted (a removed worktree, often its trash folder),
//!   already reported one by one as `missing_working_directory`; this adds
//!   one plan that ends them all.
//!
//! Pure: the engine hands in what it read. The plans go through
//! `POST /v1/process/plan` with `pids`, so the gate re-checks each process
//! by its start time before anything is sent.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::consumers::Severity;
use crate::process::ProcFacts;
use crate::watch::{ApiRequest, Evidence, Finding, FindingKind, Suggestion};

/// Report the watchers past this many in all ...
pub const FSMONITOR_MANY: usize = 10;
/// ... once at least this many of them sit in idle worktrees.
pub const FSMONITOR_IDLE_MIN: usize = 3;
/// High past this many in all.
pub const FSMONITOR_HIGH: usize = 30;
/// At most this many pids in one plan.
pub const MAX_PLAN_PIDS: usize = 500;

/// Whether a process is git's file system monitor daemon.
pub fn is_fsmonitor(p: &ProcFacts) -> bool {
    let base = p.name.rsplit('/').next().unwrap_or(&p.name);
    base == "git-fsmonitor--daemon"
        || ((base == "git" || base.starts_with("git-"))
            && p.cmd.iter().any(|a| a == "fsmonitor--daemon"))
}

/// The worktree a daemon watches: the deepest of its open directories that
/// is a git worktree root (holds `.git`). `is_root` is the check, so tests
/// need no disk.
pub fn watched_worktree(dirs: &[PathBuf], is_root: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut v: Vec<&PathBuf> = dirs.iter().collect();
    v.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    v.into_iter().find(|d| is_root(d)).cloned()
}

/// One daemon with the worktree it watches.
#[derive(Debug, Clone, PartialEq)]
pub struct Watcher {
    pub pid: u32,
    pub start_time: u64,
    pub worktree: Option<PathBuf>,
}

/// Whether anything but git runs in `wt`: a process of the user (not a
/// daemon, not git itself) whose working directory is inside it.
pub fn worktree_busy(wt: &Path, procs: &[&ProcFacts]) -> bool {
    procs.iter().any(|p| {
        let base = p.name.rsplit('/').next().unwrap_or(&p.name);
        !(base == "git" || base.starts_with("git-"))
            && p.cwd.as_deref().is_some_and(|c| c.starts_with(wt))
    })
}

/// A plan request for `pids` with SIGTERM.
pub fn term_plan(pids: &[u32]) -> ApiRequest {
    let pids: Vec<u32> = pids.iter().copied().take(MAX_PLAN_PIDS).collect();
    ApiRequest::post(
        "/v1/process/plan",
        serde_json::json!({ "pids": pids, "signal": "term" }),
    )
}

/// The idle daemons (worktree known, nothing else running there, or the
/// worktree gone), oldest first.
pub fn idle_watchers(watchers: &[Watcher], own: &[&ProcFacts]) -> Vec<Watcher> {
    let mut v: Vec<Watcher> = watchers
        .iter()
        .filter(|w| {
            w.worktree
                .as_deref()
                .is_some_and(|wt| !wt.is_dir() || !worktree_busy(wt, own))
        })
        .cloned()
        .collect();
    v.sort_by_key(|w| (w.start_time, w.pid));
    v
}

/// `fsmonitor_sprawl`, when there are many daemons and some sit idle.
pub fn fsmonitor_finding(
    now: u64,
    watchers: &[Watcher],
    idle: &[Watcher],
    home: &Path,
) -> Option<Finding> {
    let n = watchers.len();
    if n < FSMONITOR_MANY || idle.len() < FSMONITOR_IDLE_MIN {
        return None;
    }
    let severity = if n >= FSMONITOR_HIGH {
        Severity::High
    } else {
        Severity::Medium
    };
    let unknown = watchers.iter().filter(|w| w.worktree.is_none()).count();
    let names: Vec<String> = idle
        .iter()
        .filter_map(|w| w.worktree.as_deref())
        .take(8)
        .map(|p| short(p, home))
        .collect();
    let pids: Vec<u32> = idle.iter().map(|w| w.pid).collect();
    Some(Finding {
        id: FindingKind::FsmonitorSprawl.code(),
        kind: FindingKind::FsmonitorSprawl,
        category: FindingKind::FsmonitorSprawl.category(),
        severity,
        title: format!(
            "{n} git file watchers are running, {} in worktrees where nothing else runs",
            idle.len()
        ),
        why: format!(
            "git starts one `fsmonitor--daemon` per worktree (core.fsmonitor) and leaves it watching after the agent there is done. Each one receives every file event in its worktree, so many of them keep fseventsd and the disk busy. Ending the idle ones is safe: git starts the daemon again the next time a command runs in that worktree. Idle: {}{}.{}",
            names.join(", "),
            if idle.len() > names.len() {
                format!(" and {} more", idle.len() - names.len())
            } else {
                String::new()
            },
            if unknown > 0 {
                format!(" {unknown} could not be matched to a worktree and are left out.")
            } else {
                String::new()
            }
        ),
        evidence: Evidence {
            name: Some("git fsmonitor--daemon".into()),
            detail: Some(format!(
                "{n} daemons; idle pids: {}",
                pids.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ")
            )),
            ..Default::default()
        },
        suggested: vec![Suggestion::call(
            format!(
                "Plan stopping the {} idle file watchers (SIGTERM; review the list first)",
                idle.len()
            ),
            term_plan(&pids),
            false,
        )],
        first_seen_unix: now,
        last_seen_unix: now,
        dismissed: false,
        dismissed_until: None,
    })
}

/// `removed_directory_processes`, from this run's `missing_working_directory`
/// findings, when there are two or more.
pub fn removed_dirs_finding(now: u64, raw: &[Finding], home: &Path) -> Option<Finding> {
    let mut hits: Vec<(u32, String, PathBuf)> = raw
        .iter()
        .filter(|f| f.kind == FindingKind::MissingWorkingDirectory)
        .filter_map(|f| {
            Some((
                f.evidence.pid?,
                f.evidence.name.clone().unwrap_or_default(),
                f.evidence.cwd.clone().unwrap_or_default(),
            ))
        })
        .collect();
    if hits.len() < 2 {
        return None;
    }
    hits.sort_by_key(|h| h.0);
    let mut by_name: HashMap<&str, usize> = HashMap::new();
    for h in &hits {
        *by_name.entry(h.1.as_str()).or_default() += 1;
    }
    let mut names: Vec<(&str, usize)> = by_name.into_iter().collect();
    names.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let words: Vec<String> = names
        .iter()
        .take(5)
        .map(|(n, c)| {
            if *c > 1 {
                format!("{n} ×{c}")
            } else {
                n.to_string()
            }
        })
        .collect();
    let trash = hits
        .iter()
        .filter(|h| h.2.to_string_lossy().contains("trash"))
        .count();
    let pids: Vec<u32> = hits.iter().map(|h| h.0).collect();
    let n = hits.len();
    Some(Finding {
        id: FindingKind::RemovedDirectoryProcesses.code(),
        kind: FindingKind::RemovedDirectoryProcesses,
        category: FindingKind::RemovedDirectoryProcesses.category(),
        severity: Severity::Medium,
        title: format!("{n} processes are still running in directories that were deleted"),
        why: format!(
            "Their working directories (usually removed worktrees{}) are gone, so they are left over from finished work and hold memory, CPU and sometimes ports. Each is also listed as missing_working_directory; this plans ending all of them at once. They are: {}. First: {}.",
            if trash > 0 {
                format!(", {trash} of them in a trash folder")
            } else {
                String::new()
            },
            words.join(", "),
            short(&hits[0].2, home)
        ),
        evidence: Evidence {
            detail: Some(format!(
                "pids: {}",
                pids.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ")
            )),
            ..Default::default()
        },
        suggested: vec![Suggestion::call(
            format!("Plan ending all {n} (SIGTERM; review the list first)"),
            term_plan(&pids),
            false,
        )],
        first_seen_unix: now,
        last_seen_unix: now,
        dismissed: false,
        dismissed_until: None,
    })
}

fn short(p: &Path, home: &Path) -> String {
    match p.strip_prefix(home) {
        Ok(r) => format!("~/{}", r.display()),
        Err(_) => p.display().to_string(),
    }
}

/// Parse `lsof -F ptn` output: each pid's open directories.
pub fn parse_lsof_dirs(text: &str) -> HashMap<u32, Vec<PathBuf>> {
    let mut out: HashMap<u32, Vec<PathBuf>> = HashMap::new();
    let (mut pid, mut dir) = (None, false);
    for l in text.lines() {
        let (tag, rest) = l.split_at(l.len().min(1));
        match tag {
            "p" => pid = rest.parse().ok(),
            "f" => dir = false,
            "t" => dir = rest == "DIR",
            "n" if dir => {
                if let Some(p) = pid {
                    out.entry(p).or_default().push(PathBuf::from(rest));
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
#[path = "leftovers_tests.rs"]
mod tests;
