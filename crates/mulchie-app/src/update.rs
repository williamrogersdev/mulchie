//! In-app updates through `tauri-plugin-updater`.
//!
//! The plugin is registered only when `plugins.updater.pubkey` in
//! `tauri.conf.json` is set (`scripts/release-setup.sh` writes it). Without a
//! key the app builds and runs normally and "Check for Updates…" says that
//! updates are not configured in this build.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_updater::UpdaterExt;

pub const RELEASES: &str = "https://github.com/williamrogersdev/mulchie/releases";

/// The updater public key from the `plugins` section of the Tauri config, if
/// one is set.
pub fn pubkey(plugins: &HashMap<String, serde_json::Value>) -> Option<String> {
    plugins
        .get("updater")?
        .get("pubkey")?
        .as_str()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(String::from)
}

/// How often the app looks for a newer version of itself by itself.
const BACKGROUND_EVERY: std::time::Duration = std::time::Duration::from_secs(6 * 3600);
/// The first look waits this long after launch.
const BACKGROUND_FIRST: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether this build can update itself, whether a check is running, and
/// the newer version the last background check found.
pub struct Updates {
    configured: bool,
    busy: AtomicBool,
    available: std::sync::Mutex<Option<String>>,
}

impl Updates {
    pub fn from_plugins(plugins: &HashMap<String, serde_json::Value>) -> Self {
        Self {
            configured: pubkey(plugins).is_some(),
            busy: AtomicBool::new(false),
            available: std::sync::Mutex::new(None),
        }
    }

    /// The newer version the updater found, if any.
    pub fn available(&self) -> Option<String> {
        self.available
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_available(&self, v: Option<String>) {
        *self.available.lock().unwrap_or_else(|e| e.into_inner()) = v;
    }

    pub fn configured(&self) -> bool {
        self.configured
    }
}

fn tell(app: &AppHandle, title: &str, msg: String, kind: MessageDialogKind) {
    app.dialog()
        .message(msg)
        .title(title)
        .kind(kind)
        .show(|_| {});
}

async fn ask(app: &AppHandle, title: String, msg: String, yes: &str, no: &str) -> bool {
    let d = app
        .dialog()
        .message(msg)
        .title(title)
        .buttons(MessageDialogButtons::OkCancelCustom(yes.into(), no.into()));
    tauri::async_runtime::spawn_blocking(move || d.blocking_show())
        .await
        .unwrap_or(false)
}

/// What the window shows about updates: this version, a newer one if one is
/// known, and whether this build can install it itself. A build without the
/// updater takes the newer version from the engine's own update check
/// (`engine_report` is the `report` of `GET /v1/updates`).
pub fn status(app: &AppHandle, engine_report: Option<&serde_json::Value>) -> serde_json::Value {
    let updates = app.state::<Updates>();
    let from_engine = || {
        let m = engine_report?.get("mulchie")?;
        (m.get("outdated")?.as_bool()?)
            .then(|| m.get("latest")?.as_str().map(String::from))
            .flatten()
    };
    let available = if updates.configured {
        updates.available().or_else(from_engine)
    } else {
        from_engine()
    };
    serde_json::json!({
        "current": app.package_info().version.to_string(),
        "available": available,
        "can_install": updates.configured,
    })
}

async fn find(app: &AppHandle) -> Result<Option<tauri_plugin_updater::Update>, String> {
    // `releases/latest` skips pre-releases, so ask which release carries the
    // manifest this build may install (see `app_manifest_url`).
    let current = app.package_info().version.to_string();
    let manifest = tauri::async_runtime::spawn_blocking(move || {
        let http = mulchie_core::updates::default_http();
        mulchie_core::updates::app_manifest_url(http.as_ref(), &current)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("Could not reach GitHub to list Mulchie releases ({e})."))?;
    let Some(manifest) = manifest else {
        return Ok(None);
    };
    let url = tauri::Url::parse(&manifest).map_err(|e| e.to_string())?;
    app.updater_builder()
        .endpoints(vec![url])
        .map_err(|e| e.to_string())?
        .build()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| format!("The update manifest at {manifest} could not be read ({e})."))
}

/// Look for a newer version now and then, without asking anything: the
/// window shows an update button when one is found. Only in a build that
/// can update itself.
pub fn watch(app: AppHandle) {
    if !app.state::<Updates>().configured {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("mulchie-update-watch".into())
        .spawn(move || {
            std::thread::sleep(BACKGROUND_FIRST);
            loop {
                if let Ok(found) = tauri::async_runtime::block_on(find(&app)) {
                    app.state::<Updates>()
                        .set_available(found.map(|u| u.version));
                }
                std::thread::sleep(BACKGROUND_EVERY);
            }
        });
}

fn open_releases() {
    let _ = std::process::Command::new(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    })
    .arg(RELEASES)
    .spawn();
}

/// How many changes the update dialog lists before pointing at the releases
/// page.
const NOTES_SHOWN: usize = 3;
/// The longest a listed change may be, in characters.
const NOTE_CHARS: usize = 90;

/// Turns a release's Markdown notes into a few lines of plain text for the
/// update dialog. A native dialog shows Markdown as raw text and has no scroll
/// limit, so the full changelog made a window taller than the screen. This
/// keeps the first sentence of the first few changes, without Markdown, and
/// says how many more there are and where to read them.
fn summarize_notes(body: &str) -> String {
    // Each list item, with any wrapped lines joined onto it.
    let mut items: Vec<String> = Vec::new();
    let mut in_item = false;
    for line in body.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            items.push(rest.trim().to_string());
            in_item = true;
        } else if t.is_empty() || t.starts_with('#') {
            in_item = false;
        } else if in_item {
            if let Some(last) = items.last_mut() {
                last.push(' ');
                last.push_str(t);
            }
        }
    }
    if items.is_empty() {
        // No list: the first paragraph that is not a heading.
        let para: Vec<&str> = body
            .split("\n\n")
            .map(str::trim)
            .filter(|p| !p.is_empty() && !p.starts_with('#'))
            .take(1)
            .collect();
        return para.first().map(|p| shorten(&plain(p))).unwrap_or_default();
    }
    let mut out: Vec<String> = items
        .iter()
        .take(NOTES_SHOWN)
        .map(|i| format!("• {}", shorten(&plain(i))))
        .collect();
    let more = items.len().saturating_sub(NOTES_SHOWN);
    if more > 0 {
        out.push(format!(
            "…and {more} more change{}. Full notes: {RELEASES}",
            if more == 1 { "" } else { "s" }
        ));
    }
    out.join("\n")
}

/// Markdown inline marks taken out: code spans, bold and italics, and links
/// reduced to their text.
fn plain(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '`' | '*' => {}
            '_' if out.is_empty()
                || out.ends_with(' ')
                || chars.peek().is_none_or(|n| *n == ' ') => {}
            '[' => {
                // [text](url) -> text
                let text: String = chars.by_ref().take_while(|&c| c != ']').collect();
                if chars.peek() == Some(&'(') {
                    chars.by_ref().take_while(|&c| c != ')').for_each(drop);
                }
                out.push_str(&text);
            }
            _ => out.push(c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first sentence, cut at a word to at most `NOTE_CHARS` characters.
fn shorten(s: &str) -> String {
    let first = match s.find(". ").or_else(|| s.find(": ")) {
        Some(i) if s[..i].chars().count() >= 20 => &s[..i],
        _ => s,
    };
    let first = first.trim_end_matches(['.', ':', ';', ',']);
    if first.chars().count() <= NOTE_CHARS {
        return first.to_string();
    }
    let cut: String = first.chars().take(NOTE_CHARS).collect();
    let cut = match cut.rfind(' ') {
        Some(i) if i > NOTE_CHARS / 2 => &cut[..i],
        _ => &cut,
    };
    format!("{}…", cut.trim_end_matches([',', ';', ':', '(', ' ']))
}

/// "Check for Updates…" from the app menu, the tray menu or the window's
/// update button. One check at a time.
pub fn check(app: AppHandle, engine_report: Option<serde_json::Value>) {
    let updates = app.state::<Updates>();
    if !updates.configured {
        // This build cannot install anything. Say what the engine's own
        // check knows and offer the download page.
        let st = status(&app, engine_report.as_ref());
        let current = st["current"].as_str().unwrap_or("?").to_string();
        let (title, msg) = match st["available"].as_str() {
            Some(v) => (
                format!("Mulchie {v} is available"),
                format!("You have {current}. This build of Mulchie cannot install updates itself.\n\nWith Homebrew: brew upgrade --cask mulchie\nOr download it from the releases page."),
            ),
            None => (
                "This build cannot update itself".to_string(),
                format!("You have Mulchie {current}. This build has no update key, so it cannot check for or install updates itself.\n\nNew versions are on the releases page."),
            ),
        };
        tauri::async_runtime::spawn(async move {
            if ask(&app, title, msg, "Open Releases Page", "Close").await {
                open_releases();
            }
        });
        return;
    }
    if updates.busy.swap(true, Ordering::SeqCst) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        run(&app).await;
        app.state::<Updates>().busy.store(false, Ordering::SeqCst);
    });
}

async fn run(app: &AppHandle) {
    let current = app.package_info().version.to_string();
    let found = find(app).await;
    if let Ok(f) = &found {
        app.state::<Updates>()
            .set_available(f.as_ref().map(|u| u.version.clone()));
    }
    let update = match found {
        Ok(Some(u)) => u,
        Ok(None) => {
            return tell(
                app,
                "Mulchie is up to date",
                format!("Version {current} is the newest version."),
                MessageDialogKind::Info,
            )
        }
        Err(e) => {
            return tell(
                app,
                "Could not check for updates",
                format!("{e}\n\nYou can download new versions from {RELEASES}."),
                MessageDialogKind::Warning,
            )
        }
    };
    let notes = update
        .body
        .as_deref()
        .map(summarize_notes)
        .filter(|n| !n.is_empty())
        .map(|n| format!("\n\n{n}"))
        .unwrap_or_default();
    let go = ask(
        app,
        format!("Mulchie {} is available", update.version),
        format!(
            "You have {current}. Install {} and relaunch Mulchie?{notes}",
            update.version
        ),
        "Install and Relaunch",
        "Later",
    )
    .await;
    if !go {
        return;
    }
    match update.download_and_install(|_, _| {}, || {}).await {
        Ok(()) => {
            if let Some(b) = app.try_state::<std::sync::Arc<crate::backend::Backend>>() {
                b.shutdown();
            }
            app.restart();
        }
        Err(e) => tell(
            app,
            "The update was not installed",
            format!("{e}\n\nMulchie {current} keeps running. You can download the new version from {RELEASES}."),
            MessageDialogKind::Error,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTES: &str = "### Added\n\n- `disk_bound_load`: a load far above the cores while the CPU has room (load 87 on 16 cores at 74% CPU, say) is now reported as a disk queue. Before, it said overloaded.\n- `spotlight_indexing`: Spotlight is busy.\n- Sweeps take a clean, unused agent worktree whose pull request was merged.\n- `POST /v1/process/plan` takes `pids`.\n\n### Fixed\n\n- The first disk scan could run for hours.\n";

    #[test]
    fn summary_lists_three_changes_without_markdown() {
        let s = summarize_notes(NOTES);
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines.len(), 4, "{s}");
        assert!(lines[0].starts_with("• disk_bound_load"), "{s}");
        assert!(lines[1].starts_with("• spotlight_indexing"), "{s}");
        assert!(lines[3].starts_with("…and 2 more changes."), "{s}");
        assert!(lines[3].contains(RELEASES));
        assert!(!s.contains('`') && !s.contains('#'), "{s}");
        for l in &lines[..3] {
            assert!(l.chars().count() <= NOTE_CHARS + 3, "{l}");
        }
    }

    #[test]
    fn summary_keeps_short_notes_whole() {
        assert_eq!(summarize_notes("- Fixed a crash.\n"), "• Fixed a crash");
        assert_eq!(summarize_notes("  \n"), "");
        assert_eq!(
            summarize_notes("## 0.4.1\n\nA small fix for [the tray](https://x.y)."),
            "A small fix for the tray"
        );
    }

    #[test]
    fn summary_joins_wrapped_items() {
        let s = summarize_notes("- First line of a change\n  that wraps onto two lines.\n");
        assert_eq!(s, "• First line of a change that wraps onto two lines");
    }

    #[test]
    fn plain_keeps_snake_case() {
        assert_eq!(
            plain("`fsmonitor_sprawl` and **bold** _it_"),
            "fsmonitor_sprawl and bold it"
        );
    }
}
