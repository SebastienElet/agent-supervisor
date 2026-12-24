# Agent Supervisor

A local, deterministic supervisor for coding agents. It reads forge activity
(`gh`, `bkt`, `linear`), Herdr sessions, and quotas (`codexbar`), plans work
with `plan(snapshot, policy, state, now)`, and coordinates direct Herdr
dispatch, webhooks, merged GitHub PR cleanup, PR reviews, and blocked
incidents.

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
    plan --> live["run: dispatch · webhooks · cleanup · incidents"]
    live --> herdr["Herdr agent start / worktree cleanup"]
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

Requires authenticated local CLIs (`gh`, `bkt`, or `linear` — GitHub and Linear
cannot be combined in one pass — plus `herdr` and `codexbar`). Keep
`~/.config/agent-supervisor/` outside any Git repository or worktree. Configure
each webhook destination in TOML with `url` and its own `0600` `secret_file`
(`0400` also accepted): `[webhook]` in `sources.toml` for a single default
destination, or `[webhooks.<name>]` in `workflows.toml` when routing contexts to
separate destinations (see [workflow-config.md](docs/workflow-config.md#per-context-webhook-destinations)).
Scheduled jobs invoke `agent-supervisor run` directly with no shell wrapper or
webhook environment variables (see [run-sources.md](docs/run-sources.md#scheduled-execution-launchd-and-systemd)).

```toml
# ~/.config/agent-supervisor/sources.toml (repos default to `observe`: no dispatch or forge writes)
github_repos = ["acme-corp/service"]

[webhook]
url = "https://hooks.example.com/work-bot"
secret_file = "webhook-secret" # regular file in ~/.config/agent-supervisor/, chmod 600
```

```sh
agent-supervisor validate               # read-only: checks TOML, paths and secret permissions
agent-supervisor tick --dry-run --json  # read-only preview against live state; no lock or writes
agent-supervisor run --dry-run          # persists simulated state under <state-dir>/dry-run/
agent-supervisor run --observation-only # persists live state; suppresses dispatch and wake-ups
agent-supervisor run                    # live pass: eligible dispatch, webhooks, cleanup, incidents
agent-supervisor top                    # interactive console over saved state
```

### Simulation modes

| Mode | Effect |
| --- | --- |
| `tick --dry-run` | Reads current sources and previews against live state with no persistence, lock, dispatch, or cleanup (`--dry-run` is required). |
| `run --dry-run` | Keeps simulated state in `<state-dir>/dry-run/`; no webhooks, Herdr mutations, cleanup, or incident publication. |
| `run --observation-only` | Persists live state and suppresses wake-ups, direct agent launches, and incident publication; live merged GitHub PR cleanup remains active for eligible `sources.toml` `github_repos`. |

- **`observe` repo policy** (default per repo in `sources.toml`, unless set to
  `assigned` or `trusted`): blocks dispatch, merged PR cleanup, and forge
  writes for that repo (and vetoes `[incidents].target` writes when set on the
  target).
- **`--observation-only` flag** (pass-wide on `run`): suppresses wake-ups,
  launches, and incident publication, but still allows live merged GitHub PR
  cleanup on `assigned`/`trusted` repos.

## Commands and guides

Run `cargo run --locked -- --help` for all 14 subcommands (`tick --help`,
`run --help` for pass flags).

- **Workflows & sources**: [run-sources.md](docs/run-sources.md) · [workflow-config.md](docs/workflow-config.md) · [direct-dispatch.md](docs/direct-dispatch.md) · [common-queue.md](docs/common-queue.md) · [planning-inspection.md](docs/planning-inspection.md)
- **Service units**: [com.example.agent-supervisor.plist](docs/examples/com.example.agent-supervisor.plist) · [agent-supervisor.service](docs/examples/agent-supervisor.service) · [agent-supervisor.timer](docs/examples/agent-supervisor.timer)
- **Console, incidents & PRs**: [operator-console.md](docs/operator-console.md) · [incidents.md](docs/incidents.md) · [review.md](docs/review.md)
- **More**: [session-events.md](docs/session-events.md) · [outcome-metrics.md](docs/outcome-metrics.md) · [state-schema.md](docs/state-schema.md) · [jcode-experiment.md](docs/jcode-experiment.md)

## Development

Platforms: runtime and releases target **macOS arm64**; development and tests
support **macOS**, **Linux** (CI on Ubuntu 24.04), and **Linux under WSL** (LF
checkout). **Native Windows** is unsupported — do not use it with state
directories (directory `sync_all`, Unix permissions, and CI tests/Clippy are
Unix-only).

Run `cargo test --workspace --locked` (toolchain pinned in
`rust-toolchain.toml`). Historical v4 rollout issues (`#1`–`#28`) are closed.
