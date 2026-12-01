//! Pull request state of agent branches, from the user's own `gh`.
//!
//! An agent worktree whose pull request was merged or closed is done, even
//! when its branch is not on the default branch yet (a merge queue, a squash
//! merge not fetched) or never will be (closed). The local checks in
//! [`crate::merged`] miss many of those, so the sweep left most worktrees
//! alone. This reads `gh pr list` once per repository: only for a
//! repository whose `origin` is on github.com, only when `gh` is installed,
//! with a timeout, and cached for [`CACHE_SECS`]. It contacts GitHub with
//! the user's own `gh` login; `worktree_pr_check: false` turns it off.
//!
//! The answer only waives the idle window, like a merged branch does: the
//! worktree must still be clean, unused (no process has its working
//! directory there) and pass every other refusal of the safety gate. Its
//! branch is kept.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;

use crate::paths::Paths;

/// How long one repository's answer is kept.
pub const CACHE_SECS: u64 = 600;
/// How many pull requests one read asks for (newest first).
const LIMIT: &str = "300";
const TIMEOUT: Duration = Duration::from_secs(15);

/// The state of the newest pull request from a branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

#[derive(Deserialize)]
struct Row {
    #[serde(rename = "headRefName")]
    head: String,
    #[serde(rename = "headRefOid", default)]
    oid: String,
    state: String,
}

/// The newest pull request from a branch: its state and the commit it ended
/// on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pr {
    pub state: PrState,
    pub head_oid: String,
}

/// Each branch's pull request from `gh pr list --state all --json
/// headRefName,headRefOid,state` (newest first). An open pull request wins
/// over older closed ones; else the newest decides.
pub fn parse(json: &str) -> Option<HashMap<String, Pr>> {
    let rows: Vec<Row> = serde_json::from_str(json).ok()?;
    let mut out: HashMap<String, Pr> = HashMap::new();
    for r in rows {
        let s = match r.state.as_str() {
            "OPEN" => PrState::Open,
            "MERGED" => PrState::Merged,
            "CLOSED" => PrState::Closed,
            _ => continue,
        };
        let pr = Pr {
            state: s,
            head_oid: r.oid,
        };
        match out.get(&r.head).map(|p| p.state) {
            None => {
                out.insert(r.head, pr);
            }
            Some(PrState::Open) => {}
            Some(_) if s == PrState::Open => {
                out.insert(r.head, pr);
            }
            Some(_) => {}
        }
    }
    Some(out)
}

/// Whether `url` is a github.com remote.
pub fn is_github(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("https://github.com/")
        || u.starts_with("git@github.com:")
        || u.starts_with("ssh://git@github.com/")
}

type Cache = HashMap<PathBuf, (u64, Option<HashMap<String, Pr>>)>;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The newest pull request from `branch` in `repo`, or `None` when unknown
/// (no GitHub remote, no `gh`, not logged in, a timeout, no pull request).
pub fn lookup(paths: &Paths, repo: &Path, branch: &str) -> Option<Pr> {
    let t = now();
    {
        let c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, m)) = c.as_ref().and_then(|c| c.get(repo)) {
            if t.saturating_sub(*at) < CACHE_SECS {
                return m.as_ref().and_then(|m| m.get(branch).cloned());
            }
        }
    }
    let m = read(paths, repo);
    let out = m.as_ref().and_then(|m| m.get(branch).cloned());
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let c = c.get_or_insert_with(HashMap::new);
    if c.len() > 256 {
        c.clear();
    }
    c.insert(repo.to_path_buf(), (t, m));
    out
}

fn read(paths: &Paths, repo: &Path) -> Option<HashMap<String, Pr>> {
    let url = crate::git::git(paths, repo, &["remote", "get-url", "origin"]).ok()?;
    if !is_github(&url) {
        return None;
    }
    let gh = which_gh()?;
    let mut cmd = std::process::Command::new(gh);
    cmd.current_dir(repo).args([
        "pr",
        "list",
        "--state",
        "all",
        "--limit",
        LIMIT,
        "--json",
        "headRefName,headRefOid,state",
    ]);
    // gh must not prompt or page.
    cmd.env("GH_PROMPT_DISABLED", "1").env("GH_PAGER", "cat");
    let out = crate::git::run_with_timeout(cmd, TIMEOUT).ok()?;
    if !out.success {
        return None;
    }
    parse(&String::from_utf8_lossy(&out.stdout))
}

/// `gh` from the usual install places or `PATH` (the app's launchd
/// environment has a short `PATH`).
fn which_gh() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
    ];
    if let Some(p) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&p));
    }
    dirs.into_iter().map(|d| d.join("gh")).find(|p| p.is_file())
}

/// Tests: forget cached answers.
#[cfg(test)]
pub(crate) fn clear_cache() {
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_wins_else_the_newest_decides() {
        let j = r#"[
            {"headRefName":"a","headRefOid":"a1","state":"MERGED"},
            {"headRefName":"b","headRefOid":"b1","state":"CLOSED"},
            {"headRefName":"b","headRefOid":"b2","state":"OPEN"},
            {"headRefName":"c","headRefOid":"c2","state":"CLOSED"},
            {"headRefName":"c","headRefOid":"c1","state":"MERGED"},
            {"headRefName":"d","state":"DRAFT?"}
        ]"#;
        let m = parse(j).unwrap();
        assert_eq!(m["a"].state, PrState::Merged);
        assert_eq!(m["a"].head_oid, "a1");
        assert_eq!(m["b"].state, PrState::Open, "a newer pull request is open");
        assert_eq!(m["c"].state, PrState::Closed, "the newest one was closed");
        assert_eq!(m["c"].head_oid, "c2");
        assert!(!m.contains_key("d"));
        assert!(parse("not json").is_none());
    }

    #[test]
    fn only_github_remotes_are_asked() {
        assert!(is_github("https://github.com/o/r.git\n"));
        assert!(is_github("git@github.com:o/r.git"));
        assert!(is_github("ssh://git@github.com/o/r"));
        assert!(!is_github("https://gitlab.com/o/r.git"));
        assert!(!is_github("/tmp/some/bare.git"));
    }

    #[test]
    fn a_repository_without_a_github_remote_is_never_asked() {
        clear_cache();
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::under(t.path());
        let repo = t.path().join("r");
        std::fs::create_dir_all(&repo).unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        assert_eq!(lookup(&paths, &repo, "main"), None);
    }
}
