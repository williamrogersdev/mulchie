# Mulchie

Mulchie keeps a machine healthy while several AI coding agents work on it. With it you can see what uses CPU, memory, disk I/O and disk space by repo, worktree and agent session, queue heavy builds, find stale caches and idle worktrees, and reclaim space without losing work. You can set budgets for agents, connect agent hooks that warn about risky commands, and see when updates are out. Agents can look at the machine and act on it through an MCP server.

Mulchie is a supervisor. It is not a sandbox and not an antivirus: an agent that wants to get around it can.

It ships three ways: the `mulchie` command, a macOS menu bar app with a dashboard (including Issues and Performance pages), and an MCP server (`mulchie mcp`). The engine also serves a local HTTP API for scripts.

Full documentation is at [mulchie.com/docs](https://mulchie.com/docs/).

## What it does

**Monitor**
- Samples CPU, load, memory, swap, disk free and per-process disk I/O every 3 seconds, and keeps 30 minutes of history.
- Attributes each process to its git repo or worktree from its working directory, falling back to its parent chain.
- Groups processes the way you think of them: an app with all its helper processes, an agent workspace, or a single program. `mulchie top` shows the groups.
- Classifies processes as agents, builds or runtimes.
- Forecasts when the disk will run low from the recent free-space samples.

**Watch**
- Reports observations about processes: left over after their parent exited, runaway CPU, steadily growing memory, paused for hours, listening beyond this machine, running from a temporary folder, and similar. These are findings. They come from simple heuristics. They are not malware detection, and Mulchie is not an antivirus. See [findings](https://mulchie.com/docs/watch/).
- Groups the performance findings that are about the same problem into issues, across processes and restarts: how often the same runaway command, leaking process or low-memory spell came back, and since when. Resolve an issue you fixed and Mulchie tells you if it returns. `mulchie issues` lists them. See [issues](https://mulchie.com/docs/watch/#issues).
- Optionally posts issue events (a new issue, one that came back, one you resolved) to a webhook: Slack, or a script of your own. Nothing is sent unless you set `webhook.url`; the URL is shown only redacted. See [sending issues to Slack or a script](https://mulchie.com/docs/watch/#sending-issues-to-slack-or-a-script).
- Records how long each build and test run with `mulchie run` took (agents send the same through MCP), with the workspace, branch, commit and agent session. When a command's last few successful runs each take much longer than its usual time, a `build_slower` finding names the commits in between and the agent sessions that were working when `HEAD` moved. `mulchie timings` lists the runs. It only reports. See [slower builds](https://mulchie.com/docs/watch/#slower-builds).
- Profiles each project's dev server (`next dev`, `vite`, `rails s`: a process in a workspace that listens on a TCP port), run by run: time to listen (only as exact as the watch interval), the memory it settles at, its memory slope and peak CPU. When the latest runs start much slower or settle at much more memory than usual, a `dev_server_slow_start` or `dev_server_heavier` finding names the commits in between. `mulchie devservers` lists the runs. It only reports. See [dev servers](https://mulchie.com/docs/watch/#dev-servers).
- Receives OpenTelemetry traces from apps in local development, when you turn it on (`otel.enabled`, off by default; loopback only, port 4318). It keeps p50, p95 and p99 per endpoint, and when an endpoint gets much slower or fails more than usual, an `endpoint_slower` or `endpoint_errors` finding names the workspace, the commits since it was last normal and the agent sessions that made them. `mulchie traces` lists the endpoints. It only reports. See [traces](https://mulchie.com/docs/traces/).

**Supervise agents**
- A session is an agent and everything it started, found in the process table by name (Claude Code, Codex, Gemini CLI, Copilot CLI, Cursor's `cursor-agent`, aider, opencode and others; add more with `agents.extra`). `mulchie sessions` shows what each uses. See [sessions and limits](https://mulchie.com/docs/sessions/).
- Limits are budgets per session for CPU, memory, processes, writes and runtime. The action is `notify` unless you choose `deprioritize`, `pause` or `stop`. `pause` and `stop` spare the agent itself unless the budget sets `include_agent`. A session that only a hook registered is reported, never enforced, and only the engine that holds the lock acts. A pause ends after `resume_after_secs`.
- The memory guard watches the whole machine. When memory stays low it reports the biggest consumer it may close, and with `mulchie config set memory_guard.action stop` it closes it (SIGTERM, then SIGKILL), one at a time, until memory is back. By default that is what agent sessions started, never the agent itself; `memory_guard.scope all` extends it to your other apps and programs. Closing a process loses what it had not saved.
- Runaway chains: a command running nested inside copies of itself (a build script that calls itself) is reported after `runaway.depth` copies (default 6). With `mulchie config set runaway.action stop` Mulchie freezes the whole chain and kills it before it uses up memory and swap, but only after it has kept growing over several samples; shells and agents are never treated as the repeating command, and for an hour the `runaway_repeat` guard rule warns before the same command is run in that directory again. The memory guard also treats swap filling up as low memory.
- Each session has an activity record in `<config dir>/sessions/`. Command lines in it are redacted by pattern, as well as Mulchie can. It is not tamper-proof.
- Hooks (`mulchie hooks install`) let Claude Code, Codex, Cursor, Gemini CLI and Copilot CLI tell Mulchie about session starts, prompts and shell commands. A hook fails open: with no engine, a slow one (300 ms) or any error, the action is allowed. Prompt text is never sent to the engine. See [hooks and guard rules](https://mulchie.com/docs/hooks/).
- Guard rules check the text of a shell command for risky shapes (deleting outside the workspace, `curl | sh`, `sudo`, force-pushing a protected branch, disabling Mulchie, reading credentials, writing startup files). Every rule defaults to `warn`. They are a tripwire, not a sandbox, and miss obfuscated commands.
- Update checks report newer versions of Mulchie and of installed agent tools, and outdated Homebrew packages. They never install anything. Vulnerability lookups against OSV.dev are off unless you turn them on. See [update checks](https://mulchie.com/docs/updates/).
- Production integrations (off by default): read-only links to Vercel, Sentry and PostHog. Mulchie lists recent deploys, reads one number per deploy (Vercel build duration, Sentry transaction p95, PostHog LCP and INP), and raises a `production_slower` finding naming the commits in a deploy that made it worse and the agent sessions behind them. `mulchie integrations add <provider>` reads the token from standard input. See [production integrations](https://mulchie.com/docs/integrations/).

**Optimize**
- Lowers the priority of build processes when CPU or memory stays under pressure, where it can put the priority back afterwards (an engine running as root). Run as you, it leaves build priorities alone.
- Runs a machine-wide build queue. `mulchie run -- cargo build` waits for a free slot and runs with a fair job count. Agents use the same queue over MCP.
- Answers "is now a good time for heavy work?" with reasons (`mulchie advice`).

**Reclaim**
- Build caches: Rust `target/`, `.next`, optionally `node_modules`, and Xcode DerivedData on macOS. A cache is stale when it has not been used within the stale window and no process runs in its project.
- Git worktrees: size, idle days, uncommitted files and a verdict for each. Idle time comes from the last file change and the last commit, not from folder timestamps. A sweep removes idle agent worktrees, and clean ones whose branch is merged (including squash merges and branches deleted on the remote).
- Package and toolchain stores: `mulchie prune` runs the tool's own prune command for npm, bun, pnpm, yarn, uv, pip, Homebrew, Go and iOS simulators. The disk breakdown also lists Docker and model stores, which Mulchie does not prune.
- Every deletion is a plan you see first. Mulchie then deletes exactly that plan, re-checking each item at the moment it acts.

**Act on processes**
- `mulchie signal` signals one process. `mulchie group` quits, pauses, resumes or lowers the priority of an app or workspace. Both show a plan and ask first. Protected processes are refused.

## Install

**On a Mac, [download the app](https://mulchie.com/download/)** (a signed, notarized DMG), drag it to Applications and open it. That is the whole install: the app includes the `mulchie` command. To put that command on your `PATH`, choose **Settings › Connect agents › Link mulchie into ~/.local/bin** in the dashboard. Or let Homebrew do both steps:

```sh
brew install --cask williamrogersdev/tap/mulchie
```

**On Linux or a server, or for the CLI alone**, use the Homebrew formula. Do not install it next to the app: both provide `mulchie`.

```sh
brew install williamrogersdev/tap/mulchie-cli
```

`brew upgrade --cask mulchie` or `brew upgrade mulchie-cli` updates it. Without Homebrew, the install script installs the CLI:

```sh
curl -fsSL https://mulchie.com/install.sh | sh
```

or, from GitHub:

```sh
curl -fsSL https://raw.githubusercontent.com/williamrogersdev/mulchie/main/scripts/install.sh | sh
```

The install script puts the binary in `~/.local/bin` after checking its SHA-256 against the release's `.sha256` file. Every release asset has a SHA-256 checksum, and the release lists them in `SHA256SUMS`. From source: `cargo install --git https://github.com/williamrogersdev/mulchie mulchie`, or `cargo install --path crates/mulchie-cli` from a checkout. Mulchie is not on crates.io yet.

The menu bar app and its DMG are signed with a Developer ID and notarized. The app updates itself: **Check for Updates…** in its menu, and it also looks a minute after launch and every six hours and offers the new version. An app that is a release candidate is offered the next release candidate or stable release; a stable app is offered stable releases only. Versions before 0.3.0-rc.6 cannot find a release candidate, so update those once by hand from [mulchie.com/download](https://mulchie.com/download/). The standalone macOS CLI binaries are ad-hoc signed, not Developer ID signed or notarized. Homebrew and the install script both work. A tarball downloaded with a browser is quarantined by Gatekeeper; after extracting it, run `xattr -d com.apple.quarantine ./mulchie`.

Then check the setup:

```sh
mulchie doctor
```

If you built the app, it starts the engine. Without the app, run it yourself with `mulchie serve`, or at login with `mulchie service install`.

## CLI

Run `mulchie --help` or `mulchie <command> --help` for every flag.

| Command | What it does |
| --- | --- |
| `status` | Disk, memory, CPU and what each agent workspace uses. Same as running `mulchie` alone. |
| `diagnose` | One prioritised picture of the machine, with recommendations. Changes nothing. |
| `top` | What uses CPU and memory, by app and workspace. `--processes` lists single processes. |
| `inspect <pid>` | Everything known about one process. |
| `findings` | What the watch noticed. `findings dismiss <id>` hides one; `undismiss` shows it again. |
| `sessions` | Agent sessions and what each uses. `sessions <id> --events` shows its activity record; `sessions stop <id>` plans stopping it. Needs the engine. |
| `limits` | Session budgets: who is over, what Mulchie paused, and whether limits act. Needs the engine. |
| `updates` | The last update check. `updates --check` asks for one now. Needs the engine. |
| `integrations add\|list\|remove\|deploys\|check` | Connect Vercel, Sentry or PostHog read-only; list deploys and the commits in them. |
| `webhook` | The issue webhook's status. `webhook test` posts one test event now (needs the engine). |
| `guard check -- <command>` | Ask the guard rules about a command without running it. Needs the engine. |
| `feedback report <what happened>` | Save a report about Mulchie or the machine. `feedback list` shows what agents and people reported. Works without the engine. |
| `hooks install\|uninstall\|status` | Connect Mulchie to an agent's own hooks. |
| `hook <client> <event>` | Run by an agent's hook system, not by hand. Fails open. |
| `slots` | List build slots. `slots release <ticket>` ends one whose holder is gone. Needs the engine. |
| `worktrees` | Every git worktree: size, idle days, dirty files, verdict. |
| `scan` | Build caches and which are stale. |
| `clean` | Delete build caches: plan, confirm, delete exactly that plan. |
| `sweep` | Remove idle agent worktrees: plan, confirm, remove exactly that plan. |
| `prune <cache>` | Run a package manager's own prune command. |
| `signal <pid> <signal>` | Signal one of your processes: plan, confirm, signal. Needs the engine. |
| `group <key> <action>` | Act on an app, workspace, program or agent session as a whole. Needs the engine. |
| `advice` | Is it OK to start heavy work right now? |
| `run -- <command>` | Wait for a build slot, run the command, release the slot. |
| `mcp` | MCP server on stdio. `mcp install` connects it to an agent app. |
| `token` | Where the API tokens are. |
| `serve` | Run the engine without the app. |
| `config` | Show settings. `config set <key> <value>` changes one. |
| `doctor` | Check the install end to end. |
| `service` | Install, remove or inspect the background service. |
| `completions <shell>` | Print a shell completion script. |

Most commands use the running engine. When none is running, read commands, `clean` and `sweep` work locally and say so on stderr. The commands marked as needing the engine say how to start one.

## MCP

Connect Mulchie to an agent app:

```sh
mulchie mcp install --client claude-code
```

Other clients are `claude-desktop`, `cursor` and `codex`. Add `--read-only` to leave out every tool that deletes, signals, prunes or dismisses, and `check_updates`. Without `--client`, the command lists the apps it found and changes nothing.

Agents start with the `diagnose` tool. Changes are always two calls: a plan tool, then `execute_plan` with items from that plan. Other tools show sessions (`list_sessions`, `get_session`), limits (`limits_status`), updates (`list_updates`, `check_updates`) and ask the guard rules about a command (`check_command`). See [MCP](https://mulchie.com/docs/mcp/) for the tool list.

## Agent hooks

```sh
mulchie hooks install --client claude-code --dry-run
mulchie hooks install --client claude-code
```

Supported clients are `claude-code`, `codex`, `cursor`, `gemini` and `copilot`. The install edits one file (`~/.claude/settings.json`, `~/.codex/hooks.json`, `~/.cursor/hooks.json`, `~/.gemini/settings.json` or `~/.copilot/hooks/mulchie.json`), keeps your other hooks, and first copies the old file to `<file>.mulchie-backup-<unix time>-<random>`, keeping the newest five. Codex runs new hooks only after you trust them with its `/hooks` command. Windsurf, Antigravity, opencode and Aider have no hook support.

## HTTP API

The engine listens on `127.0.0.1:47474` by default. Every route except `GET /v1/health` needs `Authorization: Bearer <token>`. The token path is printed by `mulchie token`. A second, read-only token (`mulchie token --read-only`) works for `GET` routes and plan routes only. The read-only token also works for `POST /v1/hook` and `POST /v1/guard/check`. The routes are listed in [docs/openapi.yaml](docs/openapi.yaml).

## Configuration

`~/.config/mulchie/config.json` (or under `$XDG_CONFIG_HOME/mulchie`). Print it with `mulchie config` and change one setting with `mulchie config set <key> <value>`. The app has the same settings under **Settings**. `MULCHIE_PORT` overrides the API port for one process. Sections: `watch`, `agents`, `sessions`, `limits`, `memory_guard`, `guard`, `updates`, `perf`, `integrations`, `otel` and `webhook`; see [configuration](https://mulchie.com/docs/configuration/).

The engine contacts the network only for update checks (the GitHub releases API for Mulchie, and the npm registry for installed agent tools; `mulchie config set updates.check off` stops them) and, only for providers you turned on with `mulchie integrations add`, for production integrations: authenticated read requests to that provider's own API host, carrying nothing about this machine; and, only when you set `webhook.url`, to post issue events to that URL. A build without the default `network` cargo feature (`--no-default-features`) cannot make requests at all.

## Layout

- `crates/mulchie-core`: engine, monitor, scanners, safety gate, sessions, limits, guard rules, update checks, HTTP API
- `crates/mulchie-cli`: the `mulchie` binary, MCP server and agent hooks
- `crates/mulchie-app`: menu bar app and dashboard
- `docs/ARCHITECTURE.md`: how the pieces fit and the rules the code keeps

See [CONTRIBUTING.md](CONTRIBUTING.md) to build and test.

## License

MIT
