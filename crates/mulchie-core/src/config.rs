use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

pub use crate::paths::{config_dir, home_dir};
use crate::paths::{random_hex, Paths};

/// The config schema version this build writes. A file with a higher version
/// was written by a newer Mulchie and is refused rather than misread.
pub const CONFIG_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    /// Empty means "the default roots under the home directory".
    pub scan_roots: Vec<PathBuf>,
    pub stale_hours: u64,
    pub low_disk_gb: u64,
    pub auto_reclaim: bool,
    pub auto_reclaim_target_gb: u64,
    pub include_node_modules: bool,
    pub include_xcode: bool,
    pub throttle_builds: bool,
    pub throttle_mem_free_pct: f32,
    pub throttle_cpu_pct: f32,
    pub build_nice: i32,
    pub scan_interval_mins: u64,
    pub api_port: u16,
    pub max_heavy_jobs: usize,
    /// The build queue holds new slots while the 1-minute load average is
    /// above this many times the core count (each waiter at most
    /// `QUEUE_LOAD_HOLD_MAX_SECS`). 0 turns it off.
    pub queue_hold_load_per_core: f32,
    pub worktree_idle_days: u64,
    pub worktree_target_stale_hours: u64,
    /// An agent worktree with nothing to lose (clean, HEAD on a remote
    /// branch, no process or Claude Code session in it) is swept after this
    /// many quiet hours instead of `worktree_idle_days`.
    pub worktree_pushed_hours: u64,
    pub auto_sweep_worktrees: bool,
    /// Ask `gh` (the user's own login) for the pull request of each clean,
    /// unused agent worktree's branch on a github.com repository: one merged
    /// or closed at the worktree's HEAD waives the idle window after 30
    /// minutes. Off: no `gh` calls.
    pub worktree_pr_check: bool,
    pub alert_below_gb: u64,
    /// Gitignored files in a worktree (other than known caches) are archived
    /// before removal. Above this size the worktree is skipped instead.
    pub backup_ignored_max_mb: u64,
    /// What `watch` looks for and how loudly (see [`WatchConfig`]).
    pub watch: WatchConfig,
    /// Agent executables recognised as session roots beyond the built-in list.
    pub agents: AgentsConfig,
    /// Session tracking and the per-session activity record.
    pub sessions: SessionsConfig,
    /// Per-session budgets. Empty: report only.
    pub limits: LimitsConfig,
    /// What happens when the whole machine runs low on memory.
    pub memory_guard: MemoryGuardConfig,
    /// What happens when a command keeps starting itself.
    pub runaway: RunawayConfig,
    /// Guard rules applied to shell commands sent through `POST /v1/hook`.
    pub guard: GuardConfig,
    /// Update and advisory checks.
    pub updates: UpdatesConfig,
    /// Build timings, commit attribution and `build_slower` findings.
    pub perf: PerfConfig,
    /// Read-only links to hosting and monitoring tools (Vercel, Sentry,
    /// PostHog) and `production_slower` findings. Off by default.
    pub integrations: IntegrationsConfig,
    /// The local OpenTelemetry trace receiver and its `endpoint_slower` and
    /// `endpoint_errors` findings. Off by default.
    pub otel: OtelConfig,
    /// Where issue events are posted ([`crate::webhook`]). Off while
    /// `url` is empty, the default.
    pub webhook: WebhookConfig,
}

/// A finding id kept quiet until `until_unix` (`None`: until undismissed).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Dismissal {
    pub id: String,
    #[serde(default)]
    pub until_unix: Option<u64>,
}

/// Settings for the read-only detectors in [`crate::watch`]. Detectors only
/// report; nothing here makes Mulchie act.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WatchConfig {
    pub enabled: bool,
    /// Seconds between runs on the scan loop.
    pub interval_secs: u64,
    /// An agent or build process older than this, idle over the history
    /// window, is reported as stale.
    pub stale_process_hours: u64,
    /// "Idle" for the stale check: average CPU below this percent of one core.
    pub stale_idle_cpu_pct: f32,
    /// A process stopped (SIGSTOP) longer than this is reported.
    pub stopped_hours: u64,
    /// The window for runaway CPU and growing memory.
    pub runaway_minutes: u64,
    /// Average CPU (percent of one core) over the window to count as runaway.
    pub runaway_cpu_pct: f32,
    /// Memory growth over the window to report.
    pub memory_growth_mb: u64,
    /// Look for listening sockets (one bounded `lsof` or `/proc/net` read per run).
    pub check_listeners: bool,
    /// macOS code signatures and quarantine flags of running executables.
    pub check_signatures: bool,
    /// Executables never reported (exact paths).
    pub allow_exes: Vec<PathBuf>,
    /// Finding ids never reported.
    pub allow_ids: Vec<String>,
    /// Findings kept quiet for a while (`POST /v1/findings/dismiss`).
    pub dismissed: Vec<Dismissal>,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 60,
            stale_process_hours: 72,
            stale_idle_cpu_pct: 1.0,
            stopped_hours: 6,
            runaway_minutes: 30,
            runaway_cpu_pct: 90.0,
            memory_growth_mb: 1024,
            check_listeners: true,
            check_signatures: true,
            allow_exes: Vec::new(),
            allow_ids: Vec::new(),
            dismissed: Vec::new(),
        }
    }
}

impl WatchConfig {
    pub fn validate(&self, e: &mut Vec<String>) {
        if !(10..=3600).contains(&self.interval_secs) {
            e.push("watch.interval_secs must be between 10 and 3600".into());
        }
        if !(1..=8760).contains(&self.stale_process_hours) {
            e.push("watch.stale_process_hours must be between 1 and 8760".into());
        }
        if !(0.0..=100.0).contains(&self.stale_idle_cpu_pct) {
            e.push("watch.stale_idle_cpu_pct must be between 0 and 100".into());
        }
        if !(1..=8760).contains(&self.stopped_hours) {
            e.push("watch.stopped_hours must be between 1 and 8760".into());
        }
        if !(5..=120).contains(&self.runaway_minutes) {
            e.push("watch.runaway_minutes must be between 5 and 120".into());
        }
        if !(1.0..=10_000.0).contains(&self.runaway_cpu_pct) {
            e.push("watch.runaway_cpu_pct must be between 1 and 10000".into());
        }
        if !(16..=1_048_576).contains(&self.memory_growth_mb) {
            e.push("watch.memory_growth_mb must be between 16 and 1048576".into());
        }
        if let Some(p) = self.allow_exes.iter().find(|p| !p.is_absolute()) {
            e.push(format!(
                "watch.allow_exes entry {} is not absolute",
                p.display()
            ));
        }
        if self.allow_ids.len() + self.dismissed.len() > 10_000 {
            e.push("watch.allow_ids and watch.dismissed hold at most 10000 ids".into());
        }
        if self
            .allow_ids
            .iter()
            .chain(self.dismissed.iter().map(|d| &d.id))
            .any(|i| i.is_empty() || i.len() > 512)
        {
            e.push("finding ids must be 1 to 512 characters".into());
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            scan_roots: Vec::new(),
            stale_hours: 24,
            low_disk_gb: 25,
            auto_reclaim: false,
            auto_reclaim_target_gb: 60,
            include_node_modules: false,
            include_xcode: cfg!(target_os = "macos"),
            throttle_builds: true,
            throttle_mem_free_pct: 8.0,
            throttle_cpu_pct: 92.0,
            build_nice: 10,
            scan_interval_mins: 30,
            api_port: 47474,
            max_heavy_jobs: 0,
            queue_hold_load_per_core: 4.0,
            worktree_idle_days: 10,
            worktree_target_stale_hours: 48,
            worktree_pushed_hours: 36,
            auto_sweep_worktrees: false,
            worktree_pr_check: true,
            alert_below_gb: 50,
            backup_ignored_max_mb: 200,
            watch: WatchConfig::default(),
            agents: AgentsConfig::default(),
            sessions: SessionsConfig::default(),
            limits: LimitsConfig::default(),
            memory_guard: MemoryGuardConfig::default(),
            runaway: RunawayConfig::default(),
            guard: GuardConfig::default(),
            updates: UpdatesConfig::default(),
            perf: PerfConfig::default(),
            integrations: IntegrationsConfig::default(),
            otel: OtelConfig::default(),
            webhook: WebhookConfig::default(),
        }
    }
}

// ------------------------------------------------------------ agents

/// Extra agent executables (see [`crate::session`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct AgentsConfig {
    /// Executable file names (no `/`) that start a session, matched like the
    /// built-in list: the process name, the executable's file name, `argv[0]`,
    /// or the script an interpreter runs.
    pub extra: Vec<String>,
}

impl AgentsConfig {
    pub fn validate(&self, e: &mut Vec<String>) {
        if self.extra.len() > 64 {
            e.push("agents.extra holds at most 64 names".into());
        }
        if self
            .extra
            .iter()
            .any(|n| n.is_empty() || n.len() > 64 || n.contains('/') || n.trim() != n)
        {
            e.push(
                "agents.extra names must be 1 to 64 characters, without '/' or surrounding spaces"
                    .into(),
            );
        }
    }
}

// ---------------------------------------------------------- sessions

/// Session tracking and the activity record (`<config dir>/sessions/`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SessionsConfig {
    /// Track sessions at all. Off: no sessions, records, limits or hook mapping.
    pub enabled: bool,
    /// Records of ended sessions are deleted after this many days.
    pub retain_days: u64,
    /// One session's record stops growing at this size (a `truncated` marker
    /// is written).
    pub max_record_mb: u64,
    /// ... or at this many events.
    pub max_events: u64,
    /// All records together; the oldest ended sessions' records go first.
    pub max_total_mb: u64,
    /// Process-start events written per session per minute; the rest are
    /// summed up in one `processes_coalesced` event.
    pub process_events_per_minute: u64,
}

impl Default for SessionsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            retain_days: 14,
            max_record_mb: 4,
            max_events: 20_000,
            max_total_mb: 200,
            process_events_per_minute: 60,
        }
    }
}

impl SessionsConfig {
    pub fn validate(&self, e: &mut Vec<String>) {
        if !(1..=365).contains(&self.retain_days) {
            e.push("sessions.retain_days must be between 1 and 365".into());
        }
        if !(1..=100).contains(&self.max_record_mb) {
            e.push("sessions.max_record_mb must be between 1 and 100".into());
        }
        if !(100..=1_000_000).contains(&self.max_events) {
            e.push("sessions.max_events must be between 100 and 1000000".into());
        }
        if !(10..=10_000).contains(&self.max_total_mb) {
            e.push("sessions.max_total_mb must be between 10 and 10000".into());
        }
        if !(1..=10_000).contains(&self.process_events_per_minute) {
            e.push("sessions.process_events_per_minute must be between 1 and 10000".into());
        }
    }
}

// ------------------------------------------------------------ limits

/// What happens when a session stays over a cap for `sustain_secs`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum LimitAction {
    /// A finding and a notification; nothing is signalled.
    #[default]
    Notify,
    /// Lower the priority of the session's processes until it is back under.
    Deprioritize,
    /// SIGSTOP the session's descendants; SIGCONT after `resume_after_secs`.
    Pause,
    /// SIGTERM the session's descendants, SIGKILL after `stop_grace_secs`.
    Stop,
}

/// One cap.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Cap {
    /// The ceiling, in the cap's unit (cores, MB, processes, MB per hour, hours).
    pub max: f64,
    /// How long the session must stay above `max` before the action runs.
    #[serde(default = "default_sustain")]
    pub sustain_secs: u64,
    #[serde(default)]
    pub action: LimitAction,
}

fn default_sustain() -> u64 {
    60
}

/// A budget: any subset of the caps, plus how pausing and stopping behave.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Budget {
    pub cpu_cores: Option<Cap>,
    pub memory_mb: Option<Cap>,
    pub processes: Option<Cap>,
    pub write_mb_per_hour: Option<Cap>,
    pub runtime_hours: Option<Cap>,
    /// Processes paused by a `pause` cap are resumed after this long.
    pub resume_after_secs: u64,
    /// Let `pause` and `stop` reach the agent's own root process too.
    pub include_agent: bool,
    /// Between SIGTERM and SIGKILL for a `stop` cap.
    pub stop_grace_secs: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            cpu_cores: None,
            memory_mb: None,
            processes: None,
            write_mb_per_hour: None,
            runtime_hours: None,
            resume_after_secs: 300,
            include_agent: false,
            stop_grace_secs: 10,
        }
    }
}

impl Budget {
    /// `(name, cap)` for every cap that is set.
    pub fn caps(&self) -> Vec<(&'static str, Cap)> {
        [
            ("cpu_cores", self.cpu_cores),
            ("memory_mb", self.memory_mb),
            ("processes", self.processes),
            ("write_mb_per_hour", self.write_mb_per_hour),
            ("runtime_hours", self.runtime_hours),
        ]
        .into_iter()
        .filter_map(|(n, c)| c.map(|c| (n, c)))
        .collect()
    }

    fn validate(&self, at: &str, e: &mut Vec<String>) {
        for (name, c) in self.caps() {
            if !c.max.is_finite() || c.max <= 0.0 || c.max > 1e9 {
                e.push(format!("{at}.{name}.max must be a positive number"));
            }
            if c.sustain_secs > 86_400 {
                e.push(format!(
                    "{at}.{name}.sustain_secs must be between 0 and 86400"
                ));
            }
        }
        if !(10..=86_400).contains(&self.resume_after_secs) {
            e.push(format!(
                "{at}.resume_after_secs must be between 10 and 86400"
            ));
        }
        if !(1..=300).contains(&self.stop_grace_secs) {
            e.push(format!("{at}.stop_grace_secs must be between 1 and 300"));
        }
    }
}

/// A budget for every session whose workspace is at or under `path`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkspaceBudget {
    pub path: PathBuf,
    pub budget: Budget,
}

/// `limits`: a default budget and per-workspace overrides. The override with
/// the longest matching path replaces the default whole (caps are not merged).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LimitsConfig {
    pub default: Option<Budget>,
    pub workspaces: Vec<WorkspaceBudget>,
    /// With or without budgets: a session using at least this share of the
    /// machine's CPU or memory while health is strained or critical, for
    /// `hog_sustain_secs`, becomes a `session_hog` finding (report only).
    pub hog_share_pct: f32,
    pub hog_sustain_secs: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            default: None,
            workspaces: Vec::new(),
            hog_share_pct: 50.0,
            hog_sustain_secs: 120,
        }
    }
}

impl LimitsConfig {
    /// The budget for a session working in `workspace`, if any.
    pub fn budget_for(&self, workspace: Option<&Path>) -> Option<&Budget> {
        let over = workspace.and_then(|w| {
            self.workspaces
                .iter()
                .filter(|o| w.starts_with(&o.path))
                .max_by_key(|o| o.path.components().count())
        });
        over.map(|o| &o.budget).or(self.default.as_ref())
    }

    /// No budget anywhere: Mulchie only reports.
    pub fn report_only(&self) -> bool {
        self.default.is_none() && self.workspaces.is_empty()
    }

    pub fn validate(&self, e: &mut Vec<String>) {
        if let Some(b) = &self.default {
            b.validate("limits.default", e);
        }
        if self.workspaces.len() > 256 {
            e.push("limits.workspaces holds at most 256 entries".into());
        }
        for (i, w) in self.workspaces.iter().enumerate() {
            if !w.path.is_absolute() {
                e.push(format!("limits.workspaces[{i}].path must be absolute"));
            }
            w.budget
                .validate(&format!("limits.workspaces[{i}].budget"), e);
        }
        if !(10.0..=100.0).contains(&self.hog_share_pct) {
            e.push("limits.hog_share_pct must be between 10 and 100".into());
        }
        if !(10..=3600).contains(&self.hog_sustain_secs) {
            e.push("limits.hog_sustain_secs must be between 10 and 3600".into());
        }
    }
}

// ------------------------------------------------------ memory guard

/// What the memory guard does when memory is low or a unit is over
/// `unit_max_mb`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum MemoryAction {
    /// Nothing is watched or reported.
    Off,
    /// A finding and a notification naming what would be closed.
    #[default]
    Notify,
    /// SIGTERM the biggest closable unit, SIGKILL after `stop_grace_secs`.
    Stop,
}

/// What the memory guard may close.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    /// What agent sessions started (the agent itself only with
    /// `include_agent`).
    #[default]
    Sessions,
    /// Also any other app, workspace or program of the user that is not
    /// protected and does not host an agent session.
    All,
}

/// `memory_guard`: close the biggest closable consumer when the machine runs
/// low on memory (see [`crate::memguard`]). Unlike `limits`, it looks at the
/// whole machine, and with `scope: all` at more than agent sessions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryGuardConfig {
    pub action: MemoryAction,
    pub scope: MemoryScope,
    /// Memory is low when less than this percent of it is available.
    pub free_pct: f32,
    /// ... or when the kernel reports critical memory pressure.
    pub on_pressure: bool,
    /// ... or when swap in use reaches this percent of physical memory
    /// (0: swap is not looked at). A machine can fill its swap while a good
    /// share of memory still counts as available.
    pub swap_pct: u64,
    /// How long memory must stay low (or a unit over `unit_max_mb`) first.
    pub sustain_secs: u64,
    /// Nothing using less than this is closed for low memory.
    pub min_mb: u64,
    /// Close a unit using more than this even when memory is not low
    /// (0: no such cap).
    pub unit_max_mb: u64,
    /// At least this long between two closings.
    pub cooldown_secs: u64,
    /// Between SIGTERM and SIGKILL.
    pub stop_grace_secs: u64,
    /// Let a session's agent process be closed with what it started.
    pub include_agent: bool,
    /// Process names never closed (a group holding one is left alone).
    pub never: Vec<String>,
}

impl Default for MemoryGuardConfig {
    fn default() -> Self {
        Self {
            action: MemoryAction::Notify,
            scope: MemoryScope::Sessions,
            free_pct: 5.0,
            on_pressure: true,
            swap_pct: 50,
            sustain_secs: 15,
            min_mb: 300,
            unit_max_mb: 0,
            cooldown_secs: 30,
            stop_grace_secs: 5,
            include_agent: false,
            never: Vec::new(),
        }
    }
}

impl MemoryGuardConfig {
    pub fn validate(&self, e: &mut Vec<String>) {
        if !(1.0..=50.0).contains(&self.free_pct) {
            e.push("memory_guard.free_pct must be between 1 and 50".into());
        }
        if self.swap_pct > 1000 {
            e.push("memory_guard.swap_pct must be between 0 (off) and 1000".into());
        }
        if self.sustain_secs > 3600 {
            e.push("memory_guard.sustain_secs must be between 0 and 3600".into());
        }
        if !(16..=1_048_576).contains(&self.min_mb) {
            e.push("memory_guard.min_mb must be between 16 and 1048576".into());
        }
        if self.unit_max_mb != 0 && !(64..=1_048_576).contains(&self.unit_max_mb) {
            e.push("memory_guard.unit_max_mb must be 0 (off) or between 64 and 1048576".into());
        }
        if !(10..=3600).contains(&self.cooldown_secs) {
            e.push("memory_guard.cooldown_secs must be between 10 and 3600".into());
        }
        if !(1..=300).contains(&self.stop_grace_secs) {
            e.push("memory_guard.stop_grace_secs must be between 1 and 300".into());
        }
        if self.never.len() > 256 {
            e.push("memory_guard.never holds at most 256 names".into());
        }
        if self
            .never
            .iter()
            .any(|n| n.is_empty() || n.len() > 255 || n.contains('/'))
        {
            e.push("memory_guard.never names must be 1 to 255 characters without '/'".into());
        }
    }
}

// ----------------------------------------------------------- runaway

/// `runaway`: what happens when a command is found nested inside copies of
/// itself (see [`crate::runaway`]): a build script that calls itself.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RunawayConfig {
    /// `off`, `notify` (a finding and a notification) or `stop` (freeze the
    /// chain, then SIGKILL it).
    pub action: MemoryAction,
    /// A command nested inside this many copies of itself (itself included),
    /// same command line and working directory, is a runaway chain.
    pub depth: usize,
    /// How long the `runaway_repeat` guard rule matches the same command in
    /// the same directory afterwards (0: it is not remembered).
    pub remember_secs: u64,
}

impl Default for RunawayConfig {
    fn default() -> Self {
        Self {
            action: MemoryAction::Notify,
            depth: 6,
            remember_secs: 3600,
        }
    }
}

impl RunawayConfig {
    pub fn validate(&self, e: &mut Vec<String>) {
        if !(3..=64).contains(&self.depth) {
            e.push("runaway.depth must be between 3 and 64".into());
        }
        if self.remember_secs > 604_800 {
            e.push("runaway.remember_secs must be between 0 and 604800".into());
        }
    }
}

// -------------------------------------------------------------- perf

/// `perf`: when a build or test command counts as slower than usual (see
/// [`crate::perf`]), and how often workspaces' `HEAD` is read for commit
/// attribution ([`crate::commits`]). Everything here only reports.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PerfConfig {
    /// The baseline is the median of up to this many successful runs before
    /// the slow ones.
    pub baseline_runs: usize,
    /// This many latest successful runs must each be slow.
    pub slow_runs: usize,
    /// A slow run takes more than this many times the baseline...
    pub slower_ratio: f64,
    /// ...and more than this many seconds longer.
    pub min_slowdown_secs: u64,
    /// How often the `HEAD` of workspaces with agent activity is read.
    pub head_check_secs: u64,
}

impl Default for PerfConfig {
    fn default() -> Self {
        Self {
            baseline_runs: 10,
            slow_runs: 3,
            slower_ratio: 1.5,
            min_slowdown_secs: 30,
            head_check_secs: 60,
        }
    }
}

impl PerfConfig {
    pub fn validate(&self, e: &mut Vec<String>) {
        if !(3..=100).contains(&self.baseline_runs) {
            e.push("perf.baseline_runs must be between 3 and 100".into());
        }
        if !(1..=20).contains(&self.slow_runs) {
            e.push("perf.slow_runs must be between 1 and 20".into());
        }
        if !(self.slower_ratio.is_finite() && (1.05..=100.0).contains(&self.slower_ratio)) {
            e.push("perf.slower_ratio must be between 1.05 and 100".into());
        }
        if self.min_slowdown_secs > 86_400 {
            e.push("perf.min_slowdown_secs must be between 0 and 86400".into());
        }
        if !(10..=3600).contains(&self.head_check_secs) {
            e.push("perf.head_check_secs must be between 10 and 3600".into());
        }
    }

    /// The thresholds for build timings, in milliseconds.
    pub fn thresholds(&self) -> crate::perf::Thresholds {
        crate::perf::Thresholds {
            baseline_runs: self.baseline_runs,
            slow_runs: self.slow_runs,
            ratio: self.slower_ratio,
            min_increase: self.min_slowdown_secs as f64 * 1000.0,
        }
    }
}

// -------------------------------------------------------------- otel

/// `otel`: the OTLP/HTTP trace receiver ([`crate::otel_server`]) and when an
/// endpoint counts as slower or failing more than usual
/// ([`crate::endpoints`]). The ratio comes from `perf.slower_ratio`.
/// Everything here only reports.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OtelConfig {
    /// Run the receiver on `127.0.0.1:<port>`. Only the engine that holds
    /// the lock runs it; it starts and stops when this changes.
    pub enabled: bool,
    /// The port to listen on (loopback only). 0 picks a free one.
    pub port: u16,
    /// An endpoint is slower when its p95 is more than `perf.slower_ratio`
    /// times its usual p95 and more than this many milliseconds above it.
    pub min_slowdown_ms: u64,
    /// A 5-minute window, and the last 15 minutes, count only with at least
    /// this many requests.
    pub min_requests: u64,
}

impl Default for OtelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: crate::otel_server::DEFAULT_PORT,
            min_slowdown_ms: 100,
            min_requests: 20,
        }
    }
}

impl OtelConfig {
    pub fn validate(&self, e: &mut Vec<String>) {
        if self.min_slowdown_ms > 3_600_000 {
            e.push("otel.min_slowdown_ms must be between 0 and 3600000".into());
        }
        if !(1..=1_000_000).contains(&self.min_requests) {
            e.push("otel.min_requests must be between 1 and 1000000".into());
        }
    }
}

// ------------------------------------------------------------- guard

/// How a guard rule answers a match.
#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum RuleMode {
    Off,
    /// The client asks the user (or tells the agent).
    #[default]
    Warn,
    /// The client refuses the command.
    Block,
}

/// One mode per guard rule (see [`crate::guard`]). Every rule defaults to `warn`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct GuardRules {
    /// `rm -r` / `mv` of something outside the session's workspace, or of
    /// home or `/`.
    pub recursive_delete: RuleMode,
    /// `curl … | sh` and friends.
    pub pipe_to_shell: RuleMode,
    /// `sudo` or `doas`.
    pub sudo: RuleMode,
    /// Force-push to, or delete, a protected branch; rewrite its history.
    pub force_push: RuleMode,
    /// Stop, unload or remove Mulchie, or edit its files.
    pub disable_mulchie: RuleMode,
    /// Read SSH private keys, cloud credentials, or dump the keychain.
    pub credential_read: RuleMode,
    /// Write shell startup files, launch agents, systemd user units or crontab.
    pub startup_write: RuleMode,
    /// Run again, in the same directory, a command Mulchie saw starting
    /// itself over and over (`runaway`).
    pub runaway_repeat: RuleMode,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GuardConfig {
    /// Off: every command is allowed and no rule is evaluated.
    pub enabled: bool,
    pub rules: GuardRules,
    /// Branch names the `force_push` rule protects.
    pub protected_branches: Vec<String>,
    /// Under pressure, advise wrapping recognised heavy builds in `mulchie run`.
    pub build_advice: bool,
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            rules: GuardRules::default(),
            protected_branches: vec!["main".into(), "master".into()],
            build_advice: true,
        }
    }
}

impl GuardConfig {
    pub fn validate(&self, e: &mut Vec<String>) {
        if self.protected_branches.len() > 64 {
            e.push("guard.protected_branches holds at most 64 names".into());
        }
        if self
            .protected_branches
            .iter()
            .any(|b| b.is_empty() || b.len() > 255 || b.contains(char::is_whitespace))
        {
            e.push(
                "guard.protected_branches names must be 1 to 255 characters without spaces".into(),
            );
        }
    }
}

// ----------------------------------------------------------- updates

/// Whether update checks run. `off` makes no network request and runs no
/// version command.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdateCheck {
    #[default]
    On,
    Off,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UpdatesConfig {
    pub check: UpdateCheck,
    /// Mulchie's own latest GitHub release.
    pub mulchie: bool,
    /// Installed agent tools (`claude`, `codex`, `gemini`, `cursor-agent`).
    pub agents: bool,
    /// `brew outdated`, local data only (skipped when brew is absent).
    pub homebrew: bool,
    /// Send lockfile package names and versions to OSV.dev. Off by default:
    /// it tells a third party what your projects depend on.
    pub advisories: bool,
    /// How long results are reused before checking again.
    pub interval_hours: u64,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            check: UpdateCheck::On,
            mulchie: true,
            agents: true,
            homebrew: true,
            advisories: false,
            interval_hours: 24,
        }
    }
}

impl UpdatesConfig {
    pub fn validate(&self, e: &mut Vec<String>) {
        if !(6..=720).contains(&self.interval_hours) {
            e.push("updates.interval_hours must be between 6 and 720".into());
        }
    }
}

// ------------------------------------------------------- integrations

/// `integrations`: which providers Mulchie reads deploys and performance
/// numbers from, and when a deploy counts as slower. Every provider is off
/// until turned on; tokens are never here (see [`crate::integrations`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IntegrationsConfig {
    /// Minutes between polls of each enabled provider (at least 15).
    pub interval_mins: u64,
    /// The baseline is the median of the metric over up to this many
    /// deploys before the slower one.
    pub baseline_deploys: usize,
    /// A deploy is slower when its metric is more than this many times the
    /// baseline...
    pub slower_ratio: f64,
    /// ...and more than this many milliseconds above it.
    pub min_increase_ms: u64,
    pub vercel: VercelIntegration,
    pub sentry: SentryIntegration,
    pub posthog: PostHogIntegration,
}

impl Default for IntegrationsConfig {
    fn default() -> Self {
        Self {
            interval_mins: 30,
            baseline_deploys: 5,
            slower_ratio: 1.5,
            min_increase_ms: 100,
            vercel: VercelIntegration::default(),
            sentry: SentryIntegration::default(),
            posthog: PostHogIntegration::default(),
        }
    }
}

/// Vercel: production deployments of one project.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct VercelIntegration {
    pub enabled: bool,
    /// Project id or name (`projectId`).
    pub project: String,
    /// Team id (`teamId`); empty for a personal account.
    pub team: String,
    /// A checkout of the project on this machine, for commit attribution.
    /// `None`: any workspace whose recorded commits include the deploy's.
    pub workspace: Option<PathBuf>,
}

/// Sentry: releases of one project and their transaction p95.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SentryIntegration {
    pub enabled: bool,
    /// Organization slug.
    pub org: String,
    /// Project slug.
    pub project: String,
    /// Only this environment; empty for all.
    pub environment: String,
    /// `sentry.io`, or a region of it such as `us.sentry.io` or `de.sentry.io`.
    pub host: String,
    pub workspace: Option<PathBuf>,
}

impl Default for SentryIntegration {
    fn default() -> Self {
        Self {
            enabled: false,
            org: String::new(),
            project: String::new(),
            environment: "production".into(),
            host: "sentry.io".into(),
            workspace: None,
        }
    }
}

/// PostHog: web vitals per release of one project.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PostHogIntegration {
    pub enabled: bool,
    /// Project id (a number).
    pub project: String,
    /// `us.posthog.com` or `eu.posthog.com`.
    pub host: String,
    /// The event property that holds the release (a commit SHA works
    /// best). Web SDKs do not set `$app_version` on their own.
    pub release_property: String,
    pub workspace: Option<PathBuf>,
}

impl Default for PostHogIntegration {
    fn default() -> Self {
        Self {
            enabled: false,
            project: String::new(),
            host: "us.posthog.com".into(),
            release_property: "$app_version".into(),
            workspace: None,
        }
    }
}

/// An identifier that goes into a URL path or query: letters, digits and
/// `-_.`, at most 128 characters.
pub fn safe_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// A Sentry host: `sentry.io` or `<region>.sentry.io`.
pub fn sentry_host_ok(h: &str) -> bool {
    h == "sentry.io"
        || h.strip_suffix(".sentry.io").is_some_and(|r| {
            !r.is_empty()
                && r.len() <= 32
                && r.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

/// A PostHog host Mulchie reads from.
pub fn posthog_host_ok(h: &str) -> bool {
    matches!(h, "us.posthog.com" | "eu.posthog.com")
}

/// A PostHog property name that can go into HogQL as it is.
pub fn posthog_property_ok(p: &str) -> bool {
    let rest = p.strip_prefix('$').unwrap_or(p);
    !rest.is_empty()
        && rest.len() <= 64
        && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

impl IntegrationsConfig {
    pub fn validate(&self, e: &mut Vec<String>) {
        if !(15..=1440).contains(&self.interval_mins) {
            e.push("integrations.interval_mins must be between 15 and 1440".into());
        }
        if !(3..=50).contains(&self.baseline_deploys) {
            e.push("integrations.baseline_deploys must be between 3 and 50".into());
        }
        if !(self.slower_ratio.is_finite() && (1.05..=100.0).contains(&self.slower_ratio)) {
            e.push("integrations.slower_ratio must be between 1.05 and 100".into());
        }
        if self.min_increase_ms > 3_600_000 {
            e.push("integrations.min_increase_ms must be between 0 and 3600000".into());
        }
        let ident = |v: &str, key: &str, need: bool, e: &mut Vec<String>| {
            if (need || !v.is_empty()) && !safe_ident(v) {
                e.push(format!(
                    "integrations.{key} must be letters, digits, '-', '_' or '.' (at most 128)"
                ));
            }
        };
        let v = &self.vercel;
        ident(&v.project, "vercel.project", v.enabled, e);
        ident(&v.team, "vercel.team", false, e);
        let s = &self.sentry;
        ident(&s.org, "sentry.org", s.enabled, e);
        ident(&s.project, "sentry.project", s.enabled, e);
        ident(&s.environment, "sentry.environment", false, e);
        if !sentry_host_ok(&s.host) {
            e.push("integrations.sentry.host must be sentry.io or <region>.sentry.io".into());
        }
        let p = &self.posthog;
        let number = !p.project.is_empty()
            && p.project.len() <= 20
            && p.project.chars().all(|c| c.is_ascii_digit());
        if (p.enabled || !p.project.is_empty()) && !number {
            e.push("integrations.posthog.project must be the project's number".into());
        }
        if !posthog_host_ok(&p.host) {
            e.push("integrations.posthog.host must be us.posthog.com or eu.posthog.com".into());
        }
        if !posthog_property_ok(&p.release_property) {
            e.push(
                "integrations.posthog.release_property must be letters, digits and '_', with an optional leading '$'"
                    .into(),
            );
        }
        for (k, w) in [
            ("vercel", &v.workspace),
            ("sentry", &s.workspace),
            ("posthog", &p.workspace),
        ] {
            if w.as_ref().is_some_and(|w| !w.is_absolute()) {
                e.push(format!(
                    "integrations.{k}.workspace must be an absolute path"
                ));
            }
        }
    }

    /// The thresholds for deploy metrics, in milliseconds: one slower deploy
    /// against the median of the ones before it.
    pub fn thresholds(&self) -> crate::perf::Thresholds {
        crate::perf::Thresholds {
            baseline_runs: self.baseline_deploys,
            slow_runs: 1,
            ratio: self.slower_ratio,
            min_increase: self.min_increase_ms as f64,
        }
    }

    /// Whether any provider is on.
    pub fn any_enabled(&self) -> bool {
        self.vercel.enabled || self.sentry.enabled || self.posthog.enabled
    }
}

// ------------------------------------------------------------ webhook

/// `webhook`: post issue events to a URL (a Slack incoming webhook, or a
/// script of your own). Off while `url` is empty, the default. The URL is
/// shown only redacted ([`crate::webhook::redact_url`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WebhookConfig {
    /// `https://` to any host, or `http://` to a loopback address. Empty:
    /// nothing is sent.
    pub url: String,
    /// Which events are sent: `new_issue`, `regressed`, `resolved_by_user`.
    pub events: Vec<crate::webhook::WebhookEvent>,
    /// Issues below this severity are not sent.
    pub min_severity: crate::consumers::Severity,
    /// `json` (the payload) or `slack` (`{"text": ...}`).
    pub format: crate::webhook::WebhookFormat,
    /// Add this machine's host name to each event.
    pub include_host: bool,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            events: vec![
                crate::webhook::WebhookEvent::NewIssue,
                crate::webhook::WebhookEvent::Regressed,
            ],
            min_severity: crate::consumers::Severity::Medium,
            format: crate::webhook::WebhookFormat::Json,
            include_host: false,
        }
    }
}

impl WebhookConfig {
    pub fn validate(&self, e: &mut Vec<String>) {
        if let Some(p) = crate::webhook::url_problem(&self.url) {
            e.push(p);
        }
        if self.events.contains(&crate::webhook::WebhookEvent::Test) {
            e.push("webhook.events may name new_issue, regressed and resolved_by_user".into());
        }
    }
}

/// Scan roots used when the config names none.
pub fn default_scan_roots(home: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = [
        "Developer",
        "Projects",
        "code",
        "src",
        "dev",
        "repos",
        "work",
    ]
    .iter()
    .map(|n| home.join(n))
    .filter(|p| p.is_dir())
    .collect();
    if roots.is_empty() {
        roots.push(home.to_path_buf());
    }
    roots
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// The file is not valid JSON for this schema.
    Parse(String),
    /// The file parsed but a value is out of range.
    Invalid(Vec<String>),
    /// Reading or writing failed.
    Io(String),
    /// The file changed on disk since this engine loaded or wrote it; the
    /// change was not saved, and the engine now uses the file's content.
    Changed(String),
    /// This engine does not hold the engine lock: only the running engine
    /// writes the config (send the change to its API instead).
    NotLockHolder(String),
    /// A key the config does not have, by its path (`watch.intervl_secs`,
    /// `limits.workspaces[0].bogus`). Nothing was saved.
    UnknownKey(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Parse(e) => write!(f, "config file could not be parsed: {e}"),
            ConfigError::Invalid(v) => write!(f, "config has invalid values: {}", v.join("; ")),
            ConfigError::Io(e) => write!(f, "config file error: {e}"),
            ConfigError::Changed(e) => write!(f, "config file changed on disk: {e}"),
            ConfigError::NotLockHolder(e) => write!(f, "config not saved: {e}"),
            ConfigError::UnknownKey(p) => write!(
                f,
                "config has no key {p}; nothing was saved (GET /v1/config lists the keys)"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

/// The first key in `given` (a whole config or a merge patch, as JSON) that
/// `cfg`, parsed from it, does not have: serde drops unknown keys, so a key
/// missing after a round trip is one the config does not know. Keys set to
/// null (a patch's removal, an unset option) are not checked; maps keyed by
/// user data keep their keys and pass.
pub fn unknown_key(given: &serde_json::Value, cfg: &Config) -> Option<String> {
    let kept = serde_json::to_value(cfg).ok()?;
    fn walk(g: &serde_json::Value, k: &serde_json::Value, at: &str) -> Option<String> {
        use serde_json::Value;
        match (g, k) {
            (Value::Object(gm), Value::Object(km)) => {
                // In key order, not the map's: with serde_json's
                // `preserve_order` (which a crate in the same build may turn
                // on) the map keeps insertion order, and the key named would
                // depend on how the binary was built.
                let mut keys: Vec<(&String, &Value)> = gm.iter().collect();
                keys.sort_by(|a, b| a.0.cmp(b.0));
                keys.into_iter().find_map(|(key, gv)| {
                    if gv.is_null() {
                        return None;
                    }
                    let p = if at.is_empty() {
                        key.clone()
                    } else {
                        format!("{at}.{key}")
                    };
                    match km.get(key) {
                        None => Some(p),
                        Some(kv) => walk(gv, kv, &p),
                    }
                })
            }
            (Value::Array(ga), Value::Array(ka)) => ga
                .iter()
                .zip(ka)
                .enumerate()
                .find_map(|(i, (gv, kv))| walk(gv, kv, &format!("{at}[{i}]"))),
            _ => None,
        }
    }
    walk(given, &kept, "")
}

/// The result of loading: the config to run with, and the problem with the file
/// if there was one. On a problem the config is the defaults with every
/// automatic destructive behaviour off.
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: Config,
    pub error: Option<ConfigError>,
}

impl Config {
    /// Range checks. Dangerous values are errors, never silently clamped.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut e = Vec::new();
        if self.version > CONFIG_VERSION {
            e.push(format!(
                "version {} is newer than this Mulchie understands ({CONFIG_VERSION})",
                self.version
            ));
        }
        if self.worktree_idle_days < 1 {
            e.push("worktree_idle_days must be at least 1".into());
        }
        if self.stale_hours < 1 {
            e.push("stale_hours must be at least 1".into());
        }
        if self.worktree_target_stale_hours < 1 {
            e.push("worktree_target_stale_hours must be at least 1".into());
        }
        if self.worktree_pushed_hours < 1 {
            e.push("worktree_pushed_hours must be at least 1".into());
        }
        if !(1..=1440).contains(&self.scan_interval_mins) {
            e.push("scan_interval_mins must be between 1 and 1440".into());
        }
        if self.auto_reclaim_target_gb <= self.low_disk_gb {
            e.push("auto_reclaim_target_gb must be greater than low_disk_gb".into());
        }
        if !(0.0..=100.0).contains(&self.throttle_mem_free_pct) {
            e.push("throttle_mem_free_pct must be between 0 and 100".into());
        }
        if !(0.0..=1000.0).contains(&self.queue_hold_load_per_core) {
            e.push("queue_hold_load_per_core must be between 0 and 1000".into());
        }
        if !(0.0..=100.0).contains(&self.throttle_cpu_pct) {
            e.push("throttle_cpu_pct must be between 0 and 100".into());
        }
        if !(0..=20).contains(&self.build_nice) {
            e.push("build_nice must be between 0 and 20".into());
        }
        if self.api_port == 0 {
            e.push("api_port must not be 0".into());
        }
        if let Some(r) = self.scan_roots.iter().find(|r| !r.is_absolute()) {
            e.push(format!("scan root {} is not absolute", r.display()));
        }
        self.watch.validate(&mut e);
        self.agents.validate(&mut e);
        self.sessions.validate(&mut e);
        self.limits.validate(&mut e);
        self.memory_guard.validate(&mut e);
        self.runaway.validate(&mut e);
        self.guard.validate(&mut e);
        self.updates.validate(&mut e);
        self.perf.validate(&mut e);
        self.integrations.validate(&mut e);
        self.otel.validate(&mut e);
        self.webhook.validate(&mut e);
        if self.otel.port != 0 && self.otel.port == self.api_port {
            e.push("otel.port must differ from api_port".into());
        }
        if e.is_empty() {
            Ok(())
        } else {
            Err(e)
        }
    }

    /// Defaults with every automatic destructive behaviour off.
    pub fn safe_defaults() -> Self {
        Self {
            auto_reclaim: false,
            auto_sweep_worktrees: false,
            ..Self::default()
        }
    }

    /// Scan roots to use: the configured ones, or the defaults under `home`.
    pub fn roots(&self, paths: &Paths) -> Vec<PathBuf> {
        if self.scan_roots.is_empty() {
            default_scan_roots(&paths.home)
        } else {
            self.scan_roots.clone()
        }
    }

    /// Parse and validate a config file's bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self, ConfigError> {
        let cfg: Config =
            serde_json::from_slice(bytes).map_err(|e| ConfigError::Parse(e.to_string()))?;
        cfg.validate().map_err(ConfigError::Invalid)?;
        Ok(cfg)
    }

    /// Load `paths.config_file()`. A missing file is not an error.
    pub fn load_from(paths: &Paths) -> LoadedConfig {
        match std::fs::read(paths.config_file()) {
            Ok(b) => match Self::parse(&b) {
                Ok(mut config) => {
                    config.version = CONFIG_VERSION;
                    LoadedConfig {
                        config,
                        error: None,
                    }
                }
                Err(e) => LoadedConfig {
                    config: Self::safe_defaults(),
                    error: Some(e),
                },
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => LoadedConfig {
                config: Self::default(),
                error: None,
            },
            Err(e) => LoadedConfig {
                config: Self::safe_defaults(),
                error: Some(ConfigError::Io(e.to_string())),
            },
        }
    }

    /// Validate and save atomically (temp file in the same directory, then rename).
    ///
    /// An existing file that does not parse or validate is never overwritten: it is
    /// first renamed to `config.json.invalid-<unix secs>-<random>` so the user's
    /// content survives, then the new file is written.
    pub fn save_to(&self, paths: &Paths, now: u64) -> Result<(), ConfigError> {
        self.validate().map_err(ConfigError::Invalid)?;
        // A redacted URL stands for the saved one; written as it is, it
        // would replace that with a value that can never be posted to.
        if crate::webhook::is_redacted(&self.webhook.url) {
            return Err(ConfigError::Invalid(vec![format!(
                "webhook.url is {}, a redacted value; send the full URL",
                self.webhook.url
            )]));
        }
        let mut cfg = self.clone();
        cfg.version = CONFIG_VERSION;
        let path = paths.config_file();
        let dir = &paths.config_dir;
        create_private_dir(dir).map_err(|e| ConfigError::Io(e.to_string()))?;
        if let Ok(old) = std::fs::read(&path) {
            if Self::parse(&old).is_err() {
                let aside = unique_sibling(&path, &format!("invalid-{now}"))
                    .map_err(|e| ConfigError::Io(e.to_string()))?;
                std::fs::rename(&path, &aside).map_err(|e| {
                    ConfigError::Io(format!("could not move the invalid config aside: {e}"))
                })?;
            }
        }
        let data = serde_json::to_vec_pretty(&cfg).map_err(|e| ConfigError::Io(e.to_string()))?;
        write_atomic(&path, &data, 0o600).map_err(|e| ConfigError::Io(e.to_string()))
    }

    /// This config as Mulchie shows it: the webhook URL redacted
    /// ([`crate::webhook::redact_url`]). Sent back in a write, the redacted
    /// URL keeps the saved one.
    pub fn redacted(&self) -> Self {
        let mut c = self.clone();
        c.webhook.url = crate::webhook::redact_url(&c.webhook.url);
        c
    }

    /// Load from the environment's config path. Entry points only.
    pub fn load() -> Self {
        Self::load_from(&Paths::from_env()).config
    }

    /// The config path from the environment. Entry points only.
    pub fn path() -> PathBuf {
        Paths::from_env().config_file()
    }
}

/// The API port for this process: `MULCHIE_PORT` when set and valid, else the
/// config's. The override is never written back to the config file.
pub fn effective_port(cfg: &Config) -> u16 {
    port_from(cfg, std::env::var("MULCHIE_PORT").ok().as_deref())
}

/// The port from an override value (`MULCHIE_PORT`) when it is a valid
/// non-zero port, else the config's.
pub fn port_from(cfg: &Config, env: Option<&str>) -> u16 {
    env.and_then(|p| p.trim().parse().ok())
        .filter(|p: &u16| *p != 0)
        .unwrap_or(cfg.api_port)
}

/// Create `dir` (and parents) with mode 0700 for the last component.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !dir.exists() {
        if let Some(p) = dir.parent() {
            std::fs::create_dir_all(p)?;
        }
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    let mode = std::os::unix::fs::MetadataExt::mode(&meta) & 0o777;
    if mode & 0o077 != 0 {
        // Tighten only; never add permissions the owner removed.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode & 0o700))?;
    }
    Ok(())
}

/// A path next to `path` named `<file name>.<tag>-<random>` that does not exist yet.
fn unique_sibling(path: &Path, tag: &str) -> std::io::Result<PathBuf> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let dir = path.parent().unwrap_or(Path::new("."));
    for _ in 0..16 {
        let p = dir.join(format!("{name}.{tag}-{}", random_hex(4)?));
        if std::fs::symlink_metadata(&p).is_err() {
            return Ok(p);
        }
    }
    Err(std::io::Error::other("could not pick a unique file name"))
}

/// Write `data` to a new uniquely named temp file beside `path` (created
/// exclusively with `mode`), fsync it, then rename it over `path`.
pub fn write_atomic(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.tmp-{}", random_hex(8)?));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    let res = f.write_all(data).and_then(|_| f.sync_all());
    drop(f);
    if let Err(e) = res.and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Paths) {
        let t = tempfile::tempdir().unwrap();
        let p = Paths::under(t.path());
        (t, p)
    }

    /// The key named is the first in key order at each level, whatever
    /// order the map keeps (insertion order under `preserve_order`).
    #[test]
    fn unknown_key_names_the_first_key_in_key_order() {
        let cfg = Config::default();
        let mut v = serde_json::to_value(&cfg).unwrap();
        v["watch"]["newer_detector"] = serde_json::json!(true);
        v["from_a_newer_engine"] = serde_json::json!(1);
        assert_eq!(
            unknown_key(&v, &cfg).as_deref(),
            Some("from_a_newer_engine")
        );
        let mut v = serde_json::to_value(&cfg).unwrap();
        v["watch"]["zz"] = serde_json::json!(true);
        v["watch"]["aa"] = serde_json::json!(true);
        assert_eq!(unknown_key(&v, &cfg).as_deref(), Some("watch.aa"));
        assert_eq!(
            unknown_key(&serde_json::to_value(&cfg).unwrap(), &cfg),
            None
        );
    }

    #[test]
    fn defaults_are_valid() {
        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn dangerous_values_are_errors_not_clamped() {
        let bad = Config {
            worktree_idle_days: 0,
            stale_hours: 0,
            worktree_target_stale_hours: 0,
            scan_interval_mins: 0,
            auto_reclaim_target_gb: 20,
            low_disk_gb: 25,
            ..Config::default()
        };
        let errs = bad.validate().unwrap_err();
        assert_eq!(errs.len(), 5, "{errs:?}");
        assert!(Config {
            scan_interval_mins: 1441,
            ..Config::default()
        }
        .validate()
        .is_err());
        assert!(Config {
            version: CONFIG_VERSION + 1,
            ..Config::default()
        }
        .validate()
        .is_err());
        assert!(Config {
            scan_roots: vec!["relative".into()],
            ..Config::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn missing_file_loads_defaults_without_error() {
        let (_t, p) = setup();
        let l = Config::load_from(&p);
        assert!(l.error.is_none());
        assert_eq!(l.config, Config::default());
    }

    #[test]
    fn unparsable_file_reports_error_and_turns_automation_off() {
        let (_t, p) = setup();
        std::fs::create_dir_all(&p.config_dir).unwrap();
        std::fs::write(p.config_file(), b"{ \"auto_sweep_worktrees\": true, oops").unwrap();
        let l = Config::load_from(&p);
        assert!(matches!(l.error, Some(ConfigError::Parse(_))));
        assert!(!l.config.auto_sweep_worktrees && !l.config.auto_reclaim);
    }

    #[test]
    fn out_of_range_file_reports_error_and_turns_automation_off() {
        let (_t, p) = setup();
        std::fs::create_dir_all(&p.config_dir).unwrap();
        std::fs::write(
            p.config_file(),
            br#"{"auto_sweep_worktrees": true, "worktree_idle_days": 0}"#,
        )
        .unwrap();
        let l = Config::load_from(&p);
        assert!(matches!(l.error, Some(ConfigError::Invalid(_))));
        assert!(!l.config.auto_sweep_worktrees);
    }

    #[test]
    fn save_never_overwrites_an_invalid_file() {
        let (_t, p) = setup();
        std::fs::create_dir_all(&p.config_dir).unwrap();
        let broken = b"{ this is the user's hand-edited file";
        std::fs::write(p.config_file(), broken).unwrap();
        Config::default().save_to(&p, 1234).unwrap();
        let saved = Config::load_from(&p);
        assert!(saved.error.is_none());
        let aside: Vec<_> = std::fs::read_dir(&p.config_dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("config.json.invalid-1234-")
            })
            .collect();
        assert_eq!(aside.len(), 1);
        assert_eq!(std::fs::read(aside[0].path()).unwrap(), broken);
    }

    #[test]
    fn save_refuses_invalid_config_and_leaves_file_alone() {
        let (_t, p) = setup();
        Config::default().save_to(&p, 1).unwrap();
        let before = std::fs::read(p.config_file()).unwrap();
        let bad = Config {
            worktree_idle_days: 0,
            ..Config::default()
        };
        assert!(matches!(bad.save_to(&p, 2), Err(ConfigError::Invalid(_))));
        assert_eq!(std::fs::read(p.config_file()).unwrap(), before);
    }

    #[test]
    fn save_is_atomic_and_private() {
        use std::os::unix::fs::MetadataExt;
        let (_t, p) = setup();
        let cfg = Config {
            stale_hours: 7,
            ..Config::default()
        };
        cfg.save_to(&p, 1).unwrap();
        let names: Vec<String> = std::fs::read_dir(&p.config_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["config.json".to_string()], "no temp file left");
        let meta = std::fs::metadata(p.config_file()).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::metadata(&p.config_dir).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(Config::load_from(&p).config.stale_hours, 7);
    }

    #[test]
    fn legacy_file_without_version_loads() {
        let (_t, p) = setup();
        std::fs::create_dir_all(&p.config_dir).unwrap();
        std::fs::write(p.config_file(), br#"{"stale_hours": 5}"#).unwrap();
        let l = Config::load_from(&p);
        assert!(l.error.is_none());
        assert_eq!(l.config.version, CONFIG_VERSION);
        assert_eq!(l.config.stale_hours, 5);
    }

    #[test]
    fn port_override_is_not_part_of_the_config() {
        // effective_port reads the environment; the saved config keeps its own port.
        let (_t, p) = setup();
        let cfg = Config::default();
        cfg.save_to(&p, 1).unwrap();
        let text = std::fs::read_to_string(p.config_file()).unwrap();
        assert!(text.contains("\"api_port\": 47474"));
    }

    #[test]
    fn port_override_from_env_value() {
        let cfg = Config {
            api_port: 7777,
            ..Config::default()
        };
        assert_eq!(port_from(&cfg, None), 7777);
        assert_eq!(port_from(&cfg, Some("8123")), 8123);
        assert_eq!(port_from(&cfg, Some(" 8123 ")), 8123);
        assert_eq!(port_from(&cfg, Some("0")), 7777, "0 is no port");
        assert_eq!(port_from(&cfg, Some("70000")), 7777, "out of range");
        assert_eq!(port_from(&cfg, Some("abc")), 7777);
    }

    #[test]
    fn supervision_sections_default_and_validate() {
        let c = Config::default();
        assert!(c.limits.report_only());
        assert!(c.sessions.enabled && c.sessions.retain_days == 14);
        assert_eq!(c.guard.rules.sudo, RuleMode::Warn);
        assert_eq!(c.updates.check, UpdateCheck::On);
        assert!(!c.updates.advisories, "advisories are opt-in");
        // An old file without the new sections loads with their defaults.
        let old = Config::parse(br#"{"version": 1, "stale_hours": 5}"#).unwrap();
        assert_eq!(old.limits, LimitsConfig::default());
        assert_eq!(old.guard, GuardConfig::default());
        // A budget in JSON.
        let c = Config::parse(
            br#"{"limits": {"default": {"cpu_cores": {"max": 4, "action": "pause"},
                 "memory_mb": {"max": 8000, "sustain_secs": 30}},
                 "workspaces": [{"path": "/w/a", "budget": {"processes": {"max": 50, "action": "stop"}}}]},
                 "guard": {"rules": {"recursive_delete": "block"}, "protected_branches": ["trunk"]},
                 "updates": {"check": "off"}, "agents": {"extra": ["my-agent"]}}"#,
        )
        .unwrap();
        let d = c.limits.default.as_ref().unwrap();
        assert_eq!(d.cpu_cores.unwrap().action, LimitAction::Pause);
        assert_eq!(d.cpu_cores.unwrap().sustain_secs, 60);
        assert_eq!(d.memory_mb.unwrap().action, LimitAction::Notify);
        assert_eq!(d.resume_after_secs, 300);
        assert!(!d.include_agent);
        let w = c.limits.budget_for(Some(Path::new("/w/a/sub"))).unwrap();
        assert!(
            w.cpu_cores.is_none(),
            "an override replaces the default whole"
        );
        assert_eq!(w.processes.unwrap().action, LimitAction::Stop);
        assert_eq!(
            c.limits.budget_for(Some(Path::new("/w/b"))).unwrap(),
            d,
            "elsewhere the default"
        );
        assert_eq!(c.limits.budget_for(None).unwrap(), d);
        assert_eq!(c.guard.rules.recursive_delete, RuleMode::Block);
        assert_eq!(c.guard.rules.sudo, RuleMode::Warn);
        assert_eq!(c.updates.check, UpdateCheck::Off);
        assert!(Config::parse(
            br#"{"limits": {"default": {"cpu_cores": {"max": 4, "action": "explode"}}}}"#
        )
        .is_err());
    }

    #[test]
    fn supervision_ranges_are_checked() {
        let bad_cap = Cap {
            max: -1.0,
            sustain_secs: 100_000,
            action: LimitAction::Stop,
        };
        let mut c = Config::default();
        c.limits.default = Some(Budget {
            cpu_cores: Some(bad_cap),
            resume_after_secs: 1,
            stop_grace_secs: 0,
            ..Budget::default()
        });
        c.limits.workspaces.push(WorkspaceBudget {
            path: "rel".into(),
            budget: Budget::default(),
        });
        c.limits.hog_share_pct = 5.0;
        c.sessions.retain_days = 0;
        c.sessions.max_events = 1;
        c.guard.protected_branches = vec!["".into()];
        c.updates.interval_hours = 1;
        c.agents.extra = vec!["a/b".into()];
        let errs = c.validate().unwrap_err();
        for want in [
            "limits.default.cpu_cores.max",
            "limits.default.cpu_cores.sustain_secs",
            "limits.default.resume_after_secs",
            "limits.default.stop_grace_secs",
            "limits.workspaces[0].path",
            "limits.hog_share_pct",
            "sessions.retain_days",
            "sessions.max_events",
            "guard.protected_branches",
            "updates.interval_hours",
            "agents.extra",
        ] {
            assert!(errs.iter().any(|e| e.contains(want)), "{want}: {errs:?}");
        }
        let nan = Config::parse(br#"{"limits": {"default": {"cpu_cores": {"max": 0}}}}"#);
        assert!(matches!(nan, Err(ConfigError::Invalid(_))));
    }
}
