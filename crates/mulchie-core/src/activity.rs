//! When a worktree was last used, beyond its files and commits, and whether
//! it holds anything that is not already on a remote.
//!
//! Agent worktrees churn in days, so the sweep needs two answers it can
//! trust:
//!
//! - **Activity.** The newest file change and the last commit miss work that
//!   moved refs without touching files (a checkout, a reset, a rebase) and an
//!   agent session that is open but reading. The worktree's own `HEAD` and
//!   reflog (`logs/HEAD`) change on every checkout, commit and reset; a Claude
//!   Code session writes its transcript under `~/.claude/projects/<cwd>/` on
//!   every turn. The git index is left out on purpose: any `git status`, by
//!   a shell prompt, an editor or Mulchie itself, rewrites it.
//! - **Pushed.** HEAD is an ancestor of its upstream or of the remote's
//!   default branch: every commit is on the remote, so removing a clean
//!   worktree loses nothing (and the branch is kept anyway).

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::git::Git;
use crate::paths::Paths;

fn mtime(p: &Path) -> u64 {
    std::fs::symlink_metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The git directory of the worktree at `path`: the one its `.git` file
/// names (`gitdir: …`), or `path/.git` when that is a directory.
pub fn git_dir(path: &Path) -> Option<PathBuf> {
    let dot = path.join(".git");
    let meta = std::fs::symlink_metadata(&dot).ok()?;
    if meta.is_dir() {
        return Some(dot);
    }
    if !meta.is_file() || meta.len() > 4096 {
        return None;
    }
    let text = std::fs::read_to_string(&dot).ok()?;
    let dir = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
    let dir = Path::new(dir);
    Some(if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        path.join(dir)
    })
}

/// Newest change to the worktree's `HEAD` or reflog: a checkout, commit,
/// reset or rebase there. 0 when neither can be read.
pub fn ref_activity(path: &Path) -> u64 {
    let Some(dir) = git_dir(path) else { return 0 };
    mtime(&dir.join("HEAD")).max(mtime(&dir.join("logs").join("HEAD")))
}

/// Claude Code's folder for sessions started in `cwd`: every character other
/// than an ASCII letter or digit becomes `-`.
pub fn claude_project_dir(paths: &Paths, cwd: &Path) -> PathBuf {
    let name: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    paths.home.join(".claude").join("projects").join(name)
}

/// Last time a Claude Code session working in `path` wrote its transcript,
/// or 0. Looks at the folder for `path` as given and as resolved (macOS
/// shows `/tmp` as `/private/tmp`), and only at the files directly in it.
pub fn claude_session_unix(paths: &Paths, path: &Path) -> u64 {
    let mut dirs = vec![claude_project_dir(paths, path)];
    if let Ok(c) = path.canonicalize() {
        if c != path {
            dirs.push(claude_project_dir(paths, &c));
        }
    }
    let mut newest = 0;
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        newest = newest.max(mtime(&d));
        for e in rd.flatten().take(10_000) {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "jsonl") {
                newest = newest.max(mtime(&p));
            }
        }
    }
    newest
}

/// Every signal of use beyond the file walk and the last commit.
pub fn extra_activity(paths: &Paths, path: &Path) -> u64 {
    ref_activity(path).max(claude_session_unix(paths, path))
}

/// Whether every commit at HEAD of the worktree at `path` is on a remote:
/// HEAD is an ancestor of its branch's upstream, or of the remote's default
/// branch (`origin/HEAD`, `origin/main`, `origin/master`). False when none
/// of those exists or git fails: unknown never reads as pushed.
pub fn pushed(paths: &Paths, path: &Path) -> bool {
    [
        "@{upstream}",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
    ]
    .iter()
    .any(|r| {
        Git::new(paths, path)
            .args(["merge-base", "--is-ancestor", "HEAD", r])
            .run()
            .is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(paths: &Paths, dir: &Path, args: &[&str]) {
        Git::new(paths, dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .run()
            .unwrap();
    }

    #[test]
    fn claude_dir_encodes_like_claude_code() {
        let paths = Paths::under(Path::new("/h"));
        assert_eq!(
            claude_project_dir(
                &paths,
                Path::new("/Users/me/dev/app/.claude/worktrees/a_b-1")
            ),
            paths
                .home
                .join(".claude/projects/-Users-me-dev-app--claude-worktrees-a-b-1")
        );
    }

    #[test]
    fn claude_transcript_counts_as_activity() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path());
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        assert_eq!(claude_session_unix(&paths, &wt), 0);
        let dir = claude_project_dir(&paths, &wt);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("s.jsonl"), "{}").unwrap();
        assert!(claude_session_unix(&paths, &wt) > 0);
        assert!(extra_activity(&paths, &wt) > 0);
    }

    #[test]
    fn pushed_only_when_head_is_on_the_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path());
        let origin = tmp.path().join("origin");
        let clone = tmp.path().join("clone");
        std::fs::create_dir_all(&origin).unwrap();
        g(&paths, &origin, &["init", "-q", "-b", "main"]);
        g(
            &paths,
            &origin,
            &["commit", "-q", "--allow-empty", "-m", "a"],
        );
        g(
            &paths,
            tmp.path(),
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        // A fresh clone of main: nothing beyond origin/main.
        assert!(pushed(&paths, &clone));
        assert!(ref_activity(&clone) > 0);
        // A local commit that is nowhere else.
        g(
            &paths,
            &clone,
            &["commit", "-q", "--allow-empty", "-m", "b"],
        );
        assert!(!pushed(&paths, &clone));
        // A repository with no remote at all is never "pushed".
        assert!(!pushed(&paths, &origin));
    }
}
