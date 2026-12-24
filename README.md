# Agent Supervisor

A local, deterministic supervisor for coding agents. On each pass it reads
forge activity (`gh`, `bkt`, `linear`), Herdr sessions, and quotas (`codexbar`),
plans work with `plan(snapshot, policy, state, now)`, and coordinates direct
dispatch, webhooks, merged GitHub PR cleanup, PR reviews, and blocked incidents.

## First run

### Requirements and permissions

- **CLIs and sources**: authenticate through local CLIs (`gh`, `bkt`, `linear`;
  the supervisor stores no forge tokens), plus `herdr` and `codexbar`. Select
  at least one source via config or CLI flags. GitHub repositories and a Linear
  team cannot be combined; Bitbucket works alone or with either.
- **Trusted config**: `~/.config/agent-supervisor/` (`sources.toml`, optional
  `workflows.toml`, prompts; override with `--config` / `--config-dir`). Must
  live outside Git repositories and analyzed worktrees. Optional `[webhook]`
  `secret_file` must be a regular file (not a symlink) with `0600` or `0400`
  permissions. Legacy `sources.json` fails closed; run
  `agent-supervisor migrate --dry-run` then `agent-supervisor migrate`.
- **State directory**: `$XDG_STATE_HOME/agent-supervisor` (if absolute) or
  `$HOME/.local/state/agent-supervisor` (override with `--state-dir`).

### Steps and side effects

1. Create `~/.config/agent-supervisor/sources.toml` outside any Git checkout
   (repositories default to `observe`: no dispatch, cleanup, or forge writes):

   ```toml
   github_repos = ["acme-corp/service"]
   ```

2. Validate config (read-only; prints no secrets, writes nothing):

   ```sh
   agent-supervisor validate
   ```

3. Preview one pass against live state (reads sources; creates no state
   directory or lock, writes nothing, sends nothing, runs no cleanup):

   ```sh
   agent-supervisor tick --dry-run --json
   ```

4. Test persistence in isolation (acquires a dry-run lock and writes
   `<state-dir>/dry-run/`; sends no webhooks and runs no dispatch, cleanup, or
   incident publication):

   ```sh
   agent-supervisor run --dry-run
   agent-supervisor status --dry-run
   agent-supervisor top --dry-run --snapshot --view queue
   ```

5. Run against live state (acquires the live lock and writes
   `<state-dir>/state.json` and `observations.json`):

   ```sh
   agent-supervisor run --observation-only
   agent-supervisor status
   agent-supervisor explain
   ```

   Drop `--observation-only` once target repositories opt into `assigned` or
   `trusted` policies and delivery settings are verified.

## Simulation modes

| Mode | State and lock | Webhooks & dispatch | Incident publication | Merged GitHub PR cleanup |
| --- | --- | --- | --- | --- |
| `tick --dry-run` | Read-only against live state; no lock or writes | Disabled | Disabled | Disabled |
| `run --dry-run` | Writes `<state-dir>/dry-run/` with dry-run lock | Simulated only | Disabled | Disabled |
| `run --observation-only` | Writes live `<state-dir>/` with live lock | Disabled | Disabled | Active for eligible `sources.toml` `github_repos` |
| `run` | Writes live `<state-dir>/` with live lock | Active for eligible repos | Active if opted in | Active for eligible `sources.toml` `github_repos` |

`tick` requires `--dry-run` explicitly and exits with an error without it.

**`observe` policy vs. `--observation-only`:**

- **`observe` repository policy** (default per repo in `sources.toml` unless
  configured as `assigned` or `trusted`): keeps events visible while disabling
  agent dispatch, merged PR cleanup, and forge writes for that repo. An
  explicit `observe` policy on `[incidents].target` also vetoes incident
  publication to that target.
- **`--observation-only` CLI flag** (pass-wide on `run`): persists live state
  and suppresses wake-ups, direct agent launches, and incident publication,
  while still allowing live merged GitHub PR cleanup on `sources.toml`
  `github_repos` configured as `assigned` or `trusted`.

## Commands

| Command | Role |
| --- | --- |
| `route` | Choose an agent from available quotas (`--json`) |
| `digest` | Collect normalized GitHub or Bitbucket activity (`--repo`, `--forge`, `--json`) |
| `digest-linear` | Collect normalized Linear team activity (`--team`, `--workspace`, `--assignee-id`, `--json`) |
| `run` | Compare state, plan work, and run eligible dispatch, webhooks, cleanup, and incidents |
| `tick` | Preview one pass in memory without persisting or dispatching (requires `--dry-run`) |
| `explain` | Explain saved planning decisions and workflow rule winners |
| `status` | Print health, capacity, and work digest from saved state (`--json`) |
| `top` | Interactive terminal UI over saved state (`--snapshot`, `--view`) |
| `validate` | Validate trusted TOML config, `[webhook]` secret permissions, workflows, and prompts |
| `migrate` | Convert legacy `sources.json` and loose webhook files to TOML (`--dry-run`) |
| `review` | Run an opted-in PR review/fix workflow with revision-bound forge gates |
| `incidents` | List, qualify, bind, record, and publish sanitized blocked-incident evidence |
| `events` | Ingest and redact optional Claude Code session hooks into the local spool |
| `experiment` | Run opt-in isolated adapter comparison experiments (`jcode`) |

```sh
cargo run --locked -- --help
cargo run --locked -- tick --help
cargo run --locked -- run --help
```

## Operator console

`agent-supervisor top` opens the live terminal UI and `agent-supervisor status`
prints a single-shot digest; both read saved state without acquiring the run
lock or polling sources. See [docs/operator-console.md](docs/operator-console.md).

![Operator console pipeline showing a blocked agent and an accepted webhook using synthetic data](docs/operator-console.png)

## Guides

- [Run sources and planning policies](docs/run-sources.md) — `sources.toml`, `[webhook]`, cleanup, policies, overlaps, and loop warnings
- [Shared workflow configuration](docs/workflow-config.md) — `workflows.toml`, context catalogs, rules, profiles, and provider pools
- [Direct workflow dispatch](docs/direct-dispatch.md) — `[dispatch]`, Herdr launches, and CI retry bounds
- [Common workflow queue](docs/common-queue.md) — priority ordering, step scores, caps, and Linear targets
- [Planning and inspection](docs/planning-inspection.md) — `tick --dry-run`, `status --json`, and `explain`
- [Operator console](docs/operator-console.md) — `top` views, keyboard controls, and `status` digest
- [Blocked incident loop](docs/incidents.md) — `incidents` qualification, sanitized publication, and fix memory
- [Scoped forge actions and review](docs/review.md) — `review` workflow opt-in and revision-bound verdicts
- [Native session events](docs/session-events.md) — `events ingest` Claude Code hook redaction
- [Autonomous outcome metrics](docs/outcome-metrics.md) — opt-in local outcome aggregates
- [Persisted state schema compatibility](docs/state-schema.md) — `state.json` upgrade rules
- [Opt-in Jcode experiment](docs/jcode-experiment.md) — `experiment jcode` evaluation and v0.5 deferral

## Development

Rust **1.98.1** (edition **2024**, `rustfmt` and `clippy`) is pinned in
`rust-toolchain.toml`, with exact dependency versions in `Cargo.toml` and a
committed `Cargo.lock`.

```sh
cargo test --workspace --locked
cargo fmt --all --check && cargo clippy --workspace --locked --all-targets -- -D warnings
```

Tests under `tests/` and `crates/*/tests/` cover the CLI surface, TOML config
and migration, forge/tracker collection, planning, dry-run and live passes,
webhooks, direct dispatch, cleanup, PR reviews, incidents, session events, TUI
inspection, and persisted state compatibility. CI runs on Ubuntu 24.04 with
path-selected `rust` and `workflows` (`actionlint`) gates, a 500-line limit on
each `.rs` file under `src/` and `crates/*/src/`, and a final `ci` check.
Dependabot checks Cargo and GitHub Actions weekly with a three-day cooldown and
auto-squashes green same-repo PRs.

## Historical roadmap

The original v4 bootstrap and rollout plan was tracked in issues `#1`–`#28` (all
closed). Current behavior is documented above.

<details>
<summary>Original v4 issue breakdown (#1–#28)</summary>

| Area | Issues |
| --- | --- |
| Foundation | [#1 Bootstrap](../../issues/1) · [#2 CI and Dependabot](../../issues/2) |
| Local inputs | [#3 Normalized state](../../issues/3) · [#4 Quota routing](../../issues/4) · [#5 Herdr snapshot](../../issues/5) · [#6 GitHub digest](../../issues/6) |
| Decisions and ownership | [#7 Atomic state](../../issues/7) · [#8 Dry-run loop](../../issues/8) · [#9 Exclusive leases](../../issues/9) |
| Wake-up policy | [#10 Debounce and hourly cap](../../issues/10) · [#11 Blocked-work detection](../../issues/11) · [#12 Budget guards](../../issues/12) |
| Delivery and scheduling | [#13 Signed webhook](../../issues/13) · [#14 launchd via dotfiles](../../issues/14) · [#15 Bot and health routines](../../issues/15) |
| Input and state failures | [#16 Network outage](../../issues/16) · [#17 Interrupted state write](../../issues/17) · [#18 Unknown quota](../../issues/18) · [#19 Partial GraphQL response](../../issues/19) |
| Recovery and timing | [#20 Accepted but unhandled webhook](../../issues/20) · [#21 Crash after action](../../issues/21) · [#22 Debounce acceptance scenario](../../issues/22) |
| Personal pilot | [#23 Three-day shadow run](../../issues/23) · [#24 Two-day limited wake-ups](../../issues/24) |
| Professional rollout | [#25 Isolation decision](../../issues/25) · [#26 Bitbucket adapter](../../issues/26) · [#27 Linear adapter](../../issues/27) · [#28 DOT transition](../../issues/28) |

</details>
