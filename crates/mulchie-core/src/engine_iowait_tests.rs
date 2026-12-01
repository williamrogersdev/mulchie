use super::*;
use crate::engine::tests::engine_with_procs;
use crate::iowait::SysProc;
use crate::process::FakeProcesses;
use crate::watch::FindingKind;
use std::sync::atomic::AtomicUsize;

/// `ps` says Spotlight is busy; every folder is indexed; counts the
/// Spotlight questions.
struct IoProbe {
    asked: AtomicUsize,
}

impl crate::watch::WatchProbe for IoProbe {
    fn listeners(&self) -> Option<Vec<crate::watch::Listener>> {
        Some(Vec::new())
    }
    fn signature(&self, _: &Path) -> Option<crate::watch::SigStatus> {
        None
    }
    fn quarantined(&self, _: &Path) -> bool {
        false
    }
    fn system_procs(&self) -> Option<Vec<SysProc>> {
        Some(vec![
            SysProc {
                pid: 494,
                cpu_pct: 208.0,
                name: "mds_stores".into(),
            },
            SysProc {
                pid: 362,
                cpu_pct: 40.0,
                name: "mds".into(),
            },
        ])
    }
    fn spotlight_indexed(&self, _: &Path) -> Option<bool> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Some(true)
    }
}

fn snap(load: f64, cpu: f32) -> Snapshot {
    Snapshot {
        at_unix: now_unix(),
        cpu_count: 16,
        cpu_pct: cpu,
        load: [load, load, load],
        ..Snapshot::default()
    }
}

#[test]
fn a_disk_bound_load_and_spotlight_become_findings_and_spotlight_is_asked_once() {
    let (_t, e) = engine_with_procs(Config::default(), FakeProcesses::empty());
    let probe = Arc::new(IoProbe {
        asked: AtomicUsize::new(0),
    });
    let e = e.with_watch_probe(probe.clone());
    std::fs::create_dir_all(e.paths.home.join(".claude")).unwrap();
    std::fs::create_dir_all(e.paths.home.join("Library/Caches")).unwrap();
    e.set_snapshot(snap(87.0, 74.0));
    let f = e.run_watch();
    let kinds: Vec<FindingKind> = f.iter().map(|f| f.kind).collect();
    assert!(kinds.contains(&FindingKind::DiskBoundLoad), "{kinds:?}");
    assert!(kinds.contains(&FindingKind::SpotlightIndexing), "{kinds:?}");
    let spot = f
        .iter()
        .find(|f| f.kind == FindingKind::SpotlightIndexing)
        .unwrap();
    assert!(
        spot.why.contains("~/.claude") && spot.why.contains("~/Library/Caches"),
        "{}",
        spot.why
    );
    let asked = probe.asked.load(Ordering::SeqCst);
    assert!(asked >= 2, "one question per existing folder");
    // The next run uses the answers it has.
    e.run_watch();
    assert_eq!(probe.asked.load(Ordering::SeqCst), asked);
    // Busy CPU, calm load: neither.
    e.set_snapshot(snap(12.0, 97.0));
    let f = e.run_watch();
    assert!(f.iter().all(|f| !matches!(
        f.kind,
        FindingKind::DiskBoundLoad | FindingKind::SpotlightIndexing
    )));
}
