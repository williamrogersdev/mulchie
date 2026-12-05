---
title: Safety model
description: "How Mulchie decides what it may delete or signal: plans you confirm, facts read at run time, backups before removal, protected processes, a local-only API."
---

Read this page to know what Mulchie will and will not do to your files and processes, and what to check if you let agents drive it.

Mulchie deletes directories and signals processes, so one rule shapes the design: **a destructive action is decided from facts read at the moment it runs, never from a cached scan.**

## The safety gate

Scanners only produce candidates. Every cache deletion, worktree removal and signal goes through one module, the safety gate. It re-reads the facts for each candidate and returns an outcome per item: `done`, or `skipped` with a reason. When a check cannot be completed, for example git times out or a backup step fails, the answer is skipped, never proceed.

A few things happen outside the gate. None deletes your files or signals another program's process:

- Mulchie ends a git command of its own that timed out.
- `mulchie run` forwards SIGINT and SIGTERM to the command it started.
- Mulchie deletes its own [activity records](/docs/sessions/#the-activity-record) in `sessions/` after `sessions.retain_days` or when they pass `sessions.max_total_mb`, and its own hook log when it grows past 256 KiB, and an empty or half-written token file from a crash.
- Mulchie lowers the priority of a build under sustained pressure only when it can put it back, which needs an engine running as root; run as you, it does not throttle builds, because the lower priority would last until the build exits. It puts back a priority it lowered (a build it throttled, or a session it deprioritized). Each time it first checks that the process is still the one it sampled, by start time, so a reused pid is skipped.
- Mulchie checks whether a process is alive by sending it signal 0, which signals nothing.

Everything else that deletes or signals goes through the gate, including every action a [session limit](/docs/sessions/#limits) takes.

Every executed or skipped action is appended to `actions.jsonl` in the [config directory](/docs/configuration/#files-mulchie-writes).

## Plan, then execute

Nothing is deleted or signalled in one step by a person or an agent.

- On the CLI, `clean`, `sweep`, `signal` and `group` show a plan, ask, and then act on exactly that plan. `--dry-run` stops after the plan.
- Over the HTTP API, you get a plan first and post back the items you approve.
- Over MCP, `execute_plan` accepts only ready items from a plan the server showed, once, within 30 minutes. An agent cannot delete anything it was not first shown in a plan.

Automatic sweeps and reclaims, which are off by default (`auto_sweep_worktrees`, `auto_reclaim`), build a plan and run it in one step through the same gate.

## Deleting a build cache

A cache is deleted only if all of these hold at that moment:

- The path is absolute, canonical, is not a symlink, and is under a configured scan root. Xcode DerivedData is the one fixed exception, and only when `include_xcode` is on.
- It is a recognised cache. A Rust `target/` directory must contain `CACHEDIR.TAG`. `node_modules` counts only when `include_node_modules` is on.
- Nothing is using it: no process you own has a working directory at or under the project.
- When you asked for stale caches, staleness is checked again at that moment.

Build caches are not backed up. The next build recreates them.

## Removing a worktree

- The plan names the worktree path and the `HEAD` commit it saw. If `HEAD` moved, the worktree is skipped.
- Git status, detached state, idle time and busy state are read at that moment.
- A sweep removes only agent worktrees: those below a `worktrees` folder inside a hidden folder (Claude Code's `<repo>/.claude/worktrees/`, Codex's `~/.codex/worktrees/`, Antigravity's `~/.gemini/antigravity/worktrees/`), or with a name that starts with `agent-`. It skips a worktree that is not idle past `worktree_idle_days`, unless it is clean and its branch is merged (6 hours after its last change), or clean with every commit on its upstream or the remote's default branch (after `worktree_pushed_hours`, default 36), or its pull request was merged or closed at its `HEAD` (30 minutes; asked with your own `gh`, see `worktree_pr_check`). Worktrees of a workflow run (`wf_<run>-<n>`) wait until no worktree of that run is in use or changed for 30 minutes.
- A backup comes first, and removal goes ahead only if every backup step worked:
  - uncommitted changes are saved as a patch, which is checked to apply cleanly to `HEAD`;
  - gitignored files that are not known caches, such as `.env`, local databases and notes, go into a `tar.gz`. If they exceed `backup_ignored_max_mb` the worktree is skipped instead;
  - a detached `HEAD` gets a new branch `backup/<name>-<shortsha>`. An existing branch is never moved.
- Branches are never deleted.
- An idle worktree with uncommitted changes can be swept, because the patch is made first. Removing a worktree by name skips one with uncommitted changes unless the request sets `allow_dirty`.
- These are skipped, not removed, because a patch could not hold what they have: a checked-out submodule, another git repository inside the worktree, local edits that git hides (skip-worktree or assume-unchanged files), a worktree locked by git, and a worktree in the middle of a rebase, merge, cherry-pick, revert or bisect (`operation_in_progress`: that operation's state lives only in the worktree's git directory).
- If anything in the worktree changes while the backup is taken, the removal is skipped.
- A worktree that is missing from disk is pruned only when git reports it prunable and it is an agent worktree.

Each backup set is a folder in `backups/` named `<repo>-<name>-<unix time>-<random>`. It holds `changes.patch`, `ignored.tar.gz` when there were ignored files, and `manifest.json`, which records the worktree, its `HEAD` and how to restore it. The result of every removal lists its backups.

## Sending a signal

- The process must be owned by you.
- Never signalled: pid 0 and 1, Mulchie's own processes (the engine, `mcp`, `run`) and the processes that started Mulchie, operating-system programs under system folders, parts of the desktop, and on Linux the user services started by `systemd --user`.
- A plan for a process or a group also refuses this terminal and its parents, and the app the agent runs in.
- The process's start time is compared with the plan just before the signal, so a process id that was reused is not hit.

`mulchie top` marks protected groups with `*`.

## Limits and guard rules

[Limits](/docs/sessions/#limits) report by default. A `deprioritize`, `pause` or `stop` action happens only when you configured it, only on the engine that holds the lock, never to a session that only an agent hook registered, and not to the agent's own process unless the budget sets `include_agent`. Each such action goes through the gate and is journaled.

[Guard rules](/docs/hooks/#guard-rules) read the text of a shell command and answer allow, warn or block to the agent's client. They are a tripwire for agents that are not hiding anything. They are not a sandbox and miss obfuscated commands, and nothing stops an agent that does not ask. A hook never stalls an agent: with no engine, a slow one or any error, it allows the action.

## Update checks

[Update checks](/docs/updates/) look up newer versions and name the command that would install them. They never install, upgrade or download anything to run. The check for known vulnerabilities in your lockfiles is off unless you turn it on, because it sends package names and versions to OSV.dev.

## What the watch does

The [watch](/docs/watch/) only reads. Its findings are observations, not verdicts, and not malware detection. It never signals or deletes. Acting on a finding is an ordinary plan that you confirm.

## Git calls

Mulchie runs git with fixed arguments (`-c core.fsmonitor=false -c core.hooksPath=/dev/null`), a 30 second timeout and at most 8 repos at a time. Scanning a repo never runs code from that repo.

## The local API

- Listens on `127.0.0.1` only.
- Every route except `GET /v1/health` needs a bearer token.
- Requests with an `Origin` header are refused, so a web page cannot call it.
- The `Host` header must be `127.0.0.1:<port>` or `localhost:<port>`.
- The token files are created with mode `0600` in a `0700` directory. A token file with looser permissions or another owner is refused.
- A second token, `token.read`, can read and plan but not change anything. The MCP server uses it in `--read-only` mode, so the engine refuses changes even if a tool were called.

Command lines, build-queue labels and process details shown by the API, the CLI and MCP have secrets redacted. See the [HTTP API](/docs/http-api/) for limits.

## What Mulchie will not do

- Delete anything outside a configured scan root, apart from Xcode DerivedData when enabled.
- Touch a project while a process runs in it.
- Delete a branch.
- Signal another user's process.
- Delete or signal because of a finding alone.
- Install or upgrade anything, or run an agent tool to ask its version.
- Send your prompts or command output anywhere. Hooks send command text to the engine on `127.0.0.1` only.
