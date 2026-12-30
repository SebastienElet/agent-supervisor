# Agent Supervisor

A local, deterministic supervisor for coding agents. It reads forge activity
(`gh`, `bkt`, `linear`), Herdr sessions, and quotas (`codexbar`), plans work
with `plan(snapshot, policy, state, now)`, and coordinates direct Herdr
dispatch, webhooks, finished Herdr session closure, and PR reviews.

![Operator console pipeline showing a blocked agent and an accepted webhook using synthetic data](docs/operator-console.png)

## How it works

```mermaid
flowchart TD
    timer["launchd / systemd (every 120s) or CLI"] --> collect["Local reads: herdr · codexbar · gh / bkt / linear"]
    state[("Local state: state.json")] --> plan
    collect --> plan["Pure planner: plan(snapshot, policy, state, now)"]
    plan --> preview["tick --dry-run: in-memory preview only"]
    plan --> dry["run --dry-run: isolated dry-run/ state"]
    plan --> obs["run --observation-only: live state + eligible cleanup"]
    plan --> live["run: dispatch · webhooks · cleanup"]
    live --> herdr["Herdr agent start / workspace close"]
    live --> hook["Signed webhook (optional)"]
    live --> state
    obs --> state
    state --> tui["Read-only inspection: top · status · explain"]
```

## Install and quick start

Install via Homebrew (macOS arm64) or from source (`rust-toolchain.toml` pins
the Rust toolchain):

```sh
brew install SebastienElet/tap/agent-supervisor@0.5.0
# or from a local checkout:
cargo install --path . --locked
```

Requires authenticated local CLIs (`gh`, `bkt`, or `linear`, plus `herdr` and
`codexbar`). Keep
`~/.config/agent-supervisor/` outside any Git repository or worktree. Configure
each webhook destination in `config.toml` with `url` and its own `0600` `secret_file`
(`0400` also accepted): `[webhook]` for a single default destination, or
`[webhooks.<name>]` when routing contexts to separate destinations.
Scheduled jobs invoke `agent-supervisor run` directly with no shell wrapper or
webhook environment variables.

```toml
# ~/.config/agent-supervisor/config.toml (repos default to `observe`: no dispatch or forge writes)
version = 1

[webhook]
url = "https://hooks.example.com/work-bot"
secret_file = "webhook-secret" # regular file in ~/.config/agent-supervisor/, chmod 600

[contexts.work.repositories."acme-corp/service"]
forge = "github"
```

```sh
agent-supervisor validate               # read-only: checks TOML, paths and secret permissions
agent-supervisor tick --dry-run --json  # read-only preview against live state; no lock or writes
agent-supervisor run --dry-run          # persists simulated state under <state-dir>/dry-run/
agent-supervisor run --observation-only # persists live state; suppresses dispatch and wake-ups
agent-supervisor run                    # live pass: eligible dispatch, webhooks, cleanup
agent-supervisor top                    # interactive console over saved state
```

### Simulation modes

| Mode | Effect |
| --- | --- |
| `tick --dry-run` | Reads current sources and previews against live state with no persistence, lock, dispatch, or cleanup (`--dry-run` is required). |
| `run --dry-run` | Keeps simulated state in `<state-dir>/dry-run/`; no webhooks, Herdr mutations, or cleanup. |
| `run --observation-only` | Persists live state and suppresses wake-ups and direct agent launches; finished sessions can still close for eligible configured repositories. |

- **`observe` repo policy** (default per repo in `config.toml`, unless set to
  `assigned` or `trusted`): blocks dispatch, finished session closure, and forge
  writes for that repo.
- **`--observation-only` flag** (pass-wide on `run`): suppresses wake-ups and
  launches, but still allows live merged GitHub PR cleanup on
  `assigned`/`trusted` repos.

### Workflow entry skills (`entry_skill` / `entry_skill_args`)

Do not place a hard-coded `/<skill>` or `$<skill>` line at the top of a
multi-line prompt template: Claude Code treats long bracketed pastes as plain
text (`queueSkipSlashCommands: true`) instead of running the slash command.
Move the invocation to the step definition in `config.toml` and keep only the
workflow context in the Markdown template:

```toml
skills = ["pr-fix"]

[workflows.review.steps.inspect]
action = "agent"
prompt = "prompts/review.md"
skills = ["pr-fix"]
entry_skill = "pr-fix" # bare name (no leading '/' or '$'), declared in skills
entry_skill_args = "{{pr.id}} — fix and report" # single line; structured ID/URL/branch vars only
```

On dispatch, the supervisor sends a single short harness-specific invocation
(`/<skill>` on Claude/Agy/Cursor, `$<skill>` on Codex), delivers the rendered
context separately (via `<state-dir>/dispatch-context/<decision-id>.md` and, on
fresh Claude sessions, `--append-system-prompt-file`), and verifies Claude's
session transcript for `<command-name>/<skill></command-name>`. See
[workflow.rs](crates/agent-supervisor-config/src/workflow.rs) and
[template.rs](crates/agent-supervisor-config/src/template.rs) for validation
rules.

## Commands and service units

Run `cargo run --locked -- --help` for all 11 subcommands (`tick --help`,
`run --help` for pass flags).

- **Service units**: [com.example.agent-supervisor.plist](docs/examples/com.example.agent-supervisor.plist) · [agent-supervisor.service](docs/examples/agent-supervisor.service) · [agent-supervisor.timer](docs/examples/agent-supervisor.timer)

## Development

Platforms: runtime and releases target **macOS arm64**; development and tests
support **macOS**, **Linux** (CI on Ubuntu 24.04), and **Linux under WSL** (LF
checkout). **Native Windows** is unsupported — do not use it with state
directories (directory `sync_all`, Unix permissions, and CI tests/Clippy are
Unix-only).

Run `cargo test --workspace --locked` (toolchain pinned in
`rust-toolchain.toml`). Historical v4 rollout issues (`#1`–`#28`) are closed.
