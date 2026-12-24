# Agent Supervisor

A local, deterministic supervisor for coding agents. On each pass, it collects
forge activity (`gh`, `bkt`, `linear`), local Herdr sessions, and coding-agent
quotas (`codexbar`), computes a deterministic queue with
`plan(snapshot, policy, state, now)`, and coordinates direct workflow dispatch,
webhook notifications, merged GitHub PR cleanup, scoped PR reviews, and
blocked-incident tracking.

## How a pass works

Each machine runs its own local supervisor (typically via `launchd` every 120
seconds, or manually). Observations are normalized, compared against saved
state, and evaluated by a pure planner before any external action runs.

```mermaid
flowchart TD
    trigger["Timer or manual CLI pass"] --> collect["Local reads: herdr, codexbar, gh / bkt / linear"]
    state[("Saved state: state.json")] --> plan
    collect --> plan["Pure planner: plan(snapshot, policy, state, now)"]
    plan --> preview["tick --dry-run: in-memory preview only"]
    plan --> dry["run --dry-run: isolated dry-run/ state"]
    plan --> obs["run --observation-only: live state + eligible cleanup"]
    plan --> live["run: live state, dispatch, webhooks, cleanup, incidents"]
    live --> state
    obs --> state
    state --> inspect["Read-only inspection: status, explain, top"]
```

Decisions follow an explicit lifecycle persisted in `state.json`:

- **`pending`**: re-evaluated against fresh observations on every pass. Guards
  include the 85% coding-agent quota threshold, unknown-quota suspension, a
  10-minute debounce, a rolling cap of 4 wake-ups per hour, an optional weekday
  window under `[planning.wakeup]`, and an optional Grok Bot usage limit under
  `[global.budget] max_grok_bot_usage_percent` in `workflows.toml`.
- **`sent`**: webhook POST accepted (`2xx`). If no claim or handled record
  appears within `ack_timeout_secs` (default 1800 s / 30 min), the decision is
  re-evaluated and may retry up to `max_attempts` (default 3) under
  `[planning.webhook_retry]`.
- **`claimed`**: the downstream bot holds an exclusive 20-minute lease and
  checks its claim before acting.
- **`handled`**: completion recorded and lease released.
- **`awaiting_human`**: delivery retry limit reached; no further automatic
  deliveries run until acknowledged or obsolete.
- **`obsolete`**: archived automatically when a complete source refresh shows
  the underlying PR merged, closed, or no longer open.

## First-run path

### Prerequisites and source requirements

Authentication stays inside the local CLIs (`gh`, `bkt`, `linear`);
`agent-supervisor` does not store forge tokens.

- **Forge / tracker CLI** (at least one source must be selected):
  - `gh` for GitHub repositories (`github_repos` or `--repo OWNER/NAME`)
  - `bkt` for Bitbucket Cloud (`bitbucket_repos`, `--bitbucket-repo`, or
    `--bitbucket-discover`; optional `--bkt-context NAME`)
  - `linear` for Linear teams (`linear_team` or `--linear-team`; optional
    `--linear-workspace`, `--linear-assignee-id`)
- **Local runtime CLIs**: `herdr` for coding-agent session snapshots (and
  direct dispatch or worktree cleanup when enabled) and `codexbar` for quota
  routing.
- **Source combination rule**: GitHub repositories and a Linear team cannot be
  combined in the same pass. Bitbucket can run alone or alongside either.

### Configuration location, permissions and state paths

- **Trusted configuration directory**: defaults to
  `~/.config/agent-supervisor/` (`sources.toml`, optional `workflows.toml`, and
  referenced Markdown prompts). Override with `--config PATH` on `run`/`tick`
  or `--config-dir PATH` on `validate`/`migrate`/`explain`/`review`.
- **Trust boundary**: the configuration directory and every referenced file
  must live outside any Git repository or analyzed worktree. Escaping symlinks
  and parent traversal (`..`) are rejected.
- **Webhook secret permissions**: an optional `[webhook]` `secret_file` must be
  a regular file (never a symlink) with owner-only permissions (`0600` or
  `0400`).
- **State directory**: defaults to `$XDG_STATE_HOME/agent-supervisor` when
  `XDG_STATE_HOME` is absolute, otherwise `$HOME/.local/state/agent-supervisor`.
  Override with `--state-dir PATH`.
- **Legacy JSON configs**: `sources.json` is no longer read and fails closed.
  Migrate with `agent-supervisor migrate --dry-run`, `agent-supervisor migrate`,
  and `agent-supervisor validate`.

### Step-by-step first run

1. **Create `~/.config/agent-supervisor/sources.toml`** outside any Git
   checkout with a read-only source selection:

   ```toml
   github_repos = ["acme-corp/service"]
   ```

   Without a `[planning.repositories."..."]` entry, every repository defaults
   to `observe`: events stay visible without agent dispatch, cleanup, or forge
   mutation.

2. **Validate configuration** (read-only; prints no secrets, writes no files):

   ```sh
   agent-supervisor validate
   ```

3. **Preview one pass against live state** (reads live sources, Herdr, and
   `codexbar`; creates no state directory or lock, writes no files, dispatches
   nothing, sends no webhooks, and runs no cleanup):

   ```sh
   agent-supervisor tick --dry-run --json
   ```

4. **Test persistence in an isolated dry-run directory** (acquires a dry-run
   lock and writes simulated state under `<state-dir>/dry-run/`; sends no
   webhooks and performs no Herdr dispatch, cleanup, or incident publication):

   ```sh
   agent-supervisor run --dry-run
   agent-supervisor status --dry-run
   agent-supervisor top --dry-run --snapshot --view queue
   ```

5. **Run against live state** (acquires the live lock and writes
   `<state-dir>/state.json` and `observations.json`):

   ```sh
   agent-supervisor run --observation-only
   agent-supervisor status
   agent-supervisor explain
   ```

   Once specific repositories are opted into `assigned` or `trusted` policies
   and workflow or webhook settings are verified, remove `--observation-only`
   for normal live passes.

## Simulation modes and observation controls

Each execution mode allows a different set of side effects:

| Mode | State and lock | Webhooks and direct agent launches | Incident publication | Merged GitHub PR cleanup |
| --- | --- | --- | --- | --- |
| `tick --dry-run` | Read-only against live `<state-dir>/state.json`; creates no directory or lock | Disabled | Disabled | Disabled |
| `run --dry-run` | Persists simulated state under `<state-dir>/dry-run/` with a dry-run lock | Simulated only (no HTTP POST, no Herdr mutations) | Disabled | Disabled |
| `run --observation-only` | Persists live state under `<state-dir>/` with the live lock | Disabled | Disabled | Active for eligible `sources.toml` `github_repos` (`assigned` or `trusted`) |
| `run` (live) | Persists live state under `<state-dir>/` with the live lock | Active for eligible repositories | Active when opted in under `[incidents]` | Active for eligible `sources.toml` `github_repos` (`assigned` or `trusted`) |

`tick` requires `--dry-run` explicitly and exits with an error if omitted. See
[Planning and inspection](docs/planning-inspection.md) and
[Run sources](docs/run-sources.md) for full semantics.

### `observe` repository policy vs. `--observation-only`

These two controls operate at different scopes and differ on live cleanup:

- **`observe` repository policy** (per-repository setting in `sources.toml`,
  and the default for any repository without an `assigned` or `trusted` rule
  under `[planning.repositories]`): keeps events visible in observations and
  planning while blocking direct agent dispatch, merged GitHub PR cleanup, and
  forge mutations for that repository. An explicit `observe` policy on
  `[incidents].target` also vetoes incident publication writes to that target.
- **`--observation-only` CLI flag** (pass-wide flag on `agent-supervisor run`):
  persists live state while suppressing webhook wake-ups, direct agent
  launches, and incident publication for that pass. Unlike an `observe`
  repository policy, it does **not** disable live merged GitHub PR cleanup for
  repositories listed in `sources.toml` `github_repos` with `assigned` or
  `trusted` policies.

## Commands

| Command | Role |
| --- | --- |
| `route` | Choose an agent from available quotas (`--json`) |
| `digest` | Collect normalized GitHub or Bitbucket repository activity (`--repo`, `--forge`, `--json`) |
| `digest-linear` | Collect normalized Linear ticket activity through the local CLI (`--team`, `--workspace`, `--assignee-id`, `--json`) |
| `run` | Compare state, produce events and decisions, and run eligible dispatch, webhooks, cleanup, and incidents |
| `tick` | Simulate one full pass in memory against live state without persisting or dispatching (requires `--dry-run`) |
| `explain` | Explain saved planning decisions and resolved workflow rule provenance |
| `status` | Read health, capacity, counters, and work digest from saved local state (`--json`) |
| `top` | Inspect and control the supervisor in a live terminal UI (`--snapshot`, `--view`) |
| `validate` | Validate trusted TOML configuration, `[webhook]` secret permissions, workflows, and prompts |
| `migrate` | Convert legacy `sources.json` and loose webhook files to TOML (`--dry-run`) |
| `review` | Run an opted-in PR review and fix workflow with revision-bound forge gates |
| `incidents` | List, qualify, bind, record, and publish sanitized blocked-incident evidence |
| `events` | Ingest and redact optional native coding-agent session events into the local spool |
| `experiment` | Run opt-in isolated adapter comparison experiments (`jcode`) |

Inspect full flags and defaults directly from the binary:

```sh
cargo run --locked -- --help
cargo run --locked -- tick --help
cargo run --locked -- run --help
```

## Operator console

Run `agent-supervisor top` for the interactive split-rail terminal UI, or
`agent-supervisor status` for a copyable single-shot digest. Both read saved
local state without acquiring the run lock or collecting external sources. See
the [operator console guide](docs/operator-console.md) for views, filters, and
keyboard controls.

![Operator console pipeline showing a blocked agent and an accepted webhook using synthetic data](docs/operator-console.png)

## Guides

### Workflows, sources, and planning

- [Run sources and planning policies](docs/run-sources.md) — `sources.toml`,
  `[webhook]`, legacy migration, Bitbucket polling, merged GitHub PR cleanup,
  repository policies, worktree overlap advisories, and loop detection warnings
- [Shared workflow configuration](docs/workflow-config.md) — `workflows.toml`,
  context catalogs, rule precedence, execution profiles, and provider pools
- [Direct workflow dispatch](docs/direct-dispatch.md) — `[dispatch]`, Herdr
  agent launch and resume, CI failure classification, and retry limits
- [Common workflow queue](docs/common-queue.md) — queue ordering, step scores,
  capacity caps, and Linear target resolution
- [Planning and inspection](docs/planning-inspection.md) — `tick --dry-run`,
  `status --json`, `explain`, and workflow rule provenance

### Operator console, incidents, and PR reviews

- [Operator console](docs/operator-console.md) — `top` views, keyboard
  controls, pause/ignore/relaunch actions, and `status` digest
- [Blocked incident loop](docs/incidents.md) — `incidents` qualification,
  sanitized publication scope, recovery, and validated fix memory
- [Scoped forge actions and review](docs/review.md) — `review` workflow opt-in,
  credential separation, and revision-bound GitHub/Bitbucket verdicts

### Additional references

- [Native session events](docs/session-events.md) — `events ingest` Claude Code
  hook redaction and local spooling
- [Autonomous outcome metrics](docs/outcome-metrics.md) — opt-in local outcome
  aggregates
- [Persisted state schema compatibility](docs/state-schema.md) — `state.json`
  upgrade rules and frozen fixtures
- [Opt-in Jcode experiment](docs/jcode-experiment.md) — `experiment jcode`
  verification matrix and v0.5 deferral verdict

## Development

Rust **1.98.1**, edition **2024**, with `rustfmt` and `clippy` is pinned in
`rust-toolchain.toml`. Rustup selects the toolchain automatically in this
checkout. The Cargo workspace contains the binary crate (`src/`) and nine
internal crates under `crates/` (`collect`, `config`, `domain`, `forge`,
`planning`, `process`, `runtime`, `store`, `webhook`). Direct dependencies use
exact versions and `Cargo.lock` is committed.

Run workspace tests from the repository root:

```sh
cargo test --workspace --locked
```

Run formatting and lint checks:

```sh
cargo fmt --all --check && cargo clippy --workspace --locked --all-targets -- -D warnings
```

The test suite under `tests/` and `crates/*/tests/` exercises the CLI surface
and version reporting, TOML configuration and migration, GitHub/Bitbucket/Linear
collection, planning and dry-run/live passes, webhook delivery, direct dispatch,
merged PR cleanup, scoped PR reviews, blocked incidents, session events,
operator-console inspection, and persisted state schema compatibility.

CI runs on Ubuntu 24.04 with path-selected `rust` and `workflows` (`actionlint`)
gates, an always-on `source-lines` gate enforcing a 500-line limit on every
`.rs` file under `src/` and `crates/*/src/`, and a final `ci` check that
accepts successful or skipped gates and rejects failures or cancellations.

Dependabot checks Cargo and GitHub Actions weekly with a three-day cooldown.
Same-repository Dependabot PRs, including major updates, are eligible for squash
merge after CI succeeds on their current head.

## Historical roadmap

The original v4 bootstrap and rollout plan was tracked in issues `#1`–`#28` (now
closed). The table below is kept as historical context; current behavior is
documented in the sections and guides above.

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
