//! The MCP tools. Read tools and plan tools change nothing. Deleting goes
//! through two calls: a plan tool returns a `plan_id` and its items, and
//! `execute_plan` carries out only items named from that stored plan (the
//! engine's safety gate re-checks each one). An agent cannot delete anything
//! it was not first shown in a plan.

use crate::diagnose::{self, Origin};
use crate::hooks_install::sh_quote as q;
use crate::mcp::Api;
use mulchie_core::api::ApiError;
use mulchie_core::{human_bytes, Paths};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a plan can be executed after it was made.
pub const PLAN_TTL: Duration = Duration::from_secs(30 * 60);
/// Plans kept per session; the oldest goes first.
const MAX_PLANS: usize = 32;
/// One `execute_plan` call starts no new item after this long: it returns
/// what is done so far and keeps the rest of the plan under the same id, so
/// a long removal never outlasts the client's or the engine's timeout.
pub const EXECUTE_BUDGET: Duration = Duration::from_secs(240);

pub struct Tool {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    props: Value,
    required: &'static [&'static str],
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
}

impl Tool {
    pub fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": self.props,
            "required": self.required,
            "additionalProperties": false,
        })
    }

    pub fn describe(&self) -> Value {
        json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": self.schema(),
            "annotations": {
                "title": self.title,
                "readOnlyHint": self.read_only,
                "destructiveHint": self.destructive,
                "idempotentHint": self.idempotent,
                // Only an update check (from the engine, to GitHub, npm and
                // OSV.dev) and an integrations poll (to the providers the
                // user turned on) reach outside this machine.
                "openWorldHint": matches!(self.name, "check_updates" | "check_integrations"),
            },
        })
    }
}

fn read(name: &'static str, title: &'static str, description: &'static str, props: Value) -> Tool {
    Tool {
        name,
        title,
        description,
        props,
        required: &[],
        read_only: true,
        destructive: false,
        idempotent: true,
    }
}

pub fn tool_list() -> Vec<Tool> {
    let v = vec![
        read(
            "diagnose",
            "Diagnose this machine",
            "Start here. One compact, prioritised picture of the machine: health and why, CPU and memory explained in words with the apps and workspaces using the most, the build queue, reclaimable space (stale build caches, idle agent worktrees, package caches) with sizes, watch findings (observations, most severe first), engine problems, and recommendations. Each recommendation and finding has a plain reason and the exact next tool call. Changes nothing.",
            json!({}),
        ),
        read(
            "get_status",
            "Machine status",
            "CPU and memory in words, the top consumer groups (apps, workspaces, processes) by CPU and by memory with their group keys and the actions their plans can offer, and raw figures: disk, load, swap, agent and build counts, build slots, disk-fill forecast, recent actions. diagnose is usually the better first call.",
            json!({}),
        ),
        read(
            "can_i_build",
            "Can I start heavy work?",
            "Whether now is a good moment to start heavy work (builds, test suites), how many build slots are free, and the suggested -j job count. Also whether another agent session should start now (`ok_to_start_agent_session`, with `session_reasons`): no while the load is waiting on disk (`disk_bound`), memory or disk is short, or the load is past twice the cores. Ask before starting a session or subagent that will build or index files.",
            json!({}),
        ),
        read(
            "top_processes",
            "Top processes",
            "Processes ranked by CPU, memory or disk I/O, with pid, kind (agent/build/runtime), workspace, niceness, state and command line.",
            json!({
                "sort": { "type": "string", "enum": ["cpu", "mem", "io"], "description": "Rank by this (default cpu)" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "How many (default 20)" },
                "workspace": { "type": "string", "description": "Only processes whose group contains this text" }
            }),
        ),
        read(
            "list_workspaces",
            "Workspaces",
            "Every repo or worktree with running processes: CPU, memory, I/O, agents, builds, paused/throttled state and orphan warnings.",
            json!({ "include_processes": { "type": "boolean", "description": "Include each workspace's processes" } }),
        ),
        read(
            "get_history",
            "Recent history",
            "Time series sampled every 3 s for up to the last 30 minutes (at most 120 points): cpu, load, memory, swap, disk free, I/O and top workspaces.",
            json!({ "minutes": { "type": "integer", "minimum": 1, "maximum": 30, "description": "How far back (default 10)" } }),
        ),
        read(
            "disk_breakdown",
            "Disk breakdown",
            "Where disk space went: the largest folders in the home directory with what each is and whether it is safe to clear, toolchain and package caches, VM images and model stores, and the git worktrees (agent apps' included) with size, the part of it in caches such as node_modules, idle days, uncommitted files and a removal verdict: totals per worktree folder and the largest ones, or every one with all=true. While the scan runs it returns what is known so far (complete=false).",
            json!({ "all": { "type": "boolean", "description": "List every worktree instead of the largest 25" } }),
        ),
        read(
            "reclaim_candidates",
            "Build caches",
            "Build caches (Rust target, .next, node_modules if enabled, Xcode DerivedData if enabled) with size, last use, and in-use and stale flags, from the engine's last scan.",
            json!({}),
        ),
        read(
            "plan_cache_cleanup",
            "Plan deleting build caches",
            "Plan deleting recognised build caches: stale=true for every stale cache, or paths from reclaim_candidates. Changes nothing. Returns a plan_id, the items that are ready (with sizes) and the ones that are not (with reasons). Show the plan to the user; to delete what they approve, call execute_plan with the plan_id and those items' targets.",
            json!({
                "stale": { "type": "boolean", "description": "Every stale cache" },
                "paths": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "Absolute cache directories, instead of stale" }
            }),
        ),
        Tool {
            required: &["paths"],
            ..read(
                "plan_worktree_removal",
                "Plan removing git worktrees",
                "Plan removing specific git worktrees. Changes nothing. Each ready item records the HEAD read now; removal is skipped if HEAD moves before execution. Worktrees with uncommitted changes are not ready unless allow_dirty=true, in which case a patch is saved first. Returns a plan_id; show the plan to the user, then call execute_plan with the approved targets.",
                json!({
                    "paths": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "Absolute worktree paths" },
                    "allow_dirty": { "type": "boolean", "description": "Allow removing worktrees with uncommitted changes (saved as a patch first)" }
                }),
            )
        },
        read(
            "plan_process_action",
            "Plan acting on processes",
            "Plan an action on one process (pid with signal term/kill/stop/cont, tree=true for its descendants too), on a list of processes (pids with signal), on a whole consumer group (group key from get_status or diagnose), or on an agent session (session id from list_sessions: its processes, the agent itself only with include_agent=true), with action quit, force_quit, pause, resume, lower_priority, stop_builds or restart (restart is offered only where the plan says so). Changes nothing. Returns a plan_id, what would happen to each process, and why anything is refused (protected processes, including this agent's own app and terminal, are never acted on). Show the plan to the user; to carry it out, call execute_plan with the plan_id and the approved targets (all ready targets for the whole action). Each process is re-checked by its start time, so a reused pid is skipped.",
            json!({
                "pid": { "type": "integer", "minimum": 2, "description": "One process, instead of group" },
                "pids": { "type": "array", "items": { "type": "integer", "minimum": 2 }, "minItems": 1, "maxItems": 500, "description": "Several processes, each on its own with signal (no descendants): what fsmonitor_sprawl and removed_directory_processes findings offer" },
                "signal": { "type": "string", "enum": ["term", "kill", "stop", "cont"], "description": "With pid (default term)" },
                "tree": { "type": "boolean", "description": "With pid: its descendants too, deepest first" },
                "group": { "type": "string", "description": "A consumer group key, instead of pid" },
                "session": { "type": "string", "description": "A session id from list_sessions, instead of pid or group" },
                "include_agent": { "type": "boolean", "description": "With session: the agent's own process too" },
                "action": { "type": "string", "enum": ["quit", "force_quit", "pause", "resume", "lower_priority", "stop_builds", "restart"], "description": "With group or session" }
            }),
        ),
        read(
            "list_findings",
            "Watch findings",
            "What Mulchie's watch noticed: leftover, runaway, stopped, exposed or oddly placed processes, and problems with Mulchie's own setup. These are observations from heuristics, not verdicts and not malware detection; each says why it was raised, the evidence, and suggested next calls. Most severe first; dismissed ones are left out unless include_dismissed=true.",
            json!({
                "severity": { "type": "string", "enum": ["info", "low", "medium", "high"], "description": "Minimum severity" },
                "kind": { "type": "string", "description": "Only this finding kind, e.g. runaway_cpu" },
                "include_dismissed": { "type": "boolean" }
            }),
        ),
        read(
            "list_issues",
            "Recurring performance issues",
            "Performance and hygiene findings grouped into issues across processes and engine restarts: the same runaway command, memory leak, leftover process, low-memory spell or session over its budget, counted each time it appears (occurrences), with first_seen_unix and last_seen_unix and the user's decision (status). Unresolved ones (open and regressed) unless status is given; status=all lists every one. Active ones first. Use it to answer what keeps going wrong on this machine, not only what is wrong now. An issue is a record from heuristics, never a verdict.",
            json!({
                "status": { "type": "string", "enum": ["open", "resolved", "regressed", "ignored", "all"] },
                "kind": { "type": "string", "description": "Only this finding kind, e.g. runaway_cpu" }
            }),
        ),
        read(
            "list_timings",
            "Build and test timings",
            "How long builds and tests took, newest first: every command run with `mulchie run` and every build slot released with a duration_ms, with its exit code, workspace, branch, commit and the agent session it ran in. Use it to see whether a build got slower and since when; a build_slower finding (list_findings) names the commits in between. A record only; nothing acts on it.",
            json!({
                "workspace": { "type": "string", "maxLength": 4096, "description": "Only runs in this workspace (absolute path of the checkout's top directory)" },
                "command": { "type": "string", "maxLength": 1024, "description": "Only commands that contain this, e.g. cargo test" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "At most this many (default 50)" }
            }),
        ),
        read(
            "list_dev_servers",
            "Dev servers, run by run",
            "A profile of each project's dev server (next dev, vite, rails s, cargo run of a web app: a long-running process in a workspace that listens on a TCP port), one entry per run, newest first: its command, ports, workspace, branch, commit and agent session, the time to start listening (an upper bound, only as exact as the watch interval; see listen_uncertainty_ms), the memory it settled at over minutes 2 to 5, the memory slope in MB per hour, peak CPU and whether it is still running or exited. Use it after changing an app to see whether its dev server got slower to start or heavier; a dev_server_slow_start or dev_server_heavier finding (list_findings) names the commits in between. A record only; nothing acts on it.",
            json!({
                "workspace": { "type": "string", "maxLength": 4096, "description": "Only runs in this workspace (absolute path of the checkout's top directory)" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "At most this many (default 50)" }
            }),
        ),
        read(
            "list_endpoints",
            "Endpoints of local apps (traces)",
            "The endpoints of apps in local development that send OpenTelemetry traces to Mulchie (otel.enabled on; OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318): per service, each operation's count, errors and p50/p95/p99 over the last minutes, its usual p95 and error rate, whether it is slower or failing more than usual, and where the service runs (workspace, commit, the agent session that moved HEAD). Also whether the receiver is listening and what it dropped. Use it after changing an app's code to see whether an endpoint got slower; an endpoint_slower or endpoint_errors finding (list_findings) names the commits in between. A record only; nothing acts on it.",
            json!({
                "service": { "type": "string", "maxLength": 256, "description": "Only this service (its service.name)" },
                "minutes": { "type": "integer", "minimum": 1, "maximum": 1440, "description": "Figures over the last this many minutes (default 15, the range findings compare)" }
            }),
        ),
        Tool {
            name: "get_issue",
            title: "One issue",
            description: "One issue from list_issues by id, with its latest finding id (look the finding up with list_findings while active is true).",
            props: json!({
                "id": { "type": "string", "description": "The 16-hex-digit issue id from list_issues" }
            }),
            required: &["id"],
            read_only: true,
            destructive: false,
            idempotent: true,
        },
        read(
            "list_sessions",
            "Agent sessions",
            "Agent sessions: each agent process and everything it started, running first, with CPU cores, memory, process count, build slots and runtime, the workspace, and whether its limits are enforced here (limits, in words). Changes nothing. get_session shows one in detail.",
            json!({}),
        ),
        Tool {
            required: &["id"],
            ..read(
                "get_session",
                "One agent session",
                "One session: its processes (command lines redacted), budget breaches, what Mulchie paused, and whether its limits are enforced here (session.limits in words, from enforced and not_enforced_reason). With events=true, also its activity record, oldest first: pass next_since back as since for newer events, or use tail and then before=prev_before to read backwards. limit_action events say what a cap did (outcome, cap, reason when refused); events with unbound=true came from a caller other than the session's own client. Changes nothing. To stop or pause it, use plan_process_action with session.",
                json!({
                    "id": { "type": "string", "description": "A session id from list_sessions, s-<start time>-<pid>" },
                    "events": { "type": "boolean", "description": "Include the activity record" },
                    "since": { "type": "integer", "minimum": 0, "description": "With events: only events after this seq" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "With events: at most this many (default 200)" },
                    "tail": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "With events: the last N events instead (not with since); page back with before" },
                    "before": { "type": "integer", "minimum": 1, "description": "With events: only events below this seq; pass prev_before from the last page (null there means the start of the record)" }
                }),
            )
        },
        read(
            "limits_status",
            "Session budgets",
            "Whether session budgets only report or act (report_only, enforcing, and not_enforcing in words with not_enforcing_reason), the budgets, sessions over a cap and what was done, sessions hogging the machine, and processes Mulchie paused (paused_left: paused by an earlier engine and not resumed; resume them with plan_process_action). paused_list_unreadable lists findings that Mulchie could not read its list of paused processes: some may still be stopped. memory_guard is the machine-wide memory guard: its action (off, notify, stop), whether this engine enforces it, whether memory is low now, would_close (what it would close next) and closings (what it closed and why); swap filling up counts as low memory. runaway is about commands that keep starting themselves (a build script that calls itself): chains running now (command, cwd, depth, processes, root_pid), stoppings (what Mulchie froze and killed) and remembered (commands check_command warns about for now). Changes nothing.",
            json!({}),
        ),
        read(
            "list_updates",
            "Available updates",
            "The engine's last update check (Mulchie itself, agent tools, Homebrew, and advisories for lockfile packages when turned on) and the update findings it raised. packages lists each package (package, installed, latest, source, command: what the user may run; Mulchie runs nothing); unknown_versions says where an unknown installed version was looked for; homebrew says why Homebrew was not checked, when it was not. Changes nothing; check_updates asks for a new check.",
            json!({}),
        ),
        read(
            "list_deploys",
            "Production deploys",
            "Recent production deploys from the providers the user connected (Vercel, Sentry, PostHog), newest first: id, commit sha, time, metrics (Vercel build_duration, Sentry p95 of transactions, PostHog lcp_p75 and inp_p75, in ms) and commits: the moves of HEAD this machine recorded between the previous deploy and this one, each with session_id and agent, or made: made_elsewhere when this machine never saw it. A production_slower finding (list_findings) says when a deploy made a number worse. status says whether each provider is on and how its last poll went. Changes nothing and contacts nothing.",
            json!({
                "provider": { "type": "string", "enum": ["vercel", "sentry", "posthog"], "description": "Only this provider" }
            }),
        ),
        Tool {
            required: &["command"],
            ..read(
                "check_command",
                "Check a command against the guard rules",
                "Ask Mulchie's guard rules about a shell command before running it: allow, warn or block, with the reason and every rule that matched, and build advice while heavy work is not advised. Rule runaway_repeat means this command, in this directory, was just seen starting itself over and over: do not run it again until what calls it is fixed. Records nothing and runs nothing.",
                json!({
                    "command": { "type": "string", "maxLength": 65536, "description": "The shell command line" },
                    "cwd": { "type": "string", "description": "The directory it would run in (default: this server's)" }
                }),
            )
        },
        Tool {
            name: "report_feedback",
            title: "Report a problem to Mulchie",
            description: "Tell Mulchie about a problem you hit, so the user can fix it: a Mulchie tool that failed or answered wrongly, advice or a recommendation that was wrong or useless, a finding or guard rule that fired on something ordinary, a real problem Mulchie did not notice or act on, work it blocked or slowed without reason, a slow or broken environment, or something Mulchie should do and does not. Give a summary of one or two sentences and, in details, what you did, what you expected and what happened (error text included). The report is saved in a private file on this machine with the machine's state at that moment (health, CPU, load, memory, disk); secrets in the text are hidden and nothing is sent anywhere. It works even when the engine is not running. Report once per problem, then carry on.",
            props: json!({
                "summary": { "type": "string", "description": "One or two sentences: what happened" },
                "category": { "type": "string", "enum": mulchie_core::feedback::Category::ALL, "description": "bug: Mulchie failed. wrong_advice: its advice or diagnosis was wrong. false_positive: a finding or guard rule fired on something ordinary. missed: it did not notice or act on a real problem. blocked: it got in the way of wanted work. slow: the machine or a tool was slow. environment: a problem that is not Mulchie's doing. idea: something it should do. other (default)." },
                "severity": { "type": "string", "enum": mulchie_core::feedback::Severity::ALL, "description": "low: a nuisance. medium (default): cost time. high: stopped the work or risked losing something." },
                "details": { "type": "string", "description": "What you did, what you expected, what happened, error text" },
                "tool": { "type": "string", "description": "The Mulchie tool or command this is about, if any" },
                "cwd": { "type": "string", "description": "The directory you work in (default: this server's)" }
            }),
            required: &["summary"],
            read_only: false,
            destructive: false,
            idempotent: false,
        },
        read(
            "list_feedback",
            "List feedback reports",
            "The feedback saved on this machine, newest first: each report's id, time, category, severity, summary, details, who sent it and the machine's state then. Use it to see what agents ran into, or to check whether a problem was already reported.",
            json!({ "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "How many (default 20)" } }),
        ),
        Tool {
            required: &["pid"],
            ..read(
                "inspect_process",
                "Inspect a process",
                "Everything known about one process, read now: name, executable, command line (secrets redacted), working directory, workspace, consumer group, parents and children, age, CPU and memory, listening ports (from the last watch run), code signature where checked, whether it is protected, and its findings.",
                json!({ "pid": { "type": "integer", "minimum": 0 } }),
            )
        },
        read(
            "plan_worktree_sweep",
            "Plan sweeping idle agent worktrees",
            "Plan removing every agent worktree idle past the configured window, and every clean agent worktree whose branch is merged (also by squash merge, or with its remote branch deleted) and unchanged for 6 hours, however recently it was used before that. Changes nothing. Uncommitted work would be saved as a patch, ignored non-cache files archived, a detached HEAD kept on a backup/<name> branch, and branches are never deleted. Returns a plan_id; show the plan to the user, then call execute_plan with the approved targets.",
            json!({}),
        ),
        Tool {
            name: "execute_plan",
            title: "Execute approved plan items",
            description: "Carry out items from a plan made by plan_cache_cleanup, plan_worktree_removal, plan_worktree_sweep or plan_process_action on this server. Plans are saved, so a restarted server still has them. items must be targets of ready items in that plan; anything else is refused. Only call this after the user has seen the plan and approved these items. Each item is re-checked just before it runs and skipped if anything changed. The result lists what was done, what was skipped and why, every backup with its path, and how to restore. A long run stops starting items after about 4 minutes and returns partial=true with the remaining targets, still under the same plan_id: call execute_plan again with them to continue. A plan can be executed once and expires after 30 minutes.",
            props: json!({
                "plan_id": { "type": "string", "description": "From the plan tool's result" },
                "items": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "Targets of the approved ready items" }
            }),
            required: &["plan_id", "items"],
            read_only: false,
            destructive: true,
            idempotent: false,
        },
        Tool {
            name: "prune_cache",
            title: "Prune a package manager cache",
            description: "Run a package manager's own prune command for one cache key from disk_breakdown or diagnose (npm, bun, pnpm, yarn, uv, pip, homebrew, go, simulators, tart). Without execute=true it only shows the cache, its size and what pruning does; show that to the user and call again with execute=true only if they agree. execute=true is refused unless this server showed that preview in the last 30 minutes, and each preview allows one prune. The package manager re-downloads anything it needs later. Refused while that tool writes its cache (`bun install`, `pnpm add`, `tart pull`); a dev server or `bun run` does not hold it back.",
            props: json!({
                "key": { "type": "string", "description": "The cache key" },
                "execute": { "type": "boolean", "description": "Prune, instead of only showing what would be pruned" }
            }),
            required: &["key"],
            read_only: false,
            destructive: true,
            idempotent: false,
        },
        Tool {
            name: "dismiss_finding",
            title: "Dismiss or restore a finding",
            description: "Hide a finding the user has looked at and does not want to see again, for days (default 30), or show it again with undo=true. Saved in Mulchie's config. Ask the user first; it changes nothing on the machine. An id that is not a current or dismissed finding is refused with the closest ids, unless force=true (to hide one that is not showing yet).",
            props: json!({
                "id": { "type": "string", "description": "The finding id from list_findings or diagnose" },
                "days": { "type": "integer", "minimum": 1, "maximum": 3650 },
                "undo": { "type": "boolean", "description": "Show a dismissed finding again" },
                "force": { "type": "boolean", "description": "Dismiss an id that is not a current finding" }
            }),
            required: &["id"],
            read_only: false,
            destructive: false,
            idempotent: true,
        },
        Tool {
            name: "resolve_issue",
            title: "Resolve, ignore or reopen an issue",
            description: "Mark an issue resolved (the user says it is fixed; if it appears again it becomes regressed and the user is told), ignored (still counted, never reported again) or open again. Ask the user first; it changes nothing on the machine.",
            props: json!({
                "id": { "type": "string", "description": "The issue id from list_issues" },
                "action": { "type": "string", "enum": ["resolve", "ignore", "reopen"] }
            }),
            required: &["id", "action"],
            read_only: false,
            destructive: false,
            idempotent: true,
        },
        Tool {
            name: "check_updates",
            title: "Check for updates now",
            description: "Ask the engine to check for updates now. It runs in the background on the engine; call list_updates after a minute for the result. Refused when update checks are off (updates.check), which only the user should change. Contacts GitHub, npm and, when advisories are on, OSV.dev from the engine.",
            props: json!({}),
            required: &[],
            read_only: false,
            destructive: false,
            idempotent: true,
        },
        Tool {
            name: "check_integrations",
            title: "Poll connected providers now",
            description: "Ask the engine to poll every provider the user connected (Vercel, Sentry, PostHog) now instead of at its next interval. It runs in the background; call list_deploys after a minute. Refused when no provider is on, in a build without network support, or within a minute of the last poll. Sends authenticated read requests from the engine to those providers' own API hosts only.",
            props: json!({}),
            required: &[],
            read_only: false,
            destructive: false,
            idempotent: true,
        },
        Tool {
            name: "acquire_build_slot",
            title: "Join the build queue",
            description: "Join the machine-wide build queue before heavy work. Call it, then keep calling it with the returned ticket (every few seconds) until granted is true; then run with the returned job count. A granted slot lasts ttl_secs (default 900, at most 3600): for a longer build, call again with the same ticket before ttl_secs passes to renew it, or the slot expires and goes to someone else. Always call release_build_slot as soon as the work ends; slots this server still holds are released when it exits.",
            props: json!({
                "label": { "type": "string", "description": "What the slot is for, shown to the user" },
                "ticket": { "type": "integer", "minimum": 1, "description": "The ticket from an earlier call: poll or renew" },
                "ttl_secs": { "type": "integer", "minimum": 1, "maximum": 3600, "description": "How long the slot lasts without renewal (default 900, at most 3600; renew for longer work)" }
            }),
            required: &[],
            read_only: false,
            destructive: false,
            idempotent: false,
        },
        Tool {
            name: "release_build_slot",
            title: "Leave the build queue",
            description: "Release a build slot or leave the queue. Call it as soon as the heavy work ends. Send how the work went (duration_ms, exit_code, command, cwd) so Mulchie can record the timing and notice when this build gets slower (list_timings); the command is redacted before it is stored.",
            props: json!({
                "ticket": { "type": "integer", "minimum": 1 },
                "duration_ms": { "type": "integer", "minimum": 0, "maximum": 604800000u64, "description": "How long the command ran, in milliseconds (not the wait for the slot)" },
                "exit_code": { "type": "integer", "minimum": -2147483648i64, "maximum": 2147483647, "description": "The command's exit code; only runs with 0 count toward its usual time" },
                "command": { "type": "string", "maxLength": 4096, "description": "The command line that ran" },
                "cwd": { "type": "string", "maxLength": 4096, "description": "The absolute directory it ran in" }
            }),
            required: &["ticket"],
            read_only: false,
            destructive: false,
            idempotent: true,
        },
    ];
    v
}

/// Build-slot tools: allowed in read-only mode (the read-only token may take
/// TTL leases).
const SLOT_TOOLS: [&str; 2] = ["acquire_build_slot", "release_build_slot"];
/// Adds a line to Mulchie's own feedback file and changes nothing else.
const FEEDBACK_TOOL: &str = "report_feedback";

/// Tools offered in read-only mode: those that change nothing, build slots
/// and feedback.
/// An issue id: 16 hex digits.
pub fn check_issue_id(id: &str) -> Result<(), String> {
    if id.len() == 16 && id.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err("id is a 16-hex-digit issue id from list_issues".into())
    }
}

pub fn allowed(tool: &Tool, read_only: bool) -> bool {
    !read_only || tool.read_only || SLOT_TOOLS.contains(&tool.name) || tool.name == FEEDBACK_TOOL
}

// ------------------------------------------------------------ validation

/// The longest string argument, unless the property's `maxLength` says
/// otherwise (paths, ids and keys are far shorter).
pub const MAX_STRING_ARG: usize = 4096;
/// The most items in an array argument, unless `maxItems` says otherwise.
/// One call that names more than this is refused, not truncated: a plan over
/// thousands of paths would keep the engine running git for minutes.
pub const MAX_ARRAY_ARG: usize = 500;

/// Check arguments against the small schema subset the tools use.
pub fn validate(schema: &Value, args: &Map<String, Value>) -> Result<(), String> {
    let props = schema["properties"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (k, v) in args {
        let Some(p) = props.get(k) else {
            let known: Vec<&str> = props.keys().map(String::as_str).collect();
            return Err(if known.is_empty() {
                format!("unknown argument `{k}`: this tool takes no arguments")
            } else {
                format!(
                    "unknown argument `{k}`; expected one of: {}",
                    known.join(", ")
                )
            });
        };
        check_value(k, p, v)?;
    }
    for r in schema["required"].as_array().into_iter().flatten() {
        let r = r.as_str().unwrap_or("");
        if !args.contains_key(r) {
            return Err(format!("missing required argument `{r}`"));
        }
    }
    Ok(())
}

fn check_value(k: &str, p: &Value, v: &Value) -> Result<(), String> {
    match p["type"].as_str().unwrap_or("") {
        "string" => {
            let s = v.as_str().ok_or(format!("`{k}` must be a string"))?;
            let max = p["maxLength"].as_u64().unwrap_or(MAX_STRING_ARG as u64);
            if s.len() as u64 > max {
                return Err(format!("`{k}` must be at most {max} bytes"));
            }
            if s.contains('\0') {
                return Err(format!("`{k}` must not contain a NUL byte"));
            }
            if let Some(e) = p["enum"].as_array() {
                if !e.iter().any(|x| x == s) {
                    let opts: Vec<&str> = e.iter().filter_map(Value::as_str).collect();
                    return Err(format!("`{k}` must be one of: {}", opts.join(", ")));
                }
            }
        }
        "boolean" => {
            v.as_bool().ok_or(format!("`{k}` must be true or false"))?;
        }
        "integer" => {
            let n = v.as_i64().ok_or(format!("`{k}` must be a whole number"))?;
            if let Some(m) = p["minimum"].as_i64() {
                if n < m {
                    return Err(format!("`{k}` must be at least {m}"));
                }
            }
            if let Some(m) = p["maximum"].as_i64() {
                if n > m {
                    return Err(format!("`{k}` must be at most {m}"));
                }
            }
        }
        "array" => {
            let a = v.as_array().ok_or(format!("`{k}` must be an array"))?;
            if let Some(m) = p["minItems"].as_u64() {
                if (a.len() as u64) < m {
                    return Err(format!("`{k}` needs at least {m} item(s)"));
                }
            }
            let max = p["maxItems"].as_u64().unwrap_or(MAX_ARRAY_ARG as u64);
            if a.len() as u64 > max {
                return Err(format!(
                    "`{k}` takes at most {max} item(s) per call; split the request"
                ));
            }
            for (i, x) in a.iter().enumerate() {
                check_value(&format!("{k}[{i}]"), &p["items"], x)?;
            }
        }
        _ => {}
    }
    Ok(())
}

// ------------------------------------------------------------------ plans

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanKind {
    Caches,
    Worktrees,
    Sweep,
    Process,
}

impl PlanKind {
    fn route(self) -> &'static str {
        match self {
            PlanKind::Caches => "/v1/clean",
            PlanKind::Worktrees => "/v1/worktree/remove",
            PlanKind::Sweep => "/v1/sweep",
            PlanKind::Process => "/v1/process/execute",
        }
    }

    fn key(self) -> &'static str {
        match self {
            PlanKind::Caches => "caches",
            PlanKind::Worktrees => "worktrees",
            PlanKind::Sweep => "sweep",
            PlanKind::Process => "process",
        }
    }

    fn from_key(k: &str) -> Option<Self> {
        Some(match k {
            "caches" => PlanKind::Caches,
            "worktrees" => PlanKind::Worktrees,
            "sweep" => PlanKind::Sweep,
            "process" => PlanKind::Process,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            PlanKind::Caches => "delete build caches",
            PlanKind::Worktrees => "remove worktrees",
            PlanKind::Sweep => "sweep idle agent worktrees",
            PlanKind::Process => "act on processes",
        }
    }
}

#[derive(Clone)]
struct StoredPlan {
    kind: PlanKind,
    /// Unix seconds when the plan was shown (or when a partial execution
    /// put the rest of it back).
    created_unix: u64,
    items: Vec<Value>,
    /// Carried out whole or not at all: a group or tree action, whose
    /// parts (a restart's quit, a parent's children) belong together.
    whole: bool,
}

impl StoredPlan {
    fn to_json(&self) -> Value {
        json!({ "kind": self.kind.key(), "created_unix": self.created_unix,
                "items": self.items, "whole": self.whole })
    }

    fn from_json(v: &Value) -> Option<Self> {
        Some(StoredPlan {
            kind: PlanKind::from_key(v["kind"].as_str()?)?,
            created_unix: v["created_unix"].as_u64()?,
            items: v["items"].as_array()?.clone(),
            whole: v["whole"].as_bool().unwrap_or(false),
        })
    }

    fn expired(&self, now: u64) -> bool {
        now.saturating_sub(self.created_unix) > PLAN_TTL.as_secs()
    }
}

/// Plans shown by this server, by id. Execution needs one of these. Kept in
/// memory and, for a server started by `mulchie mcp`, in
/// `<config dir>/mcp-plans.json` (mode 0600, under an `flock`), so a plan
/// survives a restart of the server between planning and executing. Each
/// plan expires [`PLAN_TTL`] after it was made and runs once.
#[derive(Default)]
pub struct Plans {
    map: HashMap<String, StoredPlan>,
    order: Vec<String>,
    /// The saved plans file, when plans persist.
    file: Option<std::path::PathBuf>,
    /// Package caches whose prune preview this server showed, and when.
    /// `prune_cache` with `execute=true` needs one, like `execute_plan`
    /// needs a plan.
    previews: HashMap<String, Instant>,
    /// How long one `execute_plan` call starts new items before it returns
    /// what is done and keeps the rest of the plan ([`EXECUTE_BUDGET`]).
    budget: Option<Duration>,
    /// Tests: seconds added to the clock.
    #[cfg(test)]
    skew: u64,
}

/// Saved plans kept in the file across all servers; the oldest go first.
const MAX_SAVED_PLANS: usize = 256;

impl Plans {
    /// Plans saved under `paths`' config directory.
    pub fn persistent(paths: &Paths) -> Self {
        Plans {
            file: Some(paths.config_dir.join("mcp-plans.json")),
            ..Default::default()
        }
    }

    fn now(&self) -> u64 {
        #[cfg(test)]
        let skew = self.skew;
        #[cfg(not(test))]
        let skew = 0;
        mulchie_core::monitor::now_unix() + skew
    }

    fn budget(&self) -> Duration {
        self.budget.unwrap_or(EXECUTE_BUDGET)
    }

    #[cfg(test)]
    pub fn set_budget(&mut self, d: Duration) {
        self.budget = Some(d);
    }

    /// Read-modify-write the saved plans under an exclusive lock. Errors
    /// leave the file alone; the in-memory copy still works.
    fn with_file<T>(&self, f: impl FnOnce(&mut Map<String, Value>) -> T) -> Option<T> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let file = self.file.as_ref()?;
        let dir = file.parent()?;
        mulchie_core::config::create_private_dir(dir).ok()?;
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join("mcp-plans.lock"))
            .ok()?;
        // SAFETY: flock on a file descriptor we own; released when `lock` drops.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return None;
        }
        let mut saved: Map<String, Value> = std::fs::read(file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let now = self.now();
        saved.retain(|_, v| StoredPlan::from_json(v).is_some_and(|p| !p.expired(now)));
        let out = f(&mut saved);
        while saved.len() > MAX_SAVED_PLANS {
            let oldest = saved
                .iter()
                .min_by_key(|(_, v)| v["created_unix"].as_u64().unwrap_or(0))
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => saved.remove(&k),
                None => break,
            };
        }
        let data = serde_json::to_vec(&Value::Object(saved)).ok()?;
        mulchie_core::config::write_atomic(file, &data, 0o600).ok()?;
        Some(out)
    }

    fn insert(&mut self, kind: PlanKind, items: Vec<Value>) -> String {
        self.insert_as(kind, items, false)
    }

    fn insert_as(&mut self, kind: PlanKind, items: Vec<Value>, whole: bool) -> String {
        let id = mulchie_core::paths::random_hex(8).unwrap_or_else(|_| {
            format!(
                "{:x}",
                Instant::now().elapsed().as_nanos() ^ self.order.len() as u128
            )
        });
        let plan = StoredPlan {
            kind,
            created_unix: self.now(),
            items,
            whole,
        };
        self.put(&id, plan);
        id
    }

    fn put(&mut self, id: &str, plan: StoredPlan) {
        let saved = plan.to_json();
        self.with_file(|m| {
            m.insert(id.to_string(), saved);
        });
        self.map.insert(id.to_string(), plan);
        self.order.retain(|x| x != id);
        self.order.push(id.to_string());
        while self.order.len() > MAX_PLANS {
            let old = self.order.remove(0);
            self.map.remove(&old);
        }
    }

    /// Take a plan out to execute it: from memory, or from the saved file
    /// (a plan another run of this server showed). Either way it is gone
    /// from both, so it runs once.
    fn take(&mut self, id: &str) -> Option<StoredPlan> {
        self.order.retain(|x| x != id);
        let mem = self.map.remove(id);
        let saved = self
            .with_file(|m| m.remove(id))
            .flatten()
            .and_then(|v| StoredPlan::from_json(&v));
        mem.or(saved)
    }

    fn previewed(&mut self, key: &str) {
        self.previews.retain(|_, at| at.elapsed() <= PLAN_TTL);
        if self.previews.len() < MAX_PLANS {
            self.previews.insert(key.to_string(), Instant::now());
        }
    }

    /// Use up the preview of `key`; false when none was shown in the last
    /// [`PLAN_TTL`].
    fn take_preview(&mut self, key: &str) -> bool {
        self.previews
            .remove(key)
            .is_some_and(|at| at.elapsed() <= PLAN_TTL)
    }

    #[cfg(test)]
    pub fn age_all(&mut self, by: Duration) {
        self.skew += by.as_secs();
        for at in self.previews.values_mut() {
            *at -= by;
        }
    }
}

fn item_label(i: &Value) -> String {
    match i["repo_name"].as_str() {
        Some(r) => format!("{r} › {}", i["name"].as_str().unwrap_or("")),
        None => i["name"].as_str().unwrap_or("").to_string(),
    }
}

/// Store a plan and present it to the model.
fn present(plans: &mut Plans, kind: PlanKind, plan: Value, read_only: bool) -> Value {
    let items: Vec<Value> = plan["items"].as_array().cloned().unwrap_or_default();
    let ready: Vec<Value> = items
        .iter()
        .filter(|i| i["ready"] == true)
        .map(|i| {
            json!({
                "target": i["target"],
                "what": item_label(i),
                "size": human_bytes(i["bytes"].as_u64().unwrap_or(0)),
                "bytes": i["bytes"],
                "branch": i["branch"],
                "idle_days": i["idle_days"],
                "uncommitted_files": i["dirty_files"],
                "verdict": i["verdict"],
                "would_back_up": i["would_backup"],
                // Set when this target was skipped at least twice in a row
                // before: tell the user, it may fail the same way again.
                "failed_before": i["past_failures"],
            })
        })
        .collect();
    let not_ready: Vec<Value> = items
        .iter()
        .filter(|i| i["ready"] != true)
        .map(|i| json!({ "target": i["target"], "reason": i["reason"], "detail": i["verdict"] }))
        .collect();
    let ready_bytes = plan["ready_bytes"].as_u64().unwrap_or(0);
    let mut out = json!({
        "kind": kind.name(),
        "ready": ready,
        "not_ready": not_ready,
        "ready_count": ready.len(),
        "ready_size": human_bytes(ready_bytes),
        "ready_bytes": ready_bytes,
    });
    if ready.is_empty() {
        out["next"] = json!("Nothing in this plan is ready, so there is nothing to execute.");
    } else if read_only {
        out["next"] = json!("This server is read-only, so the plan cannot be executed here. Show it to the user; they can run it with the mulchie CLI (`mulchie clean` or `mulchie sweep`) or a read-write MCP server.");
    } else {
        let id = plans.insert(kind, items);
        out["plan_id"] = json!(id);
        out["expires_in_secs"] = json!(PLAN_TTL.as_secs());
        out["next"] = json!("Show the user this plan (what, size, what would be backed up). To carry out the items they approve, call execute_plan with this plan_id and items set to their targets. Each item is re-checked just before it runs.");
    }
    out
}

/// Why a process plan cannot be carried out, in the core's words: its
/// `reason`/`blocked` text, its detail, or the refusal code and the verdicts of
/// the items that are not ready.
pub fn blocked_reason(plan: &Value) -> Option<String> {
    for k in ["reason", "blocked"] {
        if let Some(r) = plan[k].as_str().filter(|r| !r.is_empty()) {
            return Some(r.to_string());
        }
    }
    let refused = plan["refused"].as_str();
    let verdicts: Vec<&str> = plan["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["ready"] != true)
        .filter_map(|i| i["verdict"].as_str().or(i["reason"].as_str()))
        .collect();
    match (refused, plan["detail"].as_str().filter(|d| !d.is_empty())) {
        (Some(code), Some(d)) => Some(format!("{d} [{code}]")),
        (Some(code), None) if !verdicts.is_empty() => {
            Some(format!("{} [{code}]", verdicts.join("; ")))
        }
        (Some(code), None) => Some(code.to_string()),
        (None, _) if !verdicts.is_empty() => Some(verdicts.join("; ")),
        _ => None,
    }
}

/// Store a process plan and present it.
fn present_process(plans: &mut Plans, plan: Value, read_only: bool) -> Value {
    let items: Vec<Value> = plan["items"].as_array().cloned().unwrap_or_default();
    let ready: Vec<Value> = items
        .iter()
        .filter(|i| i["ready"] == true)
        .map(|i| json!({ "target": i["target"], "what": i["name"], "verdict": i["verdict"] }))
        .collect();
    let not_ready: Vec<Value> = items
        .iter()
        .filter(|i| i["ready"] != true)
        .map(|i| json!({ "target": i["target"], "reason": i["reason"], "detail": i["verdict"] }))
        .collect();
    let mut out = json!({
        "kind": PlanKind::Process.name(),
        "target": plan["target"],
        "name": plan["name"],
        "action": plan["action"],
        "detail": plan["detail"],
        "affected": plan["affected"],
        "ready": ready,
        "not_ready": not_ready,
        "ready_count": ready.len(),
    });
    for k in ["refused", "blocked", "reason", "restart"] {
        if !plan[k].is_null() {
            out[k] = plan[k].clone();
        }
    }
    if ready.is_empty() || plan["ready"] == false {
        // Not an error: a blocked plan (protected, or one of this agent's
        // own ancestors) says why, and that is the answer to show.
        let why = blocked_reason(&plan);
        out["next"] = json!(match why {
            Some(w) => format!("Nothing in this plan can be done: {w}. Tell the user why; there is nothing to execute."),
            None => "Nothing in this plan can be done (see detail), so there is nothing to execute.".into(),
        });
    } else if read_only {
        out["next"] = json!("This server is read-only, so the plan cannot be executed here. Show it to the user; they can carry it out with `mulchie signal` or `mulchie group`, or through a read-write MCP server.");
    } else {
        // More than one ready target means a group or a tree: all or none.
        let whole = ready.len() > 1;
        let id = plans.insert_as(PlanKind::Process, items, whole);
        if whole {
            out["all_or_nothing"] = json!(true);
        }
        out["plan_id"] = json!(id);
        out["expires_in_secs"] = json!(PLAN_TTL.as_secs());
        out["next"] = json!("Show the user what would happen to each affected process. If they agree, call execute_plan with this plan_id and items set to the ready targets (all of them for the whole action). Each process is re-checked by its start time first.");
    }
    out
}

/// How to get back what a done result removed.
fn restore_hint(result: &Value, item: Option<&Value>) -> Option<String> {
    if result["status"] != "done" {
        return None;
    }
    let target = result["target"].as_str().unwrap_or("");
    let backups = result["backups"].as_array().cloned().unwrap_or_default();
    let of = |kind: &str| {
        backups
            .iter()
            .find(|b| b["kind"] == kind)
            .and_then(|b| b["location"].as_str())
            .map(String::from)
    };
    Some(match result["action"].as_str().unwrap_or("") {
        "delete_cache" => "Nothing to restore: a build cache, recreated by the next build.".into(),
        "prune_worktree" => {
            "Nothing to restore: only git's record of a worktree whose directory was already gone."
                .into()
        }
        "signal" => {
            let sig = item
                .and_then(|i| i["request"]["signal"].as_str())
                .unwrap_or("");
            match sig {
                "stop" => format!("Paused, not ended: plan_process_action with pid and signal=cont resumes {target}."),
                "cont" => "Nothing to restore: the process was resumed.".into(),
                _ => "A signalled process cannot be brought back; start the program again if it is needed.".into(),
            }
        }
        "renice" => "Lower priority lasts until the process ends; nothing else changed.".into(),
        "reopen_app" => "The app was opened again.".into(),
        "remove_worktree" => {
            let branch =
                of("branch").or_else(|| item.and_then(|i| i["branch"].as_str()).map(String::from));
            let mut s = match branch {
                Some(b) => format!(
                    "From the repository, run `git worktree add {} {}`",
                    q(target),
                    q(&b)
                ),
                None => format!(
                    "From the repository, run `git worktree add {} {}`",
                    q(target),
                    q(item.and_then(|i| i["head"].as_str()).unwrap_or("<commit>"))
                ),
            };
            if let Some(p) = of("patch") {
                s.push_str(&format!(
                    ", then `git -C {} apply {}` for the uncommitted changes",
                    q(target),
                    q(&p)
                ));
            }
            if let Some(a) = of("ignored_archive") {
                s.push_str(&format!(
                    ", then `tar -xzf {} -C {}` for the ignored files",
                    q(&a),
                    q(target)
                ));
            }
            s.push('.');
            s
        }
        _ => return None,
    })
}

fn execute(api: &dyn Api, plans: &mut Plans, a: &Map<String, Value>) -> ToolResult {
    let id = a.get("plan_id").and_then(Value::as_str).unwrap_or("");
    let Some(plan) = plans.take(id) else {
        return Err(format!(
            "no plan {id:?}: a plan can be executed once, within 30 minutes of being made; make a new plan with plan_cache_cleanup, plan_worktree_removal, plan_worktree_sweep or plan_process_action"
        ));
    };
    if plan.expired(plans.now()) {
        return Err(
            "that plan is more than 30 minutes old; make a new one so it reflects the machine now"
                .into(),
        );
    }
    let wanted: Vec<&str> = a
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut chosen: Vec<Value> = Vec::new();
    for t in &wanted {
        let Some(item) = plan.items.iter().find(|i| i["target"] == *t) else {
            plans.put(id, plan);
            return Err(format!(
                "{t} is not in plan {id}; only targets listed in its ready items can be executed"
            ));
        };
        if item["ready"] != true {
            let why = item["verdict"].as_str().unwrap_or("").to_string();
            plans.put(id, plan);
            return Err(format!(
                "{t} was not ready in the plan ({why}), so it cannot be executed"
            ));
        }
        if !chosen.iter().any(|c| c["target"] == *t) {
            chosen.push(item.clone());
        }
    }
    if plan.whole {
        let ready = plan.items.iter().filter(|i| i["ready"] == true).count();
        if chosen.len() != ready {
            plans.put(id, plan);
            return Err(format!(
                "plan {id} is a group or tree action and is carried out whole: pass all {ready} ready targets, or none. Part of it (a restart without its quit, a parent without its children) is not what the user reviewed; make a new plan for a smaller action."
            ));
        }
    }
    // From here the plan is used: whatever happens, a retry needs a new one
    // (except for the items a partial run hands back below).
    let check = "It may have acted on some items: check get_status or the mulchie://actions resource before anything else. This plan has been used; make a new plan if more is needed.";
    // A group or tree goes in one call; anything else one item per call, so
    // the run can stop between items before a timeout.
    let batches: Vec<Vec<Value>> = if plan.whole || plan.kind == PlanKind::Process {
        vec![chosen.clone()]
    } else {
        chosen.iter().map(|c| vec![c.clone()]).collect()
    };
    let started = Instant::now();
    let budget = plans.budget();
    let mut results: Vec<Value> = Vec::new();
    let mut sent = 0usize;
    let mut failure: Option<String> = None;
    for batch in &batches {
        if sent > 0 && started.elapsed() >= budget {
            break;
        }
        let requests: Vec<Value> = batch.iter().map(|i| i["request"].clone()).collect();
        sent += 1;
        match api.call(
            "POST",
            plan.kind.route(),
            Some(&json!({ "items": requests })),
        ) {
            Ok(Value::Array(rs)) => results.extend(rs),
            Ok(_) => {
                failure = Some(format!(
                    "Unexpected reply from the engine; this server and the engine may be different versions. {check}"
                ));
                break;
            }
            Err(e) if e.status == 0 => {
                failure = Some(format!(
                    "The engine did not answer ({}). {check}",
                    api_err(e)
                ));
                break;
            }
            Err(e) => {
                failure = Some(format!(
                    "{}. This plan has been used; make a new plan if more is needed.",
                    api_err(e)
                ));
                break;
            }
        }
    }
    let remaining: Vec<Value> = batches[sent..].iter().flatten().cloned().collect();
    if let Some(f) = failure {
        if results.is_empty() {
            return Err(f);
        }
        let done = results.iter().filter(|r| r["status"] == "done").count();
        return Err(format!(
            "{f} Before that, {done} of {} item(s) finished: {}",
            chosen.len(),
            results
                .iter()
                .map(|r| format!(
                    "{} {}",
                    r["target"].as_str().unwrap_or("?"),
                    r["status"].as_str().unwrap_or("?")
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let mut freed = 0u64;
    let mut done = 0;
    let mut out = Vec::new();
    for r in &results {
        let item = plan.items.iter().find(|i| i["target"] == r["target"]);
        if r["status"] == "done" {
            done += 1;
            freed += r["freed_bytes"].as_u64().unwrap_or(0);
        }
        out.push(json!({
            "target": r["target"],
            "status": r["status"],
            "freed": human_bytes(r["freed_bytes"].as_u64().unwrap_or(0)),
            "backups": r["backups"],
            "restore": restore_hint(r, item),
            "skip_reason": r["reason"],
            "detail": r["detail"],
        }));
    }
    let total = out.len();
    let mut reply = json!({
        "done": done,
        "skipped": total - done,
        "freed": human_bytes(freed),
        "freed_bytes": freed,
        "results": out,
        "note": "Skipped items changed after the plan was made (or failed a safety check) and were left alone. Backups are kept in Mulchie's backups directory until the user deletes them.",
    });
    if !remaining.is_empty() {
        // Hand the approved items not yet started back under the same id,
        // with a fresh expiry: the user already approved them.
        let targets: Vec<Value> = remaining.iter().map(|i| i["target"].clone()).collect();
        let rest = StoredPlan {
            kind: plan.kind,
            created_unix: plans.now(),
            items: remaining,
            whole: false,
        };
        plans.put(id, rest);
        reply["partial"] = json!(true);
        reply["plan_id"] = json!(id);
        reply["remaining"] = json!(targets);
        reply["next"] = json!(format!(
            "Stopped after {}s so this call returns before a timeout; {} approved item(s) have not started. Call execute_plan again with this plan_id and items set to remaining to continue.",
            started.elapsed().as_secs(),
            targets.len()
        ));
    }
    Ok(reply)
}

// ------------------------------------------------------------------- calls

/// A tool failure the model should read.
pub type ToolResult = Result<Value, String>;

pub fn api_err(e: ApiError) -> String {
    match e.code.as_str() {
        "engine_not_running" | "engine_unreachable" => e.message,
        _ => crate::conn::describe(&e),
    }
}

/// The diagnosis, from the engine or, when none runs, a local look.
pub fn diagnosis(api: &dyn Api, read_only: bool) -> ToolResult {
    let state = api.call("GET", "/v1/state", None);
    let mut d = match state {
        Ok(st) => {
            let adv = api.call("GET", "/v1/advice", None).unwrap_or(Value::Null);
            diagnose::build(&st, &adv, Origin::Engine)
        }
        // A local look only when no engine runs; one that runs but cannot
        // be used is reported as such, not replaced by a different picture.
        Err(e) if e.code == "engine_not_running" => match api.paths() {
            Some(p) => local_diagnosis(p, &e.message),
            None => diagnose::build(&Value::Null, &Value::Null, Origin::Unavailable(&e.message)),
        },
        Err(e) if e.code == "engine_unreachable" => {
            diagnose::build(&Value::Null, &Value::Null, Origin::Unavailable(&e.message))
        }
        Err(e) => return Err(api_err(e)),
    };
    if read_only {
        strip_refused(&mut d);
    }
    Ok(d)
}

/// Whether a read-only server offers the tool `name`.
pub fn offered_read_only(name: &str) -> bool {
    tool_list()
        .iter()
        .any(|t| t.name == name && allowed(t, true))
}

/// Drop suggested tool calls a read-only server refuses, keeping the CLI
/// commands (the user can run those).
pub fn strip_refused(d: &mut Value) {
    let keep = |c: &Value| c["name"].as_str().is_some_and(offered_read_only);
    for r in d["recommendations"].as_array_mut().into_iter().flatten() {
        if !r["next_call"].is_null() && !keep(&r["next_call"]) {
            r["next_call"] = Value::Null;
        }
    }
    for f in d["findings"]["top"].as_array_mut().into_iter().flatten() {
        if let Some(calls) = f["next_calls"].as_array_mut() {
            calls.retain(keep);
        }
    }
}

/// How long a server reuses its own disk scan while no engine runs.
const LOCAL_SCAN_TTL: Duration = Duration::from_secs(15 * 60);

/// A diagnosis made in this process, for when no engine runs. The sample is
/// fresh each time. The disk scan is not: every agent has its own server,
/// and a full scan per call from each of them is itself a load on the
/// machine. So it runs at background priority, and its result is kept for
/// [`LOCAL_SCAN_TTL`].
pub fn local_diagnosis(paths: &Paths, why: &str) -> Value {
    type Kept = (std::path::PathBuf, Instant, mulchie_core::Engine);
    static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let fresh = kept
        .as_ref()
        .is_some_and(|(home, at, _)| *home == paths.home && at.elapsed() < LOCAL_SCAN_TTL);
    if !fresh {
        let engine = crate::commands::local_engine(paths, false);
        engine.run_periodic_scan();
        *kept = Some((paths.home.clone(), Instant::now(), engine));
    }
    let (_, _, engine) = kept.as_ref().expect("set above");
    if fresh {
        engine.set_snapshot(crate::commands::sample());
    }
    let st = serde_json::to_value(engine.snapshot_state()).unwrap_or(Value::Null);
    let adv = serde_json::to_value(engine.advice()).unwrap_or(Value::Null);
    diagnose::build(&st, &adv, Origin::Local(why))
}

/// The secrets map, usable even if a thread panicked holding it.
pub fn lock_secrets(
    m: &Mutex<HashMap<u64, String>>,
) -> std::sync::MutexGuard<'_, HashMap<u64, String>> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Ctx<'a> {
    pub api: &'a dyn Api,
    pub plans: &'a mut Plans,
    pub read_only: bool,
    /// Release secrets by ticket, from the lease replies. Never shown.
    pub secrets: &'a Mutex<HashMap<u64, String>>,
    /// The client's name from `initialize`, for feedback.
    pub client: Option<&'a str>,
}

/// The core's consumer groups, short, for people and models.
pub fn group_brief(g: &Value) -> Value {
    json!({
        "key": g["key"],
        "kind": g["kind"],
        "name": g["name"],
        "cpu_pct": g["cpu_pct"],
        "cpu_share_pct": g["cpu_share_pct"],
        "memory": human_bytes(g["mem_bytes"].as_u64().unwrap_or(0)),
        "mem_share_pct": g["mem_share_pct"],
        "processes": g["procs"],
        "protected": g["protected"],
        "actions": g["actions"],
    })
}

/// CPU and memory in the core's words, with the top groups for each.
pub fn consumers_brief(snap: &Value, n: usize) -> Value {
    let top = |k: &str| -> Vec<Value> {
        snap["consumers"][k]
            .as_array()
            .into_iter()
            .flatten()
            .take(n)
            .map(group_brief)
            .collect()
    };
    json!({
        "cpu": { "headline": snap["cpu_summary"]["headline"], "detail": snap["cpu_summary"]["detail"], "top": top("by_cpu") },
        "memory": { "headline": snap["mem_summary"]["headline"], "detail": snap["mem_summary"]["detail"], "top": top("by_mem") },
        "memory_note": snap["consumers"]["memory_note"],
    })
}

pub fn call_tool(cx: &mut Ctx, name: &str, a: &Map<String, Value>) -> ToolResult {
    let api = cx.api;
    let get = |p: &str| api.call("GET", p, None).map_err(api_err);
    let post = |p: &str, b: Value| api.call("POST", p, Some(&b)).map_err(api_err);
    let arg = |k: &str| a.get(k).cloned().unwrap_or(Value::Null);
    let flag = |k: &str| a.get(k).and_then(Value::as_bool).unwrap_or(false);
    match name {
        "diagnose" => diagnosis(api, cx.read_only),
        "get_status" => {
            let st = get("/v1/state")?;
            let snap = &st["snapshot"];
            Ok(json!({
                "consumers": consumers_brief(snap, 5),
                "health": st["health"],
                "sample_age_secs": st["sample_age_secs"],
                "config_error": st["config_error"],
                "low_disk": st["low_disk"],
                "forecast": st["forecast"],
                "slots": st["slots"],
                "throttled_builds": st["throttled"],
                "repeated_failures": st["failures"],
                "machine": {
                    "cpu_pct": snap["cpu_pct"], "cpu_count": snap["cpu_count"], "load": snap["load"],
                    "mem_total": snap["mem_total"], "mem_available": snap["mem_available"],
                    "swap_used": snap["swap_used"], "disk_total": snap["disk_total"], "disk_free": snap["disk_free"],
                    "read_bps": snap["read_bps"], "write_bps": snap["write_bps"],
                    "processes": snap["proc_count"], "agents": snap["agent_count"], "builds": snap["build_count"],
                },
                "recent_actions": st["actions"].as_array().map(|g| g.iter().take(10).cloned().collect::<Vec<_>>()),
            }))
        }
        "can_i_build" => get("/v1/advice"),
        "top_processes" => {
            let st = get("/v1/state")?;
            let sort = a.get("sort").and_then(Value::as_str).unwrap_or("cpu");
            let limit = a.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            let filter = a.get("workspace").and_then(Value::as_str).unwrap_or("");
            let mut procs: Vec<Value> = st["snapshot"]["top"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            procs.retain(|p| {
                filter.is_empty() || p["group"].as_str().unwrap_or("").contains(filter)
            });
            let n = |p: &Value, k: &str| p[k].as_f64().unwrap_or(0.0);
            let key = |p: &Value| match sort {
                "mem" => n(p, "mem_bytes"),
                "io" => n(p, "read_bps") + n(p, "write_bps"),
                _ => n(p, "cpu_pct"),
            };
            procs.sort_by(|x, y| key(y).total_cmp(&key(x)));
            procs.truncate(limit);
            Ok(Value::Array(procs))
        }
        "list_workspaces" => {
            let st = get("/v1/state")?;
            let mut ws = st["snapshot"]["workspaces"].clone();
            if !flag("include_processes") {
                for w in ws.as_array_mut().into_iter().flatten() {
                    if let Some(o) = w.as_object_mut() {
                        o.remove("procs");
                    }
                }
            }
            Ok(ws)
        }
        "get_history" => {
            let h = get("/v1/history")?;
            let mins = a
                .get("minutes")
                .and_then(Value::as_u64)
                .unwrap_or(10)
                .min(30);
            // 20 samples a minute.
            let n = mins.saturating_mul(20) as usize;
            let arr = h.as_array().cloned().unwrap_or_default();
            let start = arr.len().saturating_sub(n);
            let step = ((arr.len() - start) / 120).max(1);
            Ok(Value::Array(
                arr[start..].iter().step_by(step).cloned().collect(),
            ))
        }
        "disk_breakdown" => {
            let st = get("/v1/state")?;
            Ok(disk_breakdown(&st, flag("all")))
        }
        "reclaim_candidates" => {
            let st = get("/v1/state")?;
            if st["scan"].is_null() {
                return Ok(
                    json!({ "scan": null, "note": "the engine has not finished a scan yet; ask again in a minute" }),
                );
            }
            Ok(st["scan"].clone())
        }
        "plan_cache_cleanup" => {
            let plan = match (a.get("paths"), flag("stale")) {
                (Some(p), false) => post("/v1/clean/plan", json!({ "paths": p }))?,
                (None, true) => get("/v1/clean/plan")?,
                (Some(_), true) => return Err("pass either paths or stale=true, not both".into()),
                (None, false) => {
                    return Err(
                        "pass stale=true for every stale cache, or paths from reclaim_candidates"
                            .into(),
                    )
                }
            };
            Ok(present(cx.plans, PlanKind::Caches, plan, cx.read_only))
        }
        "plan_worktree_removal" => {
            let plan = post(
                "/v1/worktree/plan",
                json!({ "paths": arg("paths"), "allow_dirty": flag("allow_dirty") }),
            )?;
            Ok(present(cx.plans, PlanKind::Worktrees, plan, cx.read_only))
        }
        "plan_worktree_sweep" => {
            let plan = get("/v1/sweep")?;
            Ok(present(cx.plans, PlanKind::Sweep, plan, cx.read_only))
        }
        "execute_plan" => execute(api, cx.plans, a),
        "prune_cache" => {
            if !flag("execute") {
                let st = get("/v1/state")?;
                let key = arg("key");
                let cats = st["diskmap"]["categories"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let Some(c) = cats.iter().find(|c| c["key"] == key) else {
                    let known: Vec<&str> = cats.iter().filter_map(|c| c["key"].as_str()).collect();
                    return Err(format!(
                        "no cache with key {key}; known keys: {}",
                        if known.is_empty() {
                            "none yet (the engine has not mapped the disk)".into()
                        } else {
                            known.join(", ")
                        }
                    ));
                };
                if c["prunable"] == false {
                    return Err(format!("{key} has no prune command Mulchie can run"));
                }
                if !cx.read_only {
                    cx.plans.previewed(key.as_str().unwrap_or(""));
                }
                return Ok(json!({
                    "preview": true,
                    "key": key,
                    "name": c["name"],
                    "path": c["path"],
                    "size": human_bytes(c["bytes"].as_u64().unwrap_or(0)),
                    "what_pruning_does": c["hint"],
                    "next": "Nothing was done. Show this to the user; if they agree, call prune_cache again with execute=true.",
                }));
            }
            // Plan, then execute: only a cache whose preview this server
            // showed (and so the user could see) is pruned, once.
            let key = a.get("key").and_then(Value::as_str).unwrap_or("");
            if !cx.plans.take_preview(key) {
                return Err(format!(
                    "no preview of {key:?} was shown by this server in the last 30 minutes: call prune_cache without execute first, show the user what would be pruned, and call it again with execute=true only if they agree"
                ));
            }
            post("/v1/prune", json!({ "key": key }))
        }
        "plan_process_action" => {
            let mut body = Map::new();
            if let Some(sid) = a.get("session").and_then(Value::as_str) {
                if a.contains_key("pid") || a.contains_key("group") {
                    return Err("pass one of pid, group or session".into());
                }
                if a.contains_key("signal") || a.contains_key("tree") {
                    return Err("with session, use action; signal and tree are for pid".into());
                }
                crate::sessions::check_session_id(sid)?;
                let Some(action) = a.get("action") else {
                    return Err("a session needs an action".into());
                };
                body.insert("session".into(), json!(sid));
                body.insert("action".into(), action.clone());
                body.insert("include_agent".into(), json!(flag("include_agent")));
                body.insert("caller_pid".into(), json!(std::process::id()));
                let plan = post("/v1/process/plan", Value::Object(body))?;
                return Ok(present_process(cx.plans, plan, cx.read_only));
            }
            if a.contains_key("include_agent") {
                return Err("include_agent goes with session".into());
            }
            if let Some(pids) = a.get("pids") {
                if a.contains_key("pid") || a.contains_key("group") || a.contains_key("action") {
                    return Err("with pids, use signal; pid, group and action do not go with it".into());
                }
                if a.contains_key("tree") {
                    return Err("pids plans each process alone; tree is for pid".into());
                }
                let ok = pids.as_array().is_some_and(|v| {
                    !v.is_empty() && v.len() <= 500 && v.iter().all(|p| p.as_u64().is_some_and(|n| n >= 2))
                });
                if !ok {
                    return Err("pids is a list of 1 to 500 process ids".into());
                }
                body.insert("pids".into(), pids.clone());
                body.insert(
                    "signal".into(),
                    a.get("signal").cloned().unwrap_or(json!("term")),
                );
                body.insert("caller_pid".into(), json!(std::process::id()));
                let plan = post("/v1/process/plan", Value::Object(body))?;
                return Ok(present_process(cx.plans, plan, cx.read_only));
            }
            match (a.get("pid"), a.get("group")) {
                (Some(pid), None) => {
                    if a.contains_key("action") {
                        return Err(
                            "with pid, use signal (term, kill, stop, cont); action is for group"
                                .into(),
                        );
                    }
                    body.insert("pid".into(), pid.clone());
                    body.insert(
                        "signal".into(),
                        a.get("signal").cloned().unwrap_or(json!("term")),
                    );
                    body.insert("tree".into(), json!(flag("tree")));
                }
                (None, Some(g)) => {
                    if a.contains_key("signal") || a.contains_key("tree") {
                        return Err("with group, use action; signal and tree are for pid".into());
                    }
                    let Some(action) = a.get("action") else {
                        return Err("a group needs an action".into());
                    };
                    body.insert("group".into(), g.clone());
                    body.insert("action".into(), action.clone());
                }
                _ => return Err("pass either pid or group".into()),
            }
            // Groups holding this server or its ancestors (the agent's app,
            // its terminal) are refused by the core.
            body.insert("caller_pid".into(), json!(std::process::id()));
            let plan = post("/v1/process/plan", Value::Object(body))?;
            Ok(present_process(cx.plans, plan, cx.read_only))
        }
        "list_findings" => {
            let mut q = Vec::new();
            if let Some(s) = a.get("severity").and_then(Value::as_str) {
                q.push(format!("severity={s}"));
            }
            if let Some(k) = a.get("kind").and_then(Value::as_str) {
                if !k.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                    return Err("kind is a snake_case finding kind, e.g. runaway_cpu".into());
                }
                q.push(format!("kind={k}"));
            }
            if flag("include_dismissed") {
                q.push("dismissed=1".into());
            }
            let path = if q.is_empty() {
                "/v1/findings".to_string()
            } else {
                format!("/v1/findings?{}", q.join("&"))
            };
            let mut v = get(&path)?;
            v["note"] = json!(crate::diagnose::FINDINGS_NOTE);
            Ok(v)
        }
        "dismiss_finding" => {
            if flag("undo") {
                post("/v1/findings/undismiss", json!({ "id": arg("id") }))
            } else {
                let id = a.get("id").and_then(Value::as_str).unwrap_or("");
                if !flag("force") {
                    let known = get("/v1/findings?dismissed=1")?;
                    crate::observe::check_finding_id(id, &known)?;
                }
                let mut b = json!({ "id": id });
                if let Some(d) = a.get("days") {
                    b["days"] = d.clone();
                }
                post("/v1/findings/dismiss", b)
            }
        }
        "list_issues" => {
            let mut q = Vec::new();
            if let Some(st) = a.get("status").and_then(Value::as_str) {
                if !matches!(st, "open" | "resolved" | "regressed" | "ignored" | "all") {
                    return Err("status is open, resolved, regressed, ignored or all".into());
                }
                q.push(format!("status={st}"));
            }
            if let Some(k) = a.get("kind").and_then(Value::as_str) {
                if !k.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                    return Err("kind is a snake_case finding kind, e.g. runaway_cpu".into());
                }
                q.push(format!("kind={k}"));
            }
            let path = if q.is_empty() {
                "/v1/issues".to_string()
            } else {
                format!("/v1/issues?{}", q.join("&"))
            };
            get(&path)
        }
        "list_endpoints" => {
            let mut q = Vec::new();
            if let Some(m) = a.get("minutes").and_then(Value::as_u64) {
                q.push(format!("minutes={m}"));
            }
            if let Some(svc) = a.get("service").and_then(Value::as_str) {
                q.push(format!("service={}", mulchie_core::api::query_escape(svc)));
            }
            let path = if q.is_empty() {
                "/v1/otel".to_string()
            } else {
                format!("/v1/otel?{}", q.join("&"))
            };
            get(&path)
        }
        "list_dev_servers" => {
            let mut q = Vec::new();
            if let Some(l) = a.get("limit").and_then(Value::as_u64) {
                q.push(format!("limit={l}"));
            }
            if let Some(w) = a.get("workspace").and_then(Value::as_str) {
                if !w.starts_with('/') {
                    return Err("workspace must be an absolute path".into());
                }
                q.push(format!("workspace={}", mulchie_core::api::query_escape(w)));
            }
            let path = if q.is_empty() {
                "/v1/devservers".to_string()
            } else {
                format!("/v1/devservers?{}", q.join("&"))
            };
            get(&path)
        }
        "list_timings" => {
            let mut q = Vec::new();
            if let Some(l) = a.get("limit").and_then(Value::as_u64) {
                q.push(format!("limit={l}"));
            }
            if let Some(w) = a.get("workspace").and_then(Value::as_str) {
                if !w.starts_with('/') {
                    return Err("workspace must be an absolute path".into());
                }
                q.push(format!(
                    "workspace={}",
                    mulchie_core::api::query_escape(w)
                ));
            }
            if let Some(c) = a.get("command").and_then(Value::as_str) {
                q.push(format!("command={}", mulchie_core::api::query_escape(c)));
            }
            let path = if q.is_empty() {
                "/v1/timings".to_string()
            } else {
                format!("/v1/timings?{}", q.join("&"))
            };
            get(&path)
        }
        "get_issue" => {
            let id = a.get("id").and_then(Value::as_str).unwrap_or("");
            check_issue_id(id)?;
            get(&format!("/v1/issues/{id}"))
        }
        "resolve_issue" => {
            let id = a.get("id").and_then(Value::as_str).unwrap_or("");
            check_issue_id(id)?;
            let path = match a.get("action").and_then(Value::as_str) {
                Some("resolve") => "/v1/issues/resolve",
                Some("ignore") => "/v1/issues/ignore",
                Some("reopen") => "/v1/issues/reopen",
                _ => return Err("action is resolve, ignore or reopen".into()),
            };
            post(path, json!({ "id": id }))
        }
        "inspect_process" => {
            let pid = a.get("pid").and_then(Value::as_u64).unwrap_or(0);
            get(&format!("/v1/process/{pid}"))
        }
        "list_sessions" => get("/v1/sessions").map(crate::sessions::with_words),
        "get_session" => {
            let id = a.get("id").and_then(Value::as_str).unwrap_or("");
            crate::sessions::check_session_id(id)?;
            let mut v = crate::sessions::with_words(get(&format!("/v1/sessions/{id}"))?);
            if flag("events") {
                let n = |k: &str| a.get(k).and_then(Value::as_u64);
                let page = crate::sessions::Page {
                    since: n("since"),
                    limit: n("limit"),
                    tail: n("tail"),
                    before: n("before"),
                };
                let ev = get(&crate::sessions::events_path(id, &page))?;
                v["events"] = ev["events"].clone();
                v["next_since"] = ev["next_since"].clone();
                v["prev_before"] = ev["prev_before"].clone();
            }
            Ok(v)
        }
        "limits_status" => {
            let mut v = get("/v1/limits/status")?;
            if let Some(w) = crate::sessions::not_enforcing(&v) {
                v["not_enforcing"] = json!(w);
            }
            v["paused_list_unreadable"] = json!(get("/v1/findings")
                .map(|f| crate::sessions::paused_list_findings(&f))
                .unwrap_or_default());
            Ok(v)
        }
        "list_updates" => {
            let status = get("/v1/updates")?;
            let found = get("/v1/findings")
                .map(|f| crate::sessions::update_findings(&f))
                .unwrap_or_default();
            let unknown: Vec<Value> = crate::sessions::unknown_versions(&status["report"])
                .into_iter()
                .map(|(name, from)| json!({ "name": name, "version_from": from }))
                .collect();
            Ok(json!({
                "status": status,
                "packages": crate::sessions::update_items(&found),
                "unknown_versions": unknown,
                "homebrew": crate::sessions::homebrew_note(&status),
                "updates": found,
            }))
        }
        "check_updates" => match api.call("POST", "/v1/updates/check", None) {
            Ok(v) => Ok(json!({ "queued": v["queued"], "next": "The check runs on the engine; call list_updates in a minute for its result." })),
            Err(e) if e.code == "updates_off" => Err("Update checks are off (updates.check in Mulchie's config), so nothing was checked. Only the user should turn them on.".into()),
            Err(e) => Err(api_err(e)),
        },
        "list_deploys" => {
            let path = match a.get("provider").and_then(Value::as_str) {
                Some(p) => format!("/v1/deploys?provider={}", mulchie_core::api::query_escape(p)),
                None => "/v1/deploys".to_string(),
            };
            let deploys = get(&path)?;
            let status = get("/v1/integrations")?;
            Ok(json!({ "deploys": deploys["deploys"], "status": status }))
        }
        "check_integrations" => match api.call("POST", "/v1/integrations/check", None) {
            Ok(v) => Ok(json!({ "queued": v["queued"], "next": "The engine is polling; call list_deploys in a minute for the result." })),
            Err(e) if e.code == "integrations_off" => Err("No provider is connected (integrations in Mulchie's config), so nothing was polled. Only the user should connect one, with `mulchie integrations add`.".into()),
            Err(e) => Err(api_err(e)),
        },
        "report_feedback" => {
            let s = |k: &str| a.get(k).and_then(Value::as_str).map(String::from);
            let mut body = json!({
                "summary": s("summary").unwrap_or_default(),
                "source": "mcp",
                "cwd": s("cwd").or_else(|| std::env::current_dir().ok().map(|d| d.display().to_string())),
                "client": cx.client,
            });
            for k in ["category", "severity", "details", "tool"] {
                if let Some(v) = s(k) {
                    body[k] = json!(v);
                }
            }
            let saved = |entry: &Value, engine: bool| {
                json!({
                    "saved": true,
                    "id": entry["id"],
                    "with_machine_state": engine,
                    "note": "Saved on this machine for the user (`mulchie feedback list`). Nothing was sent anywhere. Carry on with your task.",
                })
            };
            match api.call("POST", "/v1/feedback", Some(&body)) {
                Ok(v) => Ok(saved(&v["feedback"], true)),
                // No usable engine: the report is still kept, straight to
                // the file. That the engine is down may be the report.
                Err(e) if matches!(e.code.as_str(), "engine_not_running" | "engine_unreachable" | "unreachable" | "io_error") => {
                    let Some(paths) = api.paths() else {
                        return Err(api_err(e));
                    };
                    let report: mulchie_core::feedback::Report =
                        serde_json::from_value(body).map_err(|e| e.to_string())?;
                    let entry = mulchie_core::feedback::record_local(paths, report, "mcp")?;
                    Ok(saved(&json!({ "id": entry.id }), false))
                }
                Err(e) => Err(api_err(e)),
            }
        }
        "list_feedback" => {
            let limit = a.get("limit").and_then(Value::as_u64).unwrap_or(20);
            match get(&format!("/v1/feedback?limit={limit}")) {
                Ok(v) => Ok(v),
                Err(_) if api.paths().is_some() => {
                    let store = mulchie_core::feedback::Store::new(api.paths().expect("checked"));
                    let (feedback, total) = store.recent(limit as usize);
                    Ok(json!({ "feedback": feedback, "total": total, "path": store.path() }))
                }
                Err(e) => Err(e),
            }
        }
        "check_command" => {
            let cwd = a
                .get("cwd")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| std::env::current_dir().ok().map(|d| d.display().to_string()))
                .unwrap_or_else(|| "/".into());
            post(
                "/v1/guard/check",
                json!({ "command": a.get("command").and_then(Value::as_str).unwrap_or(""), "cwd": cwd }),
            )
        }
        // A TTL, never this server's pid: `mulchie mcp` lives as long as the
        // agent session, so a forgotten release would hold the slot for hours.
        // The release secret stays in this server: the model never sees it.
        "acquire_build_slot" => {
            let mut body = json!({
                "label": a.get("label").and_then(Value::as_str).unwrap_or("mcp agent"),
                "ticket": arg("ticket"),
                "ttl_secs": a.get("ttl_secs").and_then(Value::as_u64).unwrap_or(900),
            });
            // Renewing or polling a ticket sends its secret, which the
            // engine may require on any call that names a ticket.
            let sent = a.get("ticket").and_then(Value::as_u64);
            // Held across the request: a release on exit (a signal) waits
            // for it, and so sees a ticket the engine has just granted.
            let mut secrets = lock_secrets(cx.secrets);
            if let Some(sec) = sent.and_then(|t| secrets.get(&t).cloned()) {
                body["secret"] = json!(sec);
            }
            let mut r = post("/v1/lease", body)?;
            if let Some(o) = r.as_object_mut() {
                let got = o.get("ticket").and_then(Value::as_u64);
                if let (Some(Value::String(secret)), Some(t)) = (o.remove("release_secret"), got) {
                    secrets.insert(t, secret);
                }
                // The engine no longer knows the ticket sent (it expired and
                // a new one was made): its secret is useless now.
                if let Some(old) = sent.filter(|s| Some(*s) != got) {
                    secrets.remove(&old);
                }
            }
            Ok(r)
        }
        "release_build_slot" => {
            let ticket = a.get("ticket").and_then(Value::as_u64).unwrap_or(0);
            let mut b = json!({ "ticket": ticket });
            if let Some(c) = a.get("cwd").and_then(Value::as_str) {
                if !c.starts_with('/') {
                    return Err("cwd must be an absolute path".into());
                }
            }
            for k in ["duration_ms", "exit_code", "command", "cwd"] {
                if let Some(v) = a.get(k) {
                    b[k] = v.clone();
                }
            }
            if let Some(s) = lock_secrets(cx.secrets).get(&ticket) {
                b["secret"] = json!(s);
            }
            let r = api.call("POST", "/v1/release", Some(&b));
            // Forget the secret once the engine has answered about the
            // ticket, released or unknown; keep it only when the engine
            // could not be reached, so the release on exit can retry.
            if !matches!(&r, Err(e) if e.status == 0) {
                lock_secrets(cx.secrets).remove(&ticket);
            }
            r.map_err(api_err)
        }
        other => Err(format!("unknown tool {other}")),
    }
}

/// The text for a successful result.
pub fn text_of(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

/// Worktrees `disk_breakdown` lists by default.
const BREAKDOWN_WORKTREES: usize = 25;

/// `disk_breakdown`: the disk map in a size an agent can read. Every
/// worktree folder (the folder holding agent worktrees, or the repository of
/// a plain one) is totalled; the largest worktrees are listed with the
/// fields that decide what to do, every one with `all`.
pub(crate) fn disk_breakdown(st: &Value, all: bool) -> Value {
    let map = &st["diskmap"];
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let wts: Vec<&Value> = map["worktrees"].as_array().into_iter().flatten().collect();
    let mut groups: std::collections::BTreeMap<String, (u64, u64, u64, u64, u64)> =
        Default::default();
    for w in &wts {
        let path = w["path"].as_str().unwrap_or("");
        let folder = std::path::Path::new(path)
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let g = groups.entry(folder).or_default();
        g.0 += 1;
        g.1 += n(&w["bytes"]);
        g.2 += n(&w["cache_bytes"]);
        if w["sweepable"] == true {
            g.3 += 1;
            g.4 += n(&w["bytes"]);
        }
    }
    let mut folders: Vec<Value> = groups
        .into_iter()
        .map(|(folder, (count, bytes, cache, sc, sb))| {
            json!({
                "folder": folder, "count": count, "bytes": bytes,
                "size": mulchie_core::human_bytes(bytes),
                "cache_bytes": cache, "sweepable": sc, "sweepable_bytes": sb,
            })
        })
        .collect();
    folders.sort_by_key(|f| std::cmp::Reverse(n(&f["bytes"])));
    let rows: Vec<Value> = wts
        .iter()
        .take(if all { usize::MAX } else { BREAKDOWN_WORKTREES })
        .map(|w| {
            json!({
                "path": w["path"], "repo": w["repo_name"], "branch": w["branch"],
                "size": mulchie_core::human_bytes(n(&w["bytes"])), "bytes": w["bytes"],
                "cache_bytes": w["cache_bytes"], "idle_days": w["idle_days"],
                "dirty_files": w["dirty_files"], "agent": w["agent"],
                "in_use": w["in_use"], "sweepable": w["sweepable"],
                "measured": w["measured"], "verdict": w["verdict"],
            })
        })
        .collect();
    json!({
        "disk_free": st["snapshot"]["disk_free"],
        "disk_total": st["snapshot"]["disk_total"],
        "forecast": st["forecast"],
        "scanning": st["scanning"],
        "complete": map["complete"],
        "at_unix": map["at_unix"],
        "took_ms": map["took_ms"],
        "home": map["home"],
        "categories": map["categories"],
        "worktrees": {
            "count": wts.len(),
            "bytes": map["worktree_bytes"],
            "size": mulchie_core::human_bytes(n(&map["worktree_bytes"])),
            "cache_bytes": wts.iter().map(|w| n(&w["cache_bytes"])).sum::<u64>(),
            "sweepable_bytes": map["sweepable_bytes"],
            "by_folder": folders,
            "listed": rows.len(),
            "largest": rows,
        },
        "next": if map["sweepable_bytes"].as_u64().unwrap_or(0) > 0 {
            json!("plan_worktree_sweep")
        } else {
            Value::Null
        },
    })
}
