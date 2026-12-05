//! Disk map: package and toolchain caches, and every git worktree under the scan
//! roots. Read-only; removal goes through the safety gate.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use crate::config::Config;
use crate::git::{self, git, run_with_timeout, GitError};
use crate::measure::{measure_tree, Background};
use crate::paths::Paths;
use crate::process::{is_tool, ProcessSource};
use crate::reclaim::{dir_size, SizeMemo, REMEASURE_SECS};
use crate::safety::{any_cwd_in, is_agent_worktree, SkipReason, KNOWN_CACHE_DIRS};

/// Repositories scanned at once: by a requested scan, and by the periodic
/// one, which runs in the background and must not be felt.
const REPO_WORKERS: usize = 8;
const QUIET_WORKERS: usize = 2;

/// A worktree changed (a file or a commit) within this long is measured on
/// every scan; an older one only when something about it moved.
pub const ACTIVE_SECS: u64 = 86_400;

/// What a scan measured in one worktree: the expensive part (a walk of
/// every file and a `git status`), kept so the next periodic scan can skip
/// it for a worktree that shows no sign of change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeMemo {
    pub at_unix: u64,
    pub head: Option<String>,
    /// Modification time of the worktree's folder and of its git index.
    pub mark: (u64, u64),
    pub in_use: bool,
    pub bytes: u64,
    pub dirty_files: usize,
    pub status_error: Option<String>,
    pub last_commit_unix: u64,
    /// Newest file change the walk saw.
    pub newest: u64,
    pub activity_unknown: bool,
    /// Allocated bytes inside caches (`node_modules`, `target`, …).
    #[serde(default)]
    pub cache_bytes: u64,
    /// `bytes` was measured by this memo's scan, not carried over.
    #[serde(default = "yes")]
    pub sized: bool,
    /// Newest checkout, commit, reset or Claude Code session turn there
    /// (see [`crate::activity::extra_activity`]).
    #[serde(default)]
    pub extra: u64,
    /// Clean, and HEAD is on its upstream or the remote's default branch
    /// (see [`crate::activity::pushed`]).
    #[serde(default)]
    pub pushed: bool,
}

fn yes() -> bool {
    true
}

impl WorktreeMemo {
    /// Whether the periodic scan may reuse this. A worktree that shows no
    /// sign of change (not in use then or now, the same commit, folder and
    /// index untouched, idle for [`ACTIVE_SECS`] when measured) is reused for
    /// [`REMEASURE_SECS`]. Any other one, where agents and builds work, is
    /// reused for [`BUSY_REMEASURE_SECS`]: it cannot be swept while busy,
    /// so its figures are only shown, and walking every busy worktree on
    /// every scan cost minutes of CPU on a machine full of agents. A
    /// measurement that failed is never reused. The safety gate reads a
    /// worktree again itself before removing it, so a reused figure is never
    /// acted on.
    fn fresh(&self, now: u64, head: &Option<String>, mark: (u64, u64), in_use: bool) -> bool {
        let age = now.saturating_sub(self.at_unix);
        let unchanged_and_idle = !in_use
            && !self.in_use
            && self.head == *head
            && self.mark == mark
            && !self.activity_unknown
            && self
                .at_unix
                .saturating_sub(self.newest.max(self.last_commit_unix))
                >= ACTIVE_SECS;
        self.status_error.is_none()
            && age
                < if unchanged_and_idle {
                    REMEASURE_SECS
                } else {
                    BUSY_REMEASURE_SECS
                }
    }
}

/// How long the periodic scan reuses the figures of a busy worktree (in
/// use, changed, or active within [`ACTIVE_SECS`]).
pub const BUSY_REMEASURE_SECS: u64 = 2 * 3600;

/// What the last scans measured. The engine keeps one between periodic
/// scans, and in `<config dir>/scan-memo.json` across restarts; a scan
/// someone asked for starts from an empty one.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanMemo {
    pub worktrees: HashMap<PathBuf, WorktreeMemo>,
    pub caches: HashMap<PathBuf, SizeMemo>,
    pub stores: HashMap<PathBuf, SizeMemo>,
}

/// Bumped whenever the saved memo's meaning changes; another version is
/// ignored, and the next scan measures everything.
const MEMO_FORMAT: u32 = 1;

/// A saved memo larger than this is ignored rather than read.
const MEMO_MAX_BYTES: u64 = 16 << 20;

#[derive(Serialize, Deserialize)]
struct SavedMemo {
    format: u32,
    worktrees: Vec<(String, WorktreeMemo)>,
    caches: Vec<(String, SizeMemo)>,
    stores: Vec<(String, SizeMemo)>,
}

impl ScanMemo {
    fn file(paths: &Paths) -> PathBuf {
        paths.config_dir.join("scan-memo.json")
    }

    /// The memo the last engine saved, or an empty one when there is none,
    /// it is not a plain file, or it cannot be read. It is only a cache:
    /// a figure from it is shown, never acted on (the safety gate measures
    /// again before it removes anything). Entries measured after `now`
    /// (the clock moved back) are dropped; [`WorktreeMemo`]'s and
    /// [`SizeMemo`]'s own age rules drop the old ones.
    pub fn load(paths: &Paths, now: u64) -> Self {
        let path = Self::file(paths);
        let plain = std::fs::symlink_metadata(&path)
            .is_ok_and(|m| m.file_type().is_file() && m.len() <= MEMO_MAX_BYTES);
        let saved: Option<SavedMemo> = plain
            .then(|| std::fs::read(&path).ok())
            .flatten()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .filter(|s: &SavedMemo| s.format == MEMO_FORMAT);
        let Some(s) = saved else {
            return Self::default();
        };
        fn keep<T>(v: Vec<(String, T)>, now: u64, at: impl Fn(&T) -> u64) -> HashMap<PathBuf, T> {
            v.into_iter()
                .filter(|(_, m)| at(m) <= now)
                .map(|(p, m)| (PathBuf::from(p), m))
                .collect()
        }
        Self {
            worktrees: keep(s.worktrees, now, |m| m.at_unix),
            caches: keep(s.caches, now, |m| m.at_unix),
            stores: keep(s.stores, now, |m| m.at_unix),
        }
    }

    /// Write the memo for the next engine (mode 0600: it names the user's
    /// worktrees). Paths that are not UTF-8 are left out and measured again.
    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        fn list<T: Clone>(m: &HashMap<PathBuf, T>) -> Vec<(String, T)> {
            let mut v: Vec<_> = m
                .iter()
                .filter_map(|(p, x)| Some((p.to_str()?.to_string(), x.clone())))
                .collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        }
        let saved = SavedMemo {
            format: MEMO_FORMAT,
            worktrees: list(&self.worktrees),
            caches: list(&self.caches),
            stores: list(&self.stores),
        };
        let data = serde_json::to_vec(&saved).map_err(std::io::Error::other)?;
        std::fs::create_dir_all(&paths.config_dir)?;
        crate::config::write_atomic(&Self::file(paths), &data, 0o600)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Category {
    pub key: String,
    pub name: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub hint: String,
    pub prunable: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Worktree {
    pub path: PathBuf,
    pub repo: PathBuf,
    pub repo_name: String,
    pub name: String,
    pub branch: Option<String>,
    pub detached: bool,
    pub agent: bool,
    /// Everything in the worktree, `node_modules` and build output included.
    pub bytes: u64,
    /// The part of `bytes` in caches (`node_modules`, `target`, `.next`, …)
    /// that the next install or build makes again.
    pub cache_bytes: u64,
    pub last_activity_unix: u64,
    pub last_commit_unix: u64,
    pub idle_days: u64,
    pub dirty_files: usize,
    pub merged: bool,
    /// How `merged` was decided: `ancestor`, `upstream_gone` or `squash`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_by: Option<crate::merged::MergedBy>,
    /// Clean, quiet for `worktree_pushed_hours`, and every commit is on the
    /// remote: nothing to lose, so it is swept before `worktree_idle_days`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pushed: bool,
    /// HEAD commit at scan time. Removal requests carry it as the expected HEAD.
    pub head: Option<String>,
    /// git marks the entry prunable (its directory is gone).
    pub missing: bool,
    pub locked: bool,
    pub in_use: bool,
    pub removable: bool,
    pub sweepable: bool,
    pub verdict: String,
    /// Why `git status` could not be read; while set, `dirty_files` is unknown
    /// (reported as 0) and the worktree is never `removable` or `sweepable`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_error: Option<String>,
    /// The walk for the newest file ran out of budget: when it was last used
    /// is unknown, so it is not `sweepable`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub activity_unknown: bool,
    /// False while a scan that has not reached this worktree yet runs: the
    /// figures are the last scan's (or none), and it is never sweepable.
    pub measured: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct DiskMap {
    pub at_unix: u64,
    pub took_ms: u64,
    pub categories: Vec<Category>,
    pub worktrees: Vec<Worktree>,
    pub worktree_bytes: u64,
    pub sweepable_bytes: u64,
    /// False for a partial map handed out while the scan still runs.
    pub complete: bool,
    /// Every folder directly in the home directory of [`HOME_MIN_BYTES`] or
    /// more, largest first, with what it is and whether it is safe to
    /// clear: where the rest of the disk went.
    pub home: Vec<HomeDir>,
}

/// A folder directly in the home directory, measured.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HomeDir {
    pub path: PathBuf,
    pub bytes: u64,
    /// What it holds.
    pub what: String,
    /// Whether and how space can be freed there.
    pub safe: String,
}

/// Home folders smaller than this are left out of [`DiskMap::home`].
pub const HOME_MIN_BYTES: u64 = 1 << 30;

/// What a folder in the home directory is, and whether it is safe to clear.
pub fn describe_home(name: &str) -> (&'static str, &'static str) {
    match name {
        ".tart" => (
            "Tart virtual machines (vms/) and pulled images (cache/)",
            "cache: prune key `tart`; VMs: only you delete them (`tart delete`)",
        ),
        ".gemini" => (
            "Gemini CLI and Antigravity data; antigravity/worktrees holds agent worktrees",
            "worktrees are swept like other agent worktrees; leave the rest",
        ),
        ".codex" => (
            "Codex sessions, logs and worktrees",
            "worktrees are swept like other agent worktrees; leave the rest",
        ),
        ".claude" => (
            "Claude Code settings, session transcripts and worktree backups",
            "keep; old transcripts and backups can go by hand",
        ),
        ".cursor" => ("Cursor settings, extensions and worktrees", "keep"),
        ".colima" => (
            "Colima container VM disks",
            "free space inside with `docker system prune`",
        ),
        ".docker" => (
            "Docker CLI config and buildx cache",
            "`docker buildx prune`",
        ),
        ".android" => ("Android emulator images (avd/)", "delete unused emulators"),
        ".gradle" => (
            "Gradle caches and wrappers",
            "rebuildable; `rm -rf ~/.gradle/caches`",
        ),
        ".cargo" => (
            "Rust crates and installed binaries",
            "registry/ and git/ are rebuildable",
        ),
        ".rustup" => ("Rust toolchains", "`rustup toolchain uninstall <old>`"),
        ".npm" => ("npm cache", "prune key `npm`"),
        ".bun" => ("bun and its install cache", "prune key `bun`"),
        ".pnpm-store" => ("pnpm store", "`pnpm store prune`"),
        ".cache" => (
            "tool caches (uv, Hugging Face, pre-commit, …)",
            "mostly rebuildable",
        ),
        ".ollama" => ("Ollama models", "`ollama rm <model>`"),
        ".local" => (
            "user-installed tools and their data",
            "check before deleting",
        ),
        ".Trash" => ("the Trash", "empty the Trash"),
        "Library" => (
            "macOS app data: caches, simulators, containers, mail",
            "see the categories for the parts that can be cleared",
        ),
        "Developer" | "dev" | "src" | "code" | "projects" | "repos" => (
            "your repositories and their agent worktrees",
            "worktrees: plan_worktree_sweep; build caches: plan_cache_cleanup",
        ),
        "Downloads" | "Documents" | "Desktop" | "Movies" | "Music" | "Pictures" => {
            ("your files", "yours; Mulchie never deletes them")
        }
        n if n.starts_with('.') => (
            "an app's or tool's data folder (a database, VMs, a cache)",
            "check what writes it before deleting",
        ),
        _ => (
            "your files or an app's",
            "yours; Mulchie never deletes them",
        ),
    }
}

/// The real folders directly in the home directory (no links).
fn home_folders(paths: &Paths) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(&paths.home) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink()))
        .map(|e| e.path())
        .collect();
    v.sort();
    v
}

struct CatDef {
    key: &'static str,
    name: &'static str,
    path: PathBuf,
    hint: &'static str,
    prune: Option<Prune>,
}

/// A package manager's own prune command, and the processes that must not be
/// running while it runs.
#[derive(Clone, Copy)]
struct Prune {
    bin: &'static str,
    args: &'static [&'static str],
    /// Any running process of these tools refuses the prune.
    busy: &'static [&'static str],
    /// These tools refuse it only while running one of the subcommands
    /// that write to the cache: `bun install`, not `bun run dev`. On a
    /// machine full of agents some `bun` or `pnpm` always runs, so refusing
    /// on any of them meant the prune never ran.
    writers: &'static [(&'static str, &'static [&'static str])],
}

const fn prune(
    bin: &'static str,
    args: &'static [&'static str],
    busy: &'static [&'static str],
) -> Option<Prune> {
    Some(Prune {
        bin,
        args,
        busy,
        writers: &[],
    })
}

const fn prune_w(
    bin: &'static str,
    args: &'static [&'static str],
    busy: &'static [&'static str],
    writers: &'static [(&'static str, &'static [&'static str])],
) -> Option<Prune> {
    Some(Prune {
        bin,
        args,
        busy,
        writers,
    })
}

/// npm subcommands that write `~/.npm`.
const NPM_WRITES: &[&str] = &[
    "install",
    "i",
    "ci",
    "add",
    "update",
    "up",
    "uninstall",
    "remove",
    "rm",
    "un",
    "exec",
    "x",
    "cache",
    "dedupe",
    "pack",
    "publish",
    "rebuild",
    "link",
    "init",
    "create",
];
/// bun subcommands that write its install cache.
const BUN_WRITES: &[&str] = &[
    "install", "i", "add", "a", "remove", "rm", "update", "upgrade", "x", "create", "c", "link",
    "unlink", "pm", "patch", "outdated", "publish", "init",
];
/// pnpm subcommands that write its store.
const PNPM_WRITES: &[&str] = &[
    "install",
    "i",
    "add",
    "update",
    "up",
    "upgrade",
    "remove",
    "rm",
    "uninstall",
    "un",
    "dlx",
    "fetch",
    "import",
    "rebuild",
    "rb",
    "store",
    "link",
    "ln",
    "unlink",
    "patch",
    "patch-commit",
    "dedupe",
    "prune",
    "create",
    "setup",
    "env",
    "self-update",
    "deploy",
];
/// tart subcommands that write its image cache.
const TART_WRITES: &[&str] = &["pull", "clone", "push", "prune", "create"];

/// Whether `p` is a process that must not run while `pr` runs: one of
/// `pr.busy`, or one of `pr.writers` running a subcommand that writes the
/// cache. A process whose command line could not be read counts as
/// writing.
fn blocks_prune(p: &crate::process::ProcFacts, pr: &Prune) -> bool {
    if is_tool(p, pr.busy) {
        return true;
    }
    pr.writers.iter().any(|(tool, subs)| {
        is_tool(p, &[tool])
            && (p.cmd.len() < 2 || subcommand(&p.cmd, tool).is_some_and(|w| subs.contains(&w)))
    })
}

/// The first word of `cmd` after the program that is not an option or a
/// path to the tool itself (`node …/npm-cli.js install` gives `install`).
/// `None` when there is none (`bun` alone, a REPL).
fn subcommand<'a>(cmd: &'a [String], tool: &str) -> Option<&'a str> {
    cmd.iter()
        .skip(1)
        .map(String::as_str)
        .filter(|w| !w.starts_with('-'))
        .find(|w| {
            let base = Path::new(w)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            !(w.contains('/') && (base == tool || base.starts_with(&format!("{tool}-"))))
        })
}

/// Longest a package-manager prune may run before its process group is killed.
pub const PRUNE_TIMEOUT: Duration = Duration::from_secs(600);

/// The cache categories for this platform.
fn categories_for(paths: &Paths) -> Vec<CatDef> {
    categories_for_os(paths, cfg!(target_os = "macos"))
}

/// The cache categories for macOS (`macos`) or Linux and other Unixes.
fn categories_for_os(paths: &Paths, macos: bool) -> Vec<CatDef> {
    let home = &paths.home;
    let lib = home.join("Library");
    let cache = home.join(".cache");
    let share = home.join(".local/share");
    let c = |key, name, path, hint, prune| CatDef {
        key,
        name,
        path,
        hint,
        prune,
    };
    // Shared by both platforms.
    let mut v = vec![
        c(
            "cargo_registry",
            "Cargo registry",
            home.join(".cargo/registry"),
            "downloaded crate sources; refetched on demand",
            None,
        ),
        c(
            "cargo_git",
            "Cargo git checkouts",
            home.join(".cargo/git"),
            "safe to delete; refetched on next build",
            None,
        ),
        c(
            "rustup",
            "Rust toolchains",
            home.join(".rustup/toolchains"),
            "rustup toolchain uninstall <old>",
            None,
        ),
        c(
            "npm",
            "npm cache",
            home.join(".npm"),
            "npm cache clean --force",
            prune_w(
                "npm",
                &["cache", "clean", "--force"],
                &["npx"],
                &[("npm", NPM_WRITES), ("npm-cli", NPM_WRITES)],
            ),
        ),
        c(
            "bun",
            "bun install cache",
            home.join(".bun/install/cache"),
            "bun pm cache rm",
            prune_w(
                "bun",
                &["pm", "cache", "rm"],
                &["bunx"],
                &[("bun", BUN_WRITES)],
            ),
        ),
        c(
            "uv",
            "uv cache",
            cache.join("uv"),
            "uv cache prune",
            prune("uv", &["cache", "prune"], &["uv", "uvx"]),
        ),
        c(
            "go",
            "Go module cache",
            home.join("go/pkg/mod"),
            "go clean -modcache",
            // `go build` runs compile, link and asm from the toolchain.
            prune(
                "go",
                &["clean", "-modcache"],
                &["go", "compile", "link", "asm", "cgo"],
            ),
        ),
        c(
            "hf",
            "Hugging Face models",
            cache.join("huggingface"),
            "large model weights",
            None,
        ),
        c(
            "ollama",
            "Ollama models",
            home.join(".ollama/models"),
            "ollama rm <model>",
            None,
        ),
        c(
            "tart",
            "Tart image cache",
            home.join(".tart/cache"),
            "OCI and IPSW images Tart pulled; `tart prune` removes the cache, never a VM",
            // Caches only, and only what Tart has not used for a day.
            prune_w(
                "tart",
                &["prune", "--entries=caches", "--older-than=1"],
                &[],
                &[("tart", TART_WRITES)],
            ),
        ),
        c(
            "tart_vms",
            "Tart VMs",
            home.join(".tart/vms"),
            "virtual machines; only you delete one (`tart delete <name>`)",
            None,
        ),
        c(
            "colima",
            "Colima VMs",
            home.join(".colima"),
            "container VM disks; `docker system prune` inside frees space",
            None,
        ),
        c(
            "android_avd",
            "Android emulators",
            home.join(".android/avd"),
            "emulator images; delete unused ones in Android Studio",
            None,
        ),
        c(
            "gradle",
            "Gradle caches",
            home.join(".gradle/caches"),
            "rebuilt by the next Gradle build",
            None,
        ),
        c(
            "claude_backups",
            "Worktree backups",
            home.join(".claude/worktree-backups"),
            "patches saved before worktree removal",
            None,
        ),
        c(
            "mulchie_backups",
            "Mulchie backups",
            paths.backups_dir.clone(),
            "patches and ignored-file archives saved before worktree removal",
            None,
        ),
    ];
    // `pnpm store prune` removes only packages no project references; it is
    // held back only while pnpm installs.
    let pnpm = prune_w(
        "pnpm",
        &["store", "prune"],
        &["pnpx"],
        &[("pnpm", PNPM_WRITES)],
    );
    let yarn = prune("yarn", &["cache", "clean"], &["yarn"]);
    let pip = prune("pip3", &["cache", "purge"], &["pip", "pip3"]);
    let brew = prune("brew", &["cleanup", "--prune=7"], &["brew"]);
    if macos {
        v.extend([
            c(
                "pnpm",
                "pnpm store",
                lib.join("pnpm/store"),
                "pnpm store prune",
                pnpm,
            ),
            c(
                "yarn",
                "Yarn cache",
                lib.join("Caches/Yarn"),
                "yarn cache clean",
                yarn,
            ),
            c(
                "pip",
                "pip cache",
                lib.join("Caches/pip"),
                "pip cache purge",
                pip,
            ),
            c(
                "homebrew",
                "Homebrew downloads",
                lib.join("Caches/Homebrew"),
                "brew cleanup --prune=7",
                brew,
            ),
            c(
                "xcode_dd",
                "Xcode DerivedData",
                lib.join("Developer/Xcode/DerivedData"),
                "reclaimable as a build cache",
                None,
            ),
            c(
                "simulators",
                "iOS Simulators",
                lib.join("Developer/CoreSimulator"),
                "xcrun simctl delete unavailable",
                prune(
                    "xcrun",
                    &["simctl", "delete", "unavailable"],
                    &["simulator", "simctl", "launchd_sim"],
                ),
            ),
            c(
                "android_sdk",
                "Android SDK",
                lib.join("Android/sdk"),
                "SDK platforms and system images; remove old ones in the SDK Manager",
                None,
            ),
            c(
                "xcode_device_support",
                "Xcode device support",
                lib.join("Developer/Xcode/iOS DeviceSupport"),
                "symbols for devices once connected; safe to delete old versions",
                None,
            ),
            c(
                "docker",
                "Docker disk image",
                lib.join("Containers/com.docker.docker"),
                "docker system prune",
                None,
            ),
            c(
                "lib_caches",
                "~/Library/Caches",
                lib.join("Caches"),
                "app caches; most apps rebuild them",
                None,
            ),
            c(
                "logs",
                "~/Library/Logs",
                lib.join("Logs"),
                "old logs are safe to delete",
                None,
            ),
            c(
                "trash",
                "Trash",
                home.join(".Trash"),
                "empty the Trash",
                None,
            ),
        ]);
    } else {
        v.extend([
            c(
                "pnpm",
                "pnpm store",
                share.join("pnpm/store"),
                "pnpm store prune",
                pnpm,
            ),
            c(
                "yarn",
                "Yarn cache",
                cache.join("yarn"),
                "yarn cache clean",
                yarn,
            ),
            c(
                "pip",
                "pip cache",
                cache.join("pip"),
                "pip cache purge",
                pip,
            ),
            c(
                "homebrew",
                "Homebrew downloads",
                cache.join("Homebrew"),
                "brew cleanup --prune=7",
                brew,
            ),
            c(
                "xdg_cache",
                "~/.cache",
                cache.clone(),
                "app caches; most apps rebuild them",
                None,
            ),
            c(
                "trash",
                "Trash",
                share.join("Trash"),
                "empty the Trash",
                None,
            ),
        ]);
    }
    v
}

/// Scan package caches and every git worktree under the scan roots. `busy_cwds`
/// are the working directories of the user's processes, read now.
pub fn scan(cfg: &Config, paths: &Paths, busy_cwds: &[PathBuf], now: u64) -> DiskMap {
    let mut memo = ScanMemo::default();
    scan_with(cfg, paths, busy_cwds, now, &mut memo, false)
}

/// [`scan`], reusing from `memo` what shows no sign of change and leaving
/// in it what this scan measured (`memo.caches` is the cache scan's and is
/// not touched). `quiet` is the periodic scan: fewer threads, at background
/// priority.
pub fn scan_with(
    cfg: &Config,
    paths: &Paths,
    busy_cwds: &[PathBuf],
    now: u64,
    memo: &mut ScanMemo,
    quiet: bool,
) -> DiskMap {
    scan_progress(cfg, paths, busy_cwds, now, memo, quiet, &|_| {})
}

/// How often [`scan_progress`] hands out a partial map while it works.
const PROGRESS_EVERY: Duration = Duration::from_secs(2);

/// One repository's `git worktree list`, read once per scan.
struct Listed {
    repo: PathBuf,
    repo_name: String,
    merge: crate::merged::RepoMerge,
    entries: Vec<git::WorktreeEntry>,
}

/// [`scan_with`], calling `progress` with a partial map as it goes, so a
/// first scan on a busy machine is useful long before it ends:
///
/// 1. **List**: every repository's `git worktree list` (cheap). The map
///    then holds every worktree, with the last scan's figures where the
///    memo has them and `measured: false` (never sweepable) where it does
///    not.
/// 2. **Judge**: per worktree, not per repository (one repository may hold
///    a hundred), `git status`, the last commit, and the newest file outside
///    caches, which [`crate::measure::newest_tree`] finds without entering
///    `node_modules`. Every verdict, and so every sweep candidate, is known
///    after this phase. Sizes are the last scan's until the next phase.
/// 3. **Size**: the full walk of each judged worktree and every store, at
///    background priority (the disk I/O is throttled behind everything
///    else's).
///
/// A worktree the memo shows unchanged skips phases 2 and 3.
pub fn scan_progress(
    cfg: &Config,
    paths: &Paths,
    busy_cwds: &[PathBuf],
    now: u64,
    memo: &mut ScanMemo,
    quiet: bool,
    progress: &(dyn Fn(&DiskMap) + Sync),
) -> DiskMap {
    let prev: ScanMemo = memo.clone();
    let start = std::time::Instant::now();
    let workers = if quiet { QUIET_WORKERS } else { REPO_WORKERS };
    let cats: Vec<CatDef> = categories_for(paths)
        .into_iter()
        .filter(|c| c.path.exists())
        .collect();

    // 1. List.
    let repos = find_repos(cfg, paths);
    let listed: Vec<Listed> = pool(&repos, workers, false, |r| {
        let entries = git::worktree_list(paths, r).ok()?;
        Some(Listed {
            repo: r.clone(),
            repo_name: file_name_of(r),
            merge: crate::merged::RepoMerge::read(paths, r),
            entries: entries.into_iter().skip(1).filter(|e| !e.bare).collect(),
        })
    })
    .into_iter()
    .flatten()
    .collect();
    let tasks: Vec<(usize, usize)> = listed
        .iter()
        .enumerate()
        .flat_map(|(i, l)| (0..l.entries.len()).map(move |j| (i, j)))
        .collect();
    let in_use: Vec<bool> = tasks
        .iter()
        .map(|&(i, j)| {
            let e = &listed[i].entries[j];
            let canon = e.path.canonicalize().unwrap_or_else(|_| e.path.clone());
            !e.prunable && e.path.is_dir() && any_cwd_in(busy_cwds, &canon, false)
        })
        .collect();
    // What each worktree's row is built from, as the scan learns it.
    let mut state: Vec<Option<WorktreeMemo>> = tasks
        .iter()
        .map(|&(i, j)| prev.worktrees.get(&listed[i].entries[j].path).cloned())
        .collect();
    let mut judged = vec![false; tasks.len()];
    let stores: Mutex<Vec<(Category, SizeMemo)>> = Mutex::new(Vec::new());
    // The stores, then every folder in the home directory (largest work last).
    let homes = home_folders(paths);
    let home_sizes: Mutex<Vec<(PathBuf, SizeMemo)>> = Mutex::new(Vec::new());
    let build = |state: &[Option<WorktreeMemo>], judged: &[bool], done: bool| -> DiskMap {
        let mut rows: Vec<(Worktree, Option<WorktreeMemo>)> = tasks
            .iter()
            .enumerate()
            .map(|(k, &(i, j))| {
                let l = &listed[i];
                let m = state[k].as_ref();
                let mut w = row(&l.entries[j], l, m, in_use[k], cfg, paths, now, judged[k]);
                if !judged[k] {
                    w.measured = false;
                    w.sweepable = false;
                    w.verdict = match m {
                        Some(_) => format!("{} (last scan; checking again)", w.verdict),
                        None => "not checked yet; the scan is still running".to_string(),
                    };
                }
                (w, None)
            })
            .collect();
        workflow_runs(&mut rows, now);
        let mut categories: Vec<Category> =
            lock_or(&stores).iter().map(|(c, _)| c.clone()).collect();
        if !done {
            for c in &cats {
                if categories.iter().all(|x| x.path != c.path) {
                    if let Some(m) = prev.stores.get(&c.path) {
                        categories.push(category(c, m.bytes));
                    }
                }
            }
        }
        let mut worktrees: Vec<Worktree> = rows.into_iter().map(|(w, _)| w).collect();
        let measured: Vec<(PathBuf, u64)> = lock_or(&home_sizes)
            .iter()
            .map(|(p, m)| (p.clone(), m.bytes))
            .collect();
        let mut home: Vec<HomeDir> = homes
            .iter()
            .filter_map(|h| {
                let bytes = measured
                    .iter()
                    .find(|(p, _)| p == h)
                    .map(|(_, b)| *b)
                    .or_else(|| prev.stores.get(h).map(|m| m.bytes))?;
                let (what, safe) = describe_home(&file_name_of(h));
                (bytes >= HOME_MIN_BYTES).then(|| HomeDir {
                    path: h.to_path_buf(),
                    bytes,
                    what: what.to_string(),
                    safe: safe.to_string(),
                })
            })
            .collect();
        home.sort_by_key(|h| std::cmp::Reverse(h.bytes));
        categories.retain(|c| c.bytes > 0);
        categories.sort_by_key(|a| std::cmp::Reverse(a.bytes));
        worktrees.sort_by_key(|a| std::cmp::Reverse(a.bytes));
        let worktree_bytes = worktrees.iter().map(|w| w.bytes).sum();
        let sweepable_bytes = worktrees
            .iter()
            .filter(|w| w.sweepable)
            .map(|w| w.bytes)
            .sum();
        DiskMap {
            at_unix: now,
            took_ms: start.elapsed().as_millis() as u64,
            categories,
            worktrees,
            worktree_bytes,
            sweepable_bytes,
            complete: done,
            home,
        }
    };
    progress(&build(&state, &judged, false));

    let measure_list: Vec<(&Path, Option<&CatDef>)> = cats
        .iter()
        .map(|c| (c.path.as_path(), Some(c)))
        .chain(homes.iter().map(|h| (h.as_path(), None)))
        .collect();
    let cat_queue = Mutex::new(measure_list.iter());
    let queue = Mutex::new(0usize);
    let order: Vec<usize> = (0..tasks.len()).collect();
    let to_size: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    let size_next = Mutex::new(0usize);
    std::thread::scope(|s| {
        // The stores, beside the worktrees: one at a time for the periodic
        // scan, every one at once for a requested scan.
        for _ in 0..if quiet {
            1
        } else {
            cats.len().clamp(1, REPO_WORKERS)
        } {
            let (cat_queue, stores, prev, home_sizes) = (&cat_queue, &stores, &prev, &home_sizes);
            s.spawn(move || {
                let _bg = Background::enter();
                loop {
                    let next = lock_or(cat_queue).next().copied();
                    let Some((path, cat)) = next else { break };
                    let mark = mtime(path);
                    let size = match prev.stores.get(path).filter(|m| {
                        m.mark == mark && now.saturating_sub(m.at_unix) < REMEASURE_SECS
                    }) {
                        Some(m) => m.clone(),
                        None => SizeMemo {
                            at_unix: now,
                            bytes: dir_size(path),
                            mark,
                            in_use: false,
                        },
                    };
                    match cat {
                        Some(c) => lock_or(stores).push((category(c, size.bytes), size)),
                        None => lock_or(home_sizes).push((path.to_path_buf(), size)),
                    }
                }
            });
        }

        // 2. Judge, then 3. size: one pool over worktrees, each result sent
        // back so this thread can hand out partial maps.
        let (tx, rx) = std::sync::mpsc::channel::<(usize, bool, WorktreeMemo)>();
        for _ in 0..workers.min(tasks.len()) {
            let (tx, queue, order) = (tx.clone(), &queue, &order);
            let (listed, tasks, in_use, prev) = (&listed, &tasks, &in_use, &prev);
            s.spawn(move || {
                // Phase 2 at normal priority: it is small, and background
                // I/O on a busy disk can wait for hours.
                loop {
                    let k = {
                        let mut q = lock_or(queue);
                        let k = *q;
                        *q += 1;
                        k
                    };
                    let Some(&k) = order.get(k) else { break };
                    let (i, j) = tasks[k];
                    if let Some((m, fresh)) = judge(
                        &listed[i],
                        &listed[i].entries[j],
                        in_use[k],
                        paths,
                        now,
                        prev,
                    ) {
                        if tx.send((k, fresh, m)).is_err() {
                            return;
                        }
                    }
                }
            });
        }
        drop(tx);
        let mut last = std::time::Instant::now();
        for (k, fresh, m) in rx {
            state[k] = Some(m);
            judged[k] = true;
            if !fresh {
                lock_or(&to_size).push(k);
            }
            if last.elapsed() >= PROGRESS_EVERY {
                progress(&build(&state, &judged, false));
                last = std::time::Instant::now();
            }
        }
        // A worktree git listed but that is not on disk has nothing to judge.
        for (k, &(i, j)) in tasks.iter().enumerate() {
            let e = &listed[i].entries[j];
            if e.prunable || !e.path.is_dir() {
                judged[k] = true;
                state[k] = None;
            }
        }
        progress(&build(&state, &judged, false));

        let (tx, rx) = std::sync::mpsc::channel::<(usize, crate::measure::Measure)>();
        let pending = lock_or(&to_size).len();
        for _ in 0..workers.min(pending) {
            let (tx, size_next, listed, tasks, to_size) =
                (tx.clone(), &size_next, &listed, &tasks, &to_size);
            s.spawn(move || {
                let _bg = Background::enter();
                loop {
                    let next = {
                        let mut n = lock_or(size_next);
                        *n += 1;
                        lock_or(to_size).get(*n - 1).copied()
                    };
                    let Some(k) = next else { break };
                    let (i, j) = tasks[k];
                    let m = measure_tree(&listed[i].entries[j].path, usize::MAX);
                    if tx.send((k, m)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(tx);
        for (k, size) in rx {
            if let Some(m) = state[k].as_mut() {
                m.bytes = size.bytes;
                m.cache_bytes = size.cache_bytes;
                m.sized = true;
            }
            if last.elapsed() >= PROGRESS_EVERY {
                progress(&build(&state, &judged, false));
                last = std::time::Instant::now();
            }
        }
    });

    memo.stores = lock_or(&stores)
        .iter()
        .map(|(c, m)| (c.path.clone(), m.clone()))
        .chain(lock_or(&home_sizes).iter().cloned())
        .collect();
    memo.worktrees = tasks
        .iter()
        .enumerate()
        .filter_map(|(k, &(i, j))| {
            let m = state[k].clone().filter(|m| m.sized)?;
            Some((listed[i].entries[j].path.clone(), m))
        })
        .collect();
    let map = build(&state, &judged, true);
    progress(&map);
    map
}

fn lock_or<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn file_name_of(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn category(c: &CatDef, bytes: u64) -> Category {
    Category {
        key: c.key.to_string(),
        name: c.name.to_string(),
        path: c.path.clone(),
        bytes,
        hint: c.hint.to_string(),
        prunable: c.prune.is_some(),
    }
}

/// Run `f` over `items` on up to `workers` threads, results in order.
fn pool<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    background: bool,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let next = Mutex::new(0usize);
    let out: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());
    std::thread::scope(|s| {
        for _ in 0..workers.min(items.len()).max(1) {
            let (next, out, f) = (&next, &out, &f);
            s.spawn(move || {
                let _bg = background.then(Background::enter);
                loop {
                    let k = {
                        let mut n = lock_or(next);
                        let k = *n;
                        *n += 1;
                        k
                    };
                    let Some(item) = items.get(k) else { break };
                    let r = f(item);
                    lock_or(out)[k] = Some(r);
                }
            });
        }
    });
    out.into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .flatten()
        .collect()
}

fn find_repos(cfg: &Config, paths: &Paths) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in cfg.roots(paths) {
        if let Ok(root) = root.canonicalize() {
            walk_repos(&root, 0, &mut out);
        }
    }
    out.sort();
    out.dedup();
    out
}

fn walk_repos(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 {
        return;
    }
    if dir.join(".git").is_dir() {
        out.push(dir.to_path_buf());
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.')
            || matches!(
                name.as_ref(),
                "node_modules" | "target" | "Library" | "dist" | "build"
            )
        {
            continue;
        }
        walk_repos(&e.path(), depth + 1, out);
    }
}

/// Phase 2 of [`scan_progress`] for one worktree: the memo's figures when it
/// shows no sign of change (`true`), else `git status`, the last commit and
/// the newest file outside caches, with the last known size kept until
/// phase 3 measures it (`false`). `None` for a worktree not on disk.
fn judge(
    l: &Listed,
    e: &git::WorktreeEntry,
    in_use: bool,
    paths: &Paths,
    now: u64,
    prev: &ScanMemo,
) -> Option<(WorktreeMemo, bool)> {
    let path = &e.path;
    if e.prunable || !path.is_dir() {
        return None;
    }
    let mark = (mtime(path), mtime(&git_index(&l.repo, path)));
    if let Some(m) = prev
        .worktrees
        .get(path)
        .filter(|m| m.fresh(now, &e.head, mark, in_use))
    {
        let mut m = m.clone();
        // Cheap, and a Claude Code session may have started, or the remote
        // caught up, since.
        m.extra = crate::activity::extra_activity(paths, path);
        m.pushed =
            m.status_error.is_none() && m.dirty_files == 0 && crate::activity::pushed(paths, path);
        return Some((m, true));
    }
    let (newest, complete) = crate::measure::newest_tree(path, ACTIVITY_BUDGET);
    let (dirty_files, status_error) = match git(
        paths,
        path,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignore-submodules=all",
        ],
    ) {
        Ok(s) => (s.lines().filter(|l| !l.is_empty()).count(), None),
        Err(e) => (0, Some(e.to_string())),
    };
    let last_commit_unix = git(paths, path, &["log", "-1", "--format=%ct", "HEAD"])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let old = prev.worktrees.get(path);
    let pushed = status_error.is_none() && dirty_files == 0 && crate::activity::pushed(paths, path);
    Some((
        WorktreeMemo {
            at_unix: now,
            head: e.head.clone(),
            mark: (mtime(path), mtime(&git_index(&l.repo, path))),
            in_use,
            bytes: old.map_or(0, |m| m.bytes),
            cache_bytes: old.map_or(0, |m| m.cache_bytes),
            sized: false,
            dirty_files,
            status_error,
            last_commit_unix,
            newest,
            activity_unknown: !complete,
            extra: crate::activity::extra_activity(paths, path),
            pushed,
        },
        false,
    ))
}

/// The row for one worktree from what the scan knows of it (`m`, `None` for
/// one not on disk or not measured yet). `checked` is false for a row built
/// from the last scan's memo while this one runs: no `gh` or remote check
/// is made for it, and the caller marks it unmeasured.
#[allow(clippy::too_many_arguments)]
fn row(
    e: &git::WorktreeEntry,
    l: &Listed,
    m: Option<&WorktreeMemo>,
    in_use: bool,
    cfg: &Config,
    paths: &Paths,
    now: u64,
    checked: bool,
) -> Worktree {
    let repo = &l.repo;
    let path = e.path.clone();
    let name = file_name_of(&path);
    let missing = e.prunable;
    let exists = !missing && path.is_dir();
    let agent = is_agent_worktree(&path);
    let bytes = m.map_or(0, |m| m.bytes);
    let cache_bytes = m.map_or(0, |m| m.cache_bytes);
    let dirty_files = m.map_or(0, |m| m.dirty_files);
    let status_error = m.and_then(|m| m.status_error.clone());
    let last_commit_unix = m.map_or(0, |m| m.last_commit_unix);
    let activity_unknown = m.is_some_and(|m| m.activity_unknown);
    let last_activity_unix = m.map_or(0, |m| m.newest.max(m.last_commit_unix).max(m.extra));
    let quiet = now.saturating_sub(last_activity_unix);
    let idle_days = quiet / 86_400;
    let locked = e.locked;
    // Unknown until measured: never "clean".
    let known = status_error.is_none() && (m.is_some() || !exists);
    let merged_by = e.branch.as_deref().and_then(|b| {
        l.merge.check(paths, b, e.head.as_deref()).or_else(|| {
            // Only a clean, unused agent worktree is worth a `gh` call.
            (checked && agent && exists && known && !in_use && !locked && dirty_files == 0)
                .then(|| {
                    crate::merged::pull_request(
                        paths,
                        repo,
                        b,
                        e.head.as_deref(),
                        cfg.worktree_pr_check,
                    )
                })
                .flatten()
        })
    });
    let is_merged = merged_by.is_some();
    let removable =
        (missing && agent) || (exists && known && !in_use && !locked && dirty_files == 0);
    // A clean worktree whose branch is merged has nothing left to lose:
    // offered once it has been quiet for the grace period.
    let merged_clean = merged_by.is_some_and(|by| {
        dirty_files == 0 && !activity_unknown && quiet >= crate::merged::waiver_grace(by, false)
    });
    let candidate = agent && exists && known && !in_use && !locked && !activity_unknown;
    let idle = candidate && (merged_clean || idle_days >= cfg.worktree_idle_days);
    // Nothing to lose: clean, quiet, and every commit already on the remote.
    let pushed_clean = checked
        && candidate
        && !idle
        && dirty_files == 0
        && quiet >= cfg.worktree_pushed_hours.saturating_mul(3600)
        && m.is_some_and(|m| m.pushed);
    let sweepable = agent && !locked && (missing || idle || pushed_clean);
    let verdict = if let (true, Some(err)) = (exists, status_error.as_deref()) {
        format!("could not read git status ({err}); left alone")
    } else if missing && !agent {
        "directory is gone; not an agent worktree, so it is left for you".to_string()
    } else if missing {
        "directory is gone; git marks the entry prunable".to_string()
    } else if !exists {
        "directory is missing but git does not mark it prunable".to_string()
    } else if m.is_none() {
        "not checked yet".to_string()
    } else if in_use {
        "agent or process running here".to_string()
    } else if locked {
        "locked by git".to_string()
    } else if sweepable && dirty_files > 0 {
        format!(
            "idle {idle_days}d with {dirty_files} uncommitted file(s); removal saves a patch first"
        )
    } else if dirty_files > 0 {
        format!("{dirty_files} uncommitted file(s); review before removing")
    } else if let Some(by) = merged_by {
        match by {
            crate::merged::MergedBy::Ancestor => "clean and merged; safe to remove".to_string(),
            by => format!("clean; {}; safe to remove", by.describe()),
        }
    } else if pushed_clean {
        format!(
            "clean, every commit pushed, quiet {}h; safe to remove",
            quiet / 3600
        )
    } else if sweepable {
        format!("idle {idle_days}d; branch is kept on removal")
    } else if activity_unknown && agent {
        "too many files to tell when it was last used; not swept".to_string()
    } else {
        format!("clean; active {idle_days}d ago")
    };
    Worktree {
        name,
        path,
        repo: repo.to_path_buf(),
        repo_name: l.repo_name.clone(),
        branch: e.branch.clone(),
        detached: e.detached,
        agent,
        bytes,
        cache_bytes,
        last_activity_unix,
        last_commit_unix,
        idle_days,
        dirty_files,
        merged: is_merged,
        merged_by,
        pushed: pushed_clean,
        head: e.head.clone(),
        missing,
        locked,
        in_use,
        removable,
        sweepable,
        verdict,
        status_error,
        activity_unknown,
        measured: true,
    }
}

/// Worktrees of one workflow run (`wf_<run>-<n>`) are judged together: none
/// is swept while the run is still going (one of them in use or changed in
/// the last 30 minutes), and once it is finished a clean merged one waits
/// only 30 minutes instead of 6 hours.
fn workflow_runs(rows: &mut [(Worktree, Option<WorktreeMemo>)], now: u64) {
    let mut runs: HashMap<(PathBuf, String), Vec<crate::merged::RunMember>> = HashMap::new();
    for (w, _) in rows.iter() {
        if let Some(run) = crate::merged::workflow_run(&w.name).filter(|_| w.agent && !w.missing) {
            runs.entry((w.repo.clone(), run.to_string()))
                .or_default()
                .push(crate::merged::RunMember {
                    in_use: w.in_use,
                    last_activity_unix: (!w.activity_unknown).then_some(w.last_activity_unix),
                });
        }
    }
    for (w, _) in rows.iter_mut() {
        let Some(run) = crate::merged::workflow_run(&w.name).filter(|_| w.agent && !w.missing)
        else {
            continue;
        };
        let Some(members) = runs.get(&(w.repo.clone(), run.to_string())) else {
            continue;
        };
        match crate::merged::run_live(members, now) {
            Some(why) => {
                if w.sweepable {
                    w.sweepable = false;
                }
                if !w.in_use && w.status_error.is_none() {
                    w.verdict = format!("workflow run {run} is still going ({why}); left alone");
                }
            }
            None => {
                let quiet = now.saturating_sub(w.last_activity_unix);
                if !w.sweepable
                    && w.merged
                    && !w.in_use
                    && !w.locked
                    && !w.activity_unknown
                    && w.status_error.is_none()
                    && w.dirty_files == 0
                    && quiet >= crate::merged::PR_GRACE_SECS
                {
                    w.sweepable = true;
                }
            }
        }
    }
}

/// The index file of the worktree at `path` of `repo`: it changes when
/// something is staged, committed or checked out there.
fn git_index(repo: &Path, path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default();
    // A linked worktree's `.git` is a file naming its directory under the
    // repository's `.git/worktrees`; that directory is named after the
    // worktree's folder unless two share a name.
    let linked = repo.join(".git").join("worktrees").join(name);
    if linked.is_dir() {
        linked.join("index")
    } else {
        path.join(".git").join("index")
    }
}

fn mtime(p: &Path) -> u64 {
    std::fs::symlink_metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Entries [`last_activity_checked`] looks at before giving up.
pub const ACTIVITY_BUDGET: usize = 100_000;

/// Newest file modification under `root`, skipping [`KNOWN_CACHE_DIRS`] and
/// `.git`. Past [`ACTIVITY_BUDGET`] entries it returns what it found so far;
/// use [`last_activity_checked`] where "unknown" must not read as "idle".
pub fn last_activity(root: &Path) -> u64 {
    walk_newest(root, ACTIVITY_BUDGET).0
}

/// Newest file modification under `root`, or `None` when the walk ran out of
/// budget before finishing (the answer would be a guess).
pub fn last_activity_checked(root: &Path) -> Option<u64> {
    last_activity_within(root, ACTIVITY_BUDGET)
}

pub(crate) fn last_activity_within(root: &Path, budget: usize) -> Option<u64> {
    match walk_newest(root, budget) {
        (n, true) => Some(n),
        (_, false) => None,
    }
}

/// (newest mtime, finished within budget)
fn walk_newest(root: &Path, mut budget: usize) -> (u64, bool) {
    let mut newest = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            if budget == 0 {
                return (newest, false);
            }
            budget -= 1;
            let n = e.file_name();
            if n == ".git" || KNOWN_CACHE_DIRS.iter().any(|k| n == *k) {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
            } else {
                newest = newest.max(mtime(&e.path()));
            }
        }
    }
    (newest, true)
}

#[derive(Debug, Clone, Serialize)]
pub struct PruneResult {
    pub key: String,
    pub ok: bool,
    pub freed: u64,
    pub output: String,
    /// Why the prune did not run or did not succeed.
    pub reason: Option<SkipReason>,
}

impl PruneResult {
    fn refused(key: &str, reason: SkipReason, output: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            ok: false,
            freed: 0,
            output: output.into(),
            reason: Some(reason),
        }
    }
}

/// Directories searched for tools after `$PATH`: the platform's package-manager
/// prefixes, then per-user tool directories.
pub fn tool_dirs(paths: &Paths) -> Vec<PathBuf> {
    let home = &paths.home;
    let mut dirs: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "macos") {
        dirs.push("/opt/homebrew/bin".into());
    } else {
        dirs.push("/home/linuxbrew/.linuxbrew/bin".into());
        dirs.push(home.join(".linuxbrew/bin"));
        dirs.push("/snap/bin".into());
    }
    dirs.push("/usr/local/bin".into());
    dirs.push("/usr/bin".into());
    dirs.push("/bin".into());
    for d in [
        ".bun/bin",
        ".cargo/bin",
        ".local/bin",
        "go/bin",
        ".volta/bin",
    ] {
        dirs.push(home.join(d));
    }
    dirs
}

/// An executable named `name` on `$PATH` or in [`tool_dirs`].
pub fn find_bin(paths: &Paths, name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(tool_dirs(paths));
    dirs.into_iter()
        .filter(|d| d.is_absolute())
        .map(|d| d.join(name))
        .find(|p| {
            std::fs::metadata(p)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

/// Run a package manager's own prune command for one cache category. Refused
/// while the tool itself (or, for Go, a build it drives) is running; killed
/// with its whole process group after [`PRUNE_TIMEOUT`].
pub fn prune_cache(paths: &Paths, procs: &dyn ProcessSource, key: &str) -> PruneResult {
    prune_cache_with(paths, procs, key, PRUNE_TIMEOUT)
}

fn prune_cache_with(
    paths: &Paths,
    procs: &dyn ProcessSource,
    key: &str,
    timeout: Duration,
) -> PruneResult {
    let Some(def) = categories_for(paths).into_iter().find(|c| c.key == key) else {
        return PruneResult::refused(key, SkipReason::UnknownTarget, "unknown cache");
    };
    let Some(pr) = def.prune else {
        return PruneResult::refused(
            key,
            SkipReason::NoPruneCommand,
            format!("no safe prune command; {}", def.hint),
        );
    };
    let Some(exe) = find_bin(paths, pr.bin) else {
        return PruneResult::refused(
            key,
            SkipReason::ToolNotFound,
            format!("{} not found", pr.bin),
        );
    };
    let uid = procs.current_uid();
    let me = procs.self_pid();
    if let Some(p) = procs
        .list()
        .into_iter()
        .find(|p| p.uid == Some(uid) && p.pid != me && blocks_prune(p, &pr))
    {
        return PruneResult::refused(
            key,
            SkipReason::Busy,
            format!(
                "{} (pid {}) is running; try again when it finishes",
                p.name, p.pid
            ),
        );
    }
    let before = dir_size(&def.path);
    let mut cmd = Command::new(exe);
    cmd.args(pr.args);
    let mut parts: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    parts.extend(tool_dirs(paths));
    if let Ok(joined) = std::env::join_paths(parts) {
        cmd.env("PATH", joined);
    }
    cmd.env("HOME", &paths.home);
    let out = run_with_timeout(cmd, timeout);
    let after = dir_size(&def.path);
    match out {
        Ok(o) => {
            let mut text = String::from_utf8_lossy(&o.stdout).to_string();
            text.push_str(&o.stderr);
            let lines: Vec<&str> = text.lines().collect();
            let text = lines[lines.len().saturating_sub(6)..].join("\n");
            PruneResult {
                key: key.into(),
                ok: o.success,
                freed: before.saturating_sub(after),
                output: text,
                reason: (!o.success).then_some(SkipReason::CommandFailed),
            }
        }
        Err(GitError::Timeout(_)) => PruneResult {
            key: key.into(),
            ok: false,
            freed: before.saturating_sub(after),
            output: format!("{} ran past {}s and was stopped", pr.bin, timeout.as_secs()),
            reason: Some(SkipReason::TimedOut),
        },
        Err(e) => PruneResult::refused(key, SkipReason::CommandFailed, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Git;

    const DAY: u64 = 86_400;

    fn commit(paths: &Paths, dir: &Path, msg: &str) {
        Git::new(paths, dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["commit", "-q", "--allow-empty", "-m", msg])
            .run()
            .unwrap();
    }

    #[test]
    fn scans_worktrees_without_touching_home() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::under(t.path());
        std::fs::create_dir_all(&paths.home).unwrap();
        std::fs::create_dir_all(t.path().join("code/repo")).unwrap();
        let root = t.path().join("code").canonicalize().unwrap();
        let repo = root.join("repo");
        git(&paths, &repo, &["init", "-q", "-b", "main"]).unwrap();
        commit(&paths, &repo, "init");
        let agent = repo.join(".claude/worktrees/agent-x");
        let human = root.join("human-wt");
        let gone = repo.join(".claude/worktrees/agent-gone");
        for (p, b) in [(&agent, "feat"), (&human, "mine"), (&gone, "g")] {
            git(
                &paths,
                &repo,
                &["worktree", "add", "-q", "-b", b, p.to_str().unwrap()],
            )
            .unwrap();
        }
        std::fs::write(agent.join("new.txt"), "hello").unwrap();
        std::fs::rename(&gone, t.path().join("moved-away")).unwrap();

        let cfg = Config {
            scan_roots: vec![root.clone()],
            worktree_idle_days: 1,
            ..Config::default()
        };
        let later = crate::monitor::now_unix() + 30 * DAY;
        let map = scan(&cfg, &paths, &[], later);
        assert!(map.categories.is_empty(), "home is empty");
        let find = |n: &str| map.worktrees.iter().find(|w| w.name == n).unwrap().clone();
        let a = find("agent-x");
        assert!(a.agent && a.sweepable && a.dirty_files == 1 && !a.removable);
        assert!(a.head.as_deref().map(|h| h.len() == 40).unwrap_or(false));
        let h = find("human-wt");
        assert!(!h.agent && !h.sweepable && h.removable);
        let g = find("agent-gone");
        assert!(g.missing && g.sweepable);

        let busy = scan(&cfg, &paths, std::slice::from_ref(&agent), later);
        let a = busy.worktrees.iter().find(|w| w.name == "agent-x").unwrap();
        assert!(a.in_use && !a.sweepable);

        // C13: a git status that fails is not "clean".
        std::fs::write(repo.join(".git/worktrees/human-wt/index"), b"garbage").unwrap();
        std::fs::write(repo.join(".git/worktrees/agent-x/index"), b"garbage").unwrap();
        let map = scan(&cfg, &paths, &[], later);
        let find = |n: &str| map.worktrees.iter().find(|w| w.name == n).unwrap().clone();
        let h = find("human-wt");
        assert!(h.status_error.is_some(), "{h:?}");
        assert!(!h.removable && !h.sweepable, "{h:?}");
        assert!(
            h.verdict.starts_with("could not read git status"),
            "{}",
            h.verdict
        );
        let a = find("agent-x");
        assert!(a.status_error.is_some() && !a.sweepable && !a.removable);
        let v = serde_json::to_value(&h).unwrap();
        assert!(v["status_error"].is_string());
        assert!(v.get("activity_unknown").is_none());
    }

    /// `MULCHIE_BENCH_ROOT=<folder of repos> cargo test -p mulchie-core --release
    /// --lib diskmap::tests::bench_periodic_scan -- --ignored --nocapture`:
    /// the CPU a first periodic scan costs, then the next ones, each from the
    /// memo saved to disk and read back as after a restart. Read-only.
    #[test]
    #[ignore]
    fn bench_periodic_scan() {
        let Some(root) = std::env::var_os("MULCHIE_BENCH_ROOT").map(PathBuf::from) else {
            return;
        };
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::under(t.path());
        std::fs::create_dir_all(&paths.home).unwrap();
        let cfg = Config {
            scan_roots: vec![root.canonicalize().unwrap()],
            ..Config::default()
        };
        let cpu = || {
            let mut r: libc::rusage = unsafe { std::mem::zeroed() };
            unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut r) };
            let s = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
            s(r.ru_utime) + s(r.ru_stime)
        };
        let mut memo = ScanMemo::default();
        for round in 0..3 {
            let (c, at) = (cpu(), std::time::Instant::now());
            let m = scan_with(
                &cfg,
                &paths,
                &[],
                crate::monitor::now_unix(),
                &mut memo,
                true,
            );
            println!(
                "scan {round}: {:.2}s cpu, {:.2?} wall, {} worktrees, {} remembered",
                cpu() - c,
                at.elapsed(),
                m.worktrees.len(),
                memo.worktrees.len()
            );
            // As a restart does: through the file and back.
            let (c, at) = (cpu(), std::time::Instant::now());
            memo.save(&paths).unwrap();
            memo = ScanMemo::load(&paths, crate::monitor::now_unix());
            let len = std::fs::metadata(paths.config_dir.join("scan-memo.json"))
                .unwrap()
                .len();
            println!(
                "  memo saved and read back: {len} bytes, {:.3}s cpu, {:.2?} wall",
                cpu() - c,
                at.elapsed()
            );
        }
    }

    /// The memo survives a restart: what one engine saved, the next reads
    /// back as it was, and reuses. A file that is not a plain memo of this
    /// format is ignored, and entries from the future are dropped.
    #[test]
    fn a_saved_memo_reads_back_and_bad_ones_are_ignored() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::under(t.path());
        std::fs::create_dir_all(&paths.home).unwrap();
        std::fs::create_dir_all(t.path().join("code/repo")).unwrap();
        let root = t.path().join("code").canonicalize().unwrap();
        let repo = root.join("repo");
        git(&paths, &repo, &["init", "-q", "-b", "main"]).unwrap();
        commit(&paths, &repo, "init");
        let wt = repo.join(".claude/worktrees/agent-x");
        git(
            &paths,
            &repo,
            &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
        )
        .unwrap();
        std::fs::write(wt.join("a.txt"), "small").unwrap();
        let cfg = Config {
            scan_roots: vec![root.clone()],
            ..Config::default()
        };
        let now = crate::monitor::now_unix();
        let mut memo = ScanMemo::default();
        let first = scan_with(&cfg, &paths, &[], now, &mut memo, true);
        assert!(!memo.worktrees.is_empty());
        memo.save(&paths).unwrap();
        let file = paths.config_dir.join("scan-memo.json");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let mut back = ScanMemo::load(&paths, now);
        assert_eq!(back, memo);
        std::fs::write(wt.join("a.txt"), vec![b'x'; 200_000]).unwrap();
        let again = scan_with(&cfg, &paths, &[], now + 60, &mut back, true);
        let bytes = |m: &DiskMap| {
            m.worktrees
                .iter()
                .find(|w| w.name == "agent-x")
                .unwrap()
                .bytes
        };
        assert_eq!(bytes(&again), bytes(&first), "reused after the restart");

        // Measured after "now": the clock moved back, so measure again.
        assert!(ScanMemo::load(&paths, now - 1).worktrees.is_empty());

        let text = std::fs::read_to_string(&file).unwrap();
        for bad in [
            text.replace("\"format\":1", "\"format\":999"),
            "not json".to_string(),
        ] {
            std::fs::write(&file, bad).unwrap();
            assert_eq!(ScanMemo::load(&paths, now), ScanMemo::default());
        }
        std::fs::remove_file(&file).unwrap();
        assert_eq!(ScanMemo::load(&paths, now), ScanMemo::default());
        let elsewhere = t.path().join("elsewhere.json");
        std::fs::write(&elsewhere, &text).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
        assert_eq!(ScanMemo::load(&paths, now), ScanMemo::default());
    }

    /// The periodic scan reuses a worktree's figures only while nothing
    /// about it moved; anything that may have changed is measured again.
    #[test]
    fn a_memo_is_reused_only_for_a_worktree_that_shows_no_change() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::under(t.path());
        std::fs::create_dir_all(&paths.home).unwrap();
        std::fs::create_dir_all(t.path().join("code/repo")).unwrap();
        let root = t.path().join("code").canonicalize().unwrap();
        let repo = root.join("repo");
        git(&paths, &repo, &["init", "-q", "-b", "main"]).unwrap();
        commit(&paths, &repo, "init");
        let wt = repo.join(".claude/worktrees/agent-x");
        git(
            &paths,
            &repo,
            &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
        )
        .unwrap();
        std::fs::create_dir(wt.join("sub")).unwrap();
        std::fs::write(wt.join("sub/a.txt"), "small").unwrap();
        let cfg = Config {
            scan_roots: vec![root.clone()],
            worktree_idle_days: 1,
            ..Config::default()
        };
        let grow = |n: usize| std::fs::write(wt.join("sub/a.txt"), vec![b'x'; n]).unwrap();
        let bytes = |m: &DiskMap| {
            m.worktrees
                .iter()
                .find(|w| w.name == "agent-x")
                .unwrap()
                .bytes
        };
        let now = crate::monitor::now_unix();
        let later = now + 30 * DAY;

        // Changed within a day of the scan: reused for a while only.
        let mut memo = ScanMemo::default();
        let first = scan_with(&cfg, &paths, &[], now, &mut memo, true);
        grow(200_000);
        let second = scan_with(&cfg, &paths, &[], now + 60, &mut memo, true);
        assert_eq!(bytes(&second), bytes(&first));
        let third = scan_with(
            &cfg,
            &paths,
            &[],
            now + BUSY_REMEASURE_SECS,
            &mut memo,
            true,
        );
        assert!(bytes(&third) > bytes(&first) + 150_000);

        // Idle for a month: a change deep inside moves no mark, so the
        // figures are reused, and they keep the time they were measured.
        let mut memo = ScanMemo::default();
        let base = scan_with(&cfg, &paths, &[], later, &mut memo, true);
        assert_eq!(memo.worktrees[&wt].at_unix, later);
        grow(600_000);
        let reused = scan_with(&cfg, &paths, &[], later + 60, &mut memo, true);
        assert_eq!(bytes(&reused), bytes(&base));
        assert_eq!(memo.worktrees[&wt].at_unix, later);
        let w = reused
            .worktrees
            .iter()
            .find(|w| w.name == "agent-x")
            .unwrap();
        assert!(w.sweepable && w.dirty_files == 1 && w.idle_days >= 29);
        // A scan someone asked for measures it.
        assert!(bytes(&scan(&cfg, &paths, &[], later + 60)) > bytes(&base) + 300_000);

        // Something running in it: its figures from the last scan are kept
        // for a while (a busy worktree is never swept), then measured.
        let kept = memo.clone();
        let busy = scan_with(
            &cfg,
            &paths,
            std::slice::from_ref(&wt),
            later + 60,
            &mut memo,
            true,
        );
        assert_eq!(bytes(&busy), bytes(&base));
        let w = busy.worktrees.iter().find(|w| w.name == "agent-x").unwrap();
        assert!(w.in_use && !w.sweepable);
        let busy = scan_with(
            &cfg,
            &paths,
            std::slice::from_ref(&wt),
            later + BUSY_REMEASURE_SECS,
            &mut memo,
            true,
        );
        assert!(bytes(&busy) > bytes(&base) + 300_000);
        assert!(memo.worktrees[&wt].in_use);
        grow(900_000);
        let after = scan_with(
            &cfg,
            &paths,
            &[],
            later + BUSY_REMEASURE_SECS + 60,
            &mut memo,
            true,
        );
        assert_eq!(
            bytes(&after),
            bytes(&busy),
            "measured while busy: reused for a while"
        );
        let after = scan_with(
            &cfg,
            &paths,
            &[],
            later + 2 * BUSY_REMEASURE_SECS,
            &mut memo,
            true,
        );
        assert!(bytes(&after) > bytes(&busy) + 200_000);

        // Too old.
        let mut memo = kept.clone();
        let old = scan_with(&cfg, &paths, &[], later + REMEASURE_SECS, &mut memo, true);
        assert!(bytes(&old) > bytes(&base) + 300_000);

        // A new commit, or a file added at the top: no longer idle, so
        // measured once the shorter window has passed.
        let mut memo = kept.clone();
        commit(&paths, &wt, "more");
        let moved = scan_with(
            &cfg,
            &paths,
            &[],
            later + BUSY_REMEASURE_SECS,
            &mut memo,
            true,
        );
        assert!(bytes(&moved) > bytes(&base) + 300_000);
        let mut memo = ScanMemo::default();
        let base = scan_with(&cfg, &paths, &[], later, &mut memo, true);
        grow(1_500_000);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(wt.join("top.txt"), "new").unwrap();
        let top = scan_with(&cfg, &paths, &[], later + 60, &mut memo, true);
        assert_eq!(bytes(&top), bytes(&base));
        let top = scan_with(
            &cfg,
            &paths,
            &[],
            later + BUSY_REMEASURE_SECS,
            &mut memo,
            true,
        );
        assert!(bytes(&top) > bytes(&base) + 300_000);
    }

    /// C12: a walk that runs out of budget is unknown, not "idle"; caches are
    /// not walked.
    #[test]
    fn activity_walk_reports_unknown_past_its_budget() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        for i in 0..10 {
            std::fs::write(d.join(format!("f{i}")), "x").unwrap();
        }
        assert!(last_activity_within(d, 5).is_none());
        assert!(last_activity_within(d, 100).is_some());
        // Thousands of entries inside a cache directory cost nothing.
        let nm = d.join("node_modules/pkg");
        std::fs::create_dir_all(&nm).unwrap();
        for i in 0..50 {
            std::fs::write(nm.join(format!("m{i}")), "x").unwrap();
        }
        assert!(last_activity_within(d, 20).is_some());
    }

    /// The first scan on a machine full of agents took minutes before
    /// anything showed, and the sweep had nothing to plan. Now the list of
    /// worktrees comes first (never sweepable until judged), and verdicts
    /// before sizes; `node_modules` counts in the size, apart as cache.
    #[test]
    fn a_scan_hands_out_partial_maps_before_it_ends() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::under(t.path());
        std::fs::create_dir_all(&paths.home).unwrap();
        std::fs::create_dir_all(t.path().join("code/repo")).unwrap();
        let root = t.path().join("code").canonicalize().unwrap();
        let repo = root.join("repo");
        git(&paths, &repo, &["init", "-q", "-b", "main"]).unwrap();
        std::fs::write(repo.join(".gitignore"), "node_modules/\n").unwrap();
        git(&paths, &repo, &["add", "-A"]).unwrap();
        commit(&paths, &repo, "init");
        let mut wts = Vec::new();
        for n in ["agent-a", "agent-b", "agent-c"] {
            let p = repo.join(".claude/worktrees").join(n);
            git(
                &paths,
                &repo,
                &["worktree", "add", "-q", "-b", n, p.to_str().unwrap()],
            )
            .unwrap();
            std::fs::create_dir_all(p.join("node_modules/pkg")).unwrap();
            std::fs::write(p.join("node_modules/pkg/index.js"), vec![7u8; 100_000]).unwrap();
            wts.push(p);
        }
        let cfg = Config {
            scan_roots: vec![root.clone()],
            worktree_idle_days: 1,
            worktree_pr_check: false,
            ..Config::default()
        };
        let later = crate::monitor::now_unix() + 30 * DAY;
        let seen: Mutex<Vec<DiskMap>> = Mutex::new(Vec::new());
        let mut memo = ScanMemo::default();
        let map = scan_progress(&cfg, &paths, &[], later, &mut memo, true, &|m| {
            seen.lock().unwrap().push(m.clone())
        });
        let seen = seen.into_inner().unwrap();
        assert!(seen.len() >= 3, "list, judged, done: {}", seen.len());
        let first = &seen[0];
        assert!(!first.complete && first.worktrees.len() == 3);
        assert!(first
            .worktrees
            .iter()
            .all(|w| !w.measured && !w.sweepable && w.verdict.starts_with("not checked")));
        // After judging, before sizing: every verdict is known.
        let judged = &seen[seen.len() - 2];
        assert!(!judged.complete);
        assert!(
            judged.worktrees.iter().all(|w| w.measured && w.sweepable),
            "{judged:?}"
        );
        assert!(map.complete && seen.last().unwrap().complete);
        for w in &map.worktrees {
            assert!(w.sweepable && w.measured, "{w:?}");
            assert!(w.cache_bytes >= 100_000 && w.bytes > w.cache_bytes, "{w:?}");
        }
        // The next scan starts from what this one left: no worktree is
        // shown unknown even in its first partial map.
        let seen2: Mutex<Vec<DiskMap>> = Mutex::new(Vec::new());
        scan_progress(&cfg, &paths, &[], later + 60, &mut memo, true, &|m| {
            seen2.lock().unwrap().push(m.clone())
        });
        let first2 = &seen2.into_inner().unwrap()[0];
        assert!(
            first2.worktrees.iter().all(|w| w.cache_bytes >= 100_000),
            "{first2:?}"
        );
    }

    fn proc(name: &str, cmd: &[&str]) -> crate::process::ProcFacts {
        crate::process::ProcFacts {
            pid: 42,
            ppid: 1,
            uid: Some(501),
            name: name.into(),
            exe: None,
            cmd: cmd.iter().map(|s| s.to_string()).collect(),
            cwd: None,
            start_time: 1,
        }
    }

    fn prune_of(key: &str) -> Prune {
        let paths = Paths::under(Path::new("/t"));
        categories_for_os(&paths, true)
            .into_iter()
            .find(|c| c.key == key)
            .and_then(|c| c.prune)
            .unwrap()
    }

    /// Some `bun` or `pnpm` always runs on a machine full of agents, so a
    /// prune refused while any of them ran never ran. Only an install (or
    /// another subcommand that writes the cache) holds it back now.
    #[test]
    fn only_a_process_writing_the_cache_holds_a_prune_back() {
        let bun = prune_of("bun");
        assert!(!blocks_prune(&proc("bun", &["bun", "run", "dev"]), &bun));
        assert!(!blocks_prune(
            &proc("bun", &["bun", "--bun", "next", "dev"]),
            &bun
        ));
        assert!(blocks_prune(&proc("bun", &["bun", "install"]), &bun));
        assert!(blocks_prune(
            &proc("bun", &["/opt/bun", "--silent", "add", "x"]),
            &bun
        ));
        assert!(blocks_prune(&proc("bunx", &["bunx", "prettier"]), &bun));
        // A command line that cannot be read counts as writing.
        assert!(blocks_prune(&proc("bun", &[]), &bun));
        let pnpm = prune_of("pnpm");
        assert!(!blocks_prune(&proc("pnpm", &["pnpm", "dev"]), &pnpm));
        assert!(!blocks_prune(
            &proc("node", &["node", "/x/pnpm.cjs", "run", "build"]),
            &pnpm
        ));
        assert!(blocks_prune(
            &proc("pnpm", &["pnpm", "i", "--frozen-lockfile"]),
            &pnpm
        ));
        let npm = prune_of("npm");
        assert!(!blocks_prune(&proc("npm", &["npm", "run", "dev"]), &npm));
        assert!(blocks_prune(&proc("npm", &["npm", "ci"]), &npm));
        // Others keep the old rule: any process of the tool.
        assert!(blocks_prune(
            &proc("uv", &["uv", "run", "x"]),
            &prune_of("uv")
        ));
        // Tart: running a VM is fine, pulling an image is not.
        let tart = prune_of("tart");
        assert!(!blocks_prune(&proc("tart", &["tart", "run", "vm"]), &tart));
        assert!(blocks_prune(&proc("tart", &["tart", "pull", "img"]), &tart));
    }

    #[test]
    fn tart_prunes_its_cache_and_never_a_vm() {
        let tart = prune_of("tart");
        assert_eq!(tart.bin, "tart");
        assert!(tart.args.contains(&"--entries=caches"), "{:?}", tart.args);
        assert!(!tart.args.iter().any(|a| a.contains("vms")));
        let paths = Paths::under(Path::new("/t"));
        let vms = categories_for_os(&paths, true)
            .into_iter()
            .find(|c| c.key == "tart_vms")
            .unwrap();
        assert!(vms.prune.is_none());
    }

    #[test]
    fn home_folders_say_what_they_are() {
        assert!(describe_home(".tart").1.contains("only you delete"));
        assert!(describe_home(".gemini").0.contains("worktrees"));
        assert!(describe_home("Documents").1.contains("never deletes"));
        assert!(describe_home(".somedb").1.contains("check"));
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::under(t.path());
        std::fs::create_dir_all(paths.home.join(".tart/cache")).unwrap();
        std::fs::create_dir_all(paths.home.join("Developer")).unwrap();
        std::os::unix::fs::symlink(paths.home.join("Developer"), paths.home.join("dev")).unwrap();
        std::fs::write(paths.home.join(".zshrc"), "").unwrap();
        let v = home_folders(&paths);
        assert_eq!(
            v,
            vec![paths.home.join(".tart"), paths.home.join("Developer")]
        );
    }
}
