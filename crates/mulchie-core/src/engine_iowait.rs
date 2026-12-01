//! Disk-bound load and Spotlight, wired into the watch run.
//!
//! [`Engine::io_findings`] runs inside `run_watch`. It reads `ps` only while
//! the load is above the core count, and asks Spotlight about each
//! developer folder only while its indexer is busy, at most once per
//! [`iowait::SPOTLIGHT_RECHECK_SECS`] per folder. It changes nothing.

use super::*;
use crate::iowait::{self, IoGroup, IoInput};
use crate::watch::ApiRequest;

/// Spotlight answers kept between watch runs: folder, indexed, when read.
#[derive(Default)]
pub(crate) struct IoMem {
    spotlight: HashMap<PathBuf, (bool, u64)>,
}

impl Engine {
    /// The `disk_bound_load` and `spotlight_indexing` findings for this
    /// watch run.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn io_findings(
        &self,
        snap: &Snapshot,
        procs: &[crate::process::ProcFacts],
        samples: &HashMap<u32, ProcSample>,
        uid: u32,
        roots: &[PathBuf],
        now: u64,
        fsmonitor_plan: Option<ApiRequest>,
    ) -> Vec<Finding> {
        let cores = snap.cpu_count;
        let load1 = snap.load[0];
        if cores == 0 || load1 <= cores as f64 {
            return Vec::new();
        }
        let fsmon: Vec<(u32, f32)> = procs
            .iter()
            .filter(|p| p.uid == Some(uid) && crate::leftovers::is_fsmonitor(p))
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
            fsmonitor_plan: fsmonitor_plan.clone(),
        })
    }

    /// `fsmonitor_sprawl` and the plan for the idle daemons, when there are
    /// many: one `lsof` over the daemons maps each to the worktree it
    /// watches.
    pub(crate) fn fsmonitor_findings(
        &self,
        procs: &[crate::process::ProcFacts],
        uid: u32,
        now: u64,
    ) -> (Option<Finding>, Option<ApiRequest>) {
        use crate::leftovers::{self, Watcher};
        let own: Vec<&crate::process::ProcFacts> =
            procs.iter().filter(|p| p.uid == Some(uid)).collect();
        let daemons: Vec<&&crate::process::ProcFacts> =
            own.iter().filter(|p| leftovers::is_fsmonitor(p)).collect();
        if daemons.len() < leftovers::FSMONITOR_MANY {
            return (None, None);
        }
        let pids: Vec<u32> = daemons.iter().map(|p| p.pid).collect();
        let Some(dirs) = self.probe.open_dirs(&pids) else {
            return (None, None);
        };
        let is_root = |d: &Path| d.join(".git").exists();
        let watchers: Vec<Watcher> = daemons
            .iter()
            .map(|p| Watcher {
                pid: p.pid,
                start_time: p.start_time,
                worktree: dirs
                    .get(&p.pid)
                    .and_then(|d| leftovers::watched_worktree(d, &is_root)),
            })
            .collect();
        let idle = leftovers::idle_watchers(&watchers, &own);
        let f = leftovers::fsmonitor_finding(now, &watchers, &idle, &self.paths.home);
        let plan = f
            .as_ref()
            .and_then(|f| f.suggested.first().and_then(|s| s.api_request.clone()));
        (f, plan)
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
