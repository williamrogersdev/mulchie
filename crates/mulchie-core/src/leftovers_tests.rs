use super::*;
use crate::watch::Evidence;

fn proc(pid: u32, name: &str, cmd: &[&str], cwd: &str) -> ProcFacts {
    ProcFacts {
        pid,
        ppid: 1,
        uid: Some(501),
        name: name.into(),
        exe: None,
        cmd: cmd.iter().map(|s| s.to_string()).collect(),
        cwd: Some(PathBuf::from(cwd)),
        start_time: 1_000 + pid as u64,
    }
}

#[test]
fn git_fsmonitor_daemons_are_recognised() {
    let d = proc(
        1,
        "git",
        &["git", "fsmonitor--daemon", "run", "--detach"],
        "/Users/u",
    );
    assert!(is_fsmonitor(&d));
    assert!(!is_fsmonitor(&proc(2, "git", &["git", "status"], "/x")));
    assert!(!is_fsmonitor(&proc(
        3,
        "node",
        &["node", "fsmonitor--daemon"],
        "/x"
    )));
}

#[test]
fn the_watched_worktree_is_the_deepest_open_git_root() {
    // What lsof showed for a daemon on 2026-12-01: its worktree and every
    // ancestor up to /Users.
    let dirs: Vec<PathBuf> = [
        "/Users/u",
        "/Users/u/Developer/repackify/.claude/worktrees/tap-efc27b",
        "/Users/u/Developer/repackify/.claude/worktrees",
        "/Users/u/Developer/repackify",
        "/Users",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    let roots = |p: &Path| p.ends_with("tap-efc27b") || p.ends_with("repackify");
    assert_eq!(
        watched_worktree(&dirs, &roots),
        Some(PathBuf::from(
            "/Users/u/Developer/repackify/.claude/worktrees/tap-efc27b"
        ))
    );
    assert_eq!(watched_worktree(&dirs[..1], &roots), None);
}

#[test]
fn lsof_directories_are_parsed_per_pid() {
    let text = "p10\nfcwd\ntDIR\nn/Users/u\nf3\ntREG\nn/Users/u/file\nf4\ntDIR\nn/w/a\np11\nf5\ntDIR\nn/w/b\n";
    let m = parse_lsof_dirs(text);
    assert_eq!(
        m[&10],
        vec![PathBuf::from("/Users/u"), PathBuf::from("/w/a")]
    );
    assert_eq!(m[&11], vec![PathBuf::from("/w/b")]);
}

#[test]
fn idle_watchers_are_those_whose_worktree_runs_nothing_else() {
    let t = tempfile::tempdir().unwrap();
    let busy = t.path().join("busy");
    let idle = t.path().join("idle");
    std::fs::create_dir_all(busy.join("src")).unwrap();
    std::fs::create_dir_all(&idle).unwrap();
    let gone = t.path().join("gone");
    let agent = proc(
        50,
        "claude",
        &["claude"],
        busy.join("src").to_str().unwrap(),
    );
    let git = proc(51, "git", &["git", "status"], idle.to_str().unwrap());
    let own = [&agent, &git];
    let w = |pid: u32, wt: Option<&Path>| Watcher {
        pid,
        start_time: pid as u64,
        worktree: wt.map(Path::to_path_buf),
    };
    let watchers = vec![
        w(1, Some(&busy)),
        w(2, Some(&idle)),
        w(3, Some(&gone)),
        w(4, None),
    ];
    let v: Vec<u32> = idle_watchers(&watchers, &own)
        .iter()
        .map(|w| w.pid)
        .collect();
    assert_eq!(
        v,
        [2, 3],
        "git itself does not make a worktree busy; unknown is left out"
    );
}

#[test]
fn many_watchers_with_idle_ones_become_one_finding_with_a_pids_plan() {
    let home = PathBuf::from("/Users/u");
    let watchers: Vec<Watcher> = (0..43)
        .map(|i| Watcher {
            pid: 100 + i,
            start_time: i as u64,
            worktree: Some(home.join(format!("Developer/r/.claude/worktrees/w{i}"))),
        })
        .collect();
    let idle = watchers[..40].to_vec();
    let f = fsmonitor_finding(9, &watchers, &idle, &home).unwrap();
    assert_eq!(f.kind, FindingKind::FsmonitorSprawl);
    assert_eq!(f.severity, Severity::High);
    assert!(
        f.title
            .starts_with("43 git file watchers are running, 40 in worktrees"),
        "{}",
        f.title
    );
    assert!(
        f.why.contains("~/Developer/r/.claude/worktrees/w0"),
        "{}",
        f.why
    );
    assert!(f.why.contains("and 32 more"), "{}", f.why);
    let r = f.suggested[0].api_request.as_ref().unwrap();
    assert_eq!(r.route, "/v1/process/plan");
    let body = r.body.as_ref().unwrap();
    assert_eq!(body["signal"], "term");
    assert_eq!(body["pids"].as_array().unwrap().len(), 40);
    // Few watchers, or none idle: nothing.
    assert!(fsmonitor_finding(9, &watchers[..5], &idle[..5], &home).is_none());
    assert!(fsmonitor_finding(9, &watchers, &idle[..2], &home).is_none());
}

fn missing(pid: u32, name: &str, cwd: &str) -> Finding {
    Finding {
        id: format!("missing_working_directory:{pid}:1"),
        kind: FindingKind::MissingWorkingDirectory,
        category: FindingKind::MissingWorkingDirectory.category(),
        severity: Severity::Medium,
        title: "t".into(),
        why: "w".into(),
        evidence: Evidence {
            pid: Some(pid),
            name: Some(name.into()),
            cwd: Some(PathBuf::from(cwd)),
            ..Default::default()
        },
        suggested: vec![],
        first_seen_unix: 1,
        last_seen_unix: 1,
        dismissed: false,
        dismissed_until: None,
    }
}

#[test]
fn processes_in_removed_directories_get_one_plan_for_all() {
    let home = PathBuf::from("/Users/u");
    let raw = vec![
        missing(
            30,
            "agent-browser",
            "/Users/u/Developer/r/.ccd-trash~abc/wt1",
        ),
        missing(
            20,
            "agent-browser",
            "/Users/u/Developer/r/.ccd-trash~abc/wt2",
        ),
        missing(40, "node", "/Users/u/Developer/r/.claude/worktrees/gone"),
    ];
    let f = removed_dirs_finding(5, &raw, &home).unwrap();
    assert_eq!(f.kind, FindingKind::RemovedDirectoryProcesses);
    assert!(f.title.starts_with("3 processes"), "{}", f.title);
    assert!(f.why.contains("agent-browser ×2, node"), "{}", f.why);
    assert!(f.why.contains("2 of them in a trash folder"), "{}", f.why);
    let body = f.suggested[0]
        .api_request
        .as_ref()
        .unwrap()
        .body
        .clone()
        .unwrap();
    assert_eq!(body["pids"], serde_json::json!([20, 30, 40]));
    assert!(
        removed_dirs_finding(5, &raw[..1], &home).is_none(),
        "one is already its own finding"
    );
}
