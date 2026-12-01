//! Disk-bound load and Spotlight, wired into the watch run.
//!
//! [`Engine::io_findings`] runs inside `run_watch`. It reads `ps` only while
//! the load is above the core count, and asks Spotlight about each
//! developer folder only while its indexer is busy, at most once per
//! [`iowait::SPOTLIGHT_RECHECK_SECS`] per folder. It changes nothing.

use super::*;
use crate::iowait::{self, IoGroup, IoInput};

/// Spotlight answers kept between watch runs: folder, indexed, when read.
#[derive(Default)]
pub(crate) struct IoMem {
    spotlight: HashMap<PathBuf, (bool, u64)>,
}

/// Whether a process is the user's `git fsmonitor--daemon`.
pub(crate) fn is_fsmonitor(p: &crate::process::ProcFacts) -> bool {
    let base = p.name.rsplit('/').next().unwrap_or(&p.name);
    (base == "git" || base.starts_with("git-")) && p.cmd.iter().any(|a| a == "fsmonitor--daemon")
        || base == "git-fsmonitor--daemon"
}

impl Engine {
    /// The `disk_bound_load` and `spotlight_indexing` findings for this
    /// watch run.
    pub(crate) fn io_findings(
        &self,
        snap: &Snapshot,
        procs: &[crate::process::ProcFacts],
        samples: &HashMap<u32, ProcSample>,
        uid: u32,
        roots: &[PathBuf],
        now: u64,
    ) -> Vec<Finding> {
        let cores = snap.cpu_count;
        let load1 = snap.load[0];
        if cores == 0 || load1 <= cores as f64 {
            return Vec::new();
        }
        let fsmon: Vec<(u32, f32)> = procs
            .iter()
            .filter(|p| p.uid == Some(uid) && is_fsmonitor(p))
            .map(|p| (p.pid, samples.get(&p.pid).map(|s| s.cpu_pct).unwrap_or(0.0)))
            .collect();
        let sys = self.probe.system_procs().unwrap_or_default();
        let groups: Vec<IoGroup> = iowait::io_groups(&sys, &fsmon);
        let indexed = if iowait::spotlight_cpu(&groups) >= iowait::SPOTLIGHT_BUSY_PCT {
            self.spotlight_indexed(roots, now)
        } else {
            Vec::new()
        };
        iowait::assess(&IoInput {
            now,
            load1,
            cores,
            cpu_pct: snap.cpu_pct,
            groups: &groups,
            indexed: &indexed,
            home: &self.paths.home,
            fsmonitor_plan: None,
        })
    }

    /// The candidate folders Spotlight still indexes, from the cache or read
    /// now.
    fn spotlight_indexed(&self, roots: &[PathBuf], now: u64) -> Vec<PathBuf> {
        let candidates = iowait::spotlight_candidates(&self.paths.home, roots);
        let mut out = Vec::new();
        for dir in candidates.into_iter().filter(|d| d.is_dir()) {
            let cached = lock(&self.io)
                .spotlight
                .get(&dir)
                .filter(|(_, at)| now.saturating_sub(*at) < iowait::SPOTLIGHT_RECHECK_SECS)
                .map(|(v, _)| *v);
            let indexed = match cached {
                Some(v) => Some(v),
                None => {
                    let v = self.probe.spotlight_indexed(&dir);
                    if let Some(v) = v {
                        lock(&self.io).spotlight.insert(dir.clone(), (v, now));
                    }
                    v
                }
            };
            if indexed == Some(true) {
                out.push(dir);
            }
        }
        out
    }
}

#[cfg(test)]
#[path = "engine_iowait_tests.rs"]
mod tests;
