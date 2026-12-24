# Agent Supervisor

A local, deterministic supervisor for coding agents. It collects facts on each Mac
and wakes Grok Bot when a decision needs attention: an agent to relaunch, a pull
request to handle, or a question for Sébastien.

**Current status: bootstrap.** The Rust CLI exposes `route`, `digest`, and `run`
as skeletons. Each command writes `<command>: not implemented yet` to stderr and
exits with code **1**. The workflow below describes the planned v4 behavior;
implementation is tracked in the [roadmap](#roadmap).

## Planned workflow

The personal Mac hosts the personal harness; the work Mac hosts the work harness.
Each uses local CLI tools to read its own state. The supervisor
normalizes those observations, compares them with the previous snapshot, and
keeps decisions pending until a wake-up is both useful and within the limits.

```mermaid
flowchart TD
    subgraph mac["On each Mac: personal or work harness"]
        timer["launchd: every 120 seconds"] --> run["agent-supervisor run"]
        run --> inputs["Local reads<br/>herdr api snapshot · codexbar<br/>gh / bkt / Linear CLI"]
        inputs --> normalized["Normalized state"]
        normalized --> compare["Compare snapshots"]
        previous[("Previous local state")] --> compare
        compare --> needed{"Decision needed?"}
        needed -- No --> previous
        needed -- Yes --> pending["pending<br/>Re-evaluate before sending"]
        pending --> ready{"Wake-up allowed?"}
        limits["10 min between wake-ups · max 4/hour<br/>Personal budget &lt; 2%/week<br/>Optional Grok Bot usage limit"] -.-> ready
        ready -- Wait --> pending
        ready -- Yes --> post["Signed POST to the Mac's bot routine"]
        post -- "2xx: accepted" --> sent["sent"]
        post -- "Network or HTTP failure" --> pending
    end
    post --> bot["Grok Bot webhook routine<br/>Personal bot / work bot"]
    bot --> lease["claimed<br/>Exclusive 20 min lease per decision"]
    lease --> action["Bot acts<br/>Use route to relaunch an agent<br/>Handle a PR or ask Sébastien"]
    action --> handled["handled<br/>Record completion and release the lease"]
    handled --> previous
```

The **Dev perso** bot runs the personal routine; the work developer bot runs the
work routine. The personal pilot comes first; professional rollout
is blocked on the isolation decision in [#25](../../issues/25).

The planned recovery rules distinguish delivery from completion:

- **`pending`**: decisions are re-evaluated against current state before delivery.
  An optional Grok Bot usage limit in `workflows.toml` defers wake-ups when
  usage is unavailable or reaches the configured percentage. Debouncing delays
  delivery while the local polling loop continues every 120 seconds.
  All user configuration uses TOML (`~/.config/agent-supervisor/sources.toml`
  and optional `workflows.toml`, including `[webhook]`); run
  `agent-supervisor validate` to verify configuration and secret-file
  permissions, or `agent-supervisor migrate` to convert a legacy `sources.json`
  setup.
- **`sent`**: a successful POST means accepted. If no lease or completion record
  appears within 30 minutes, the supervisor re-evaluates the decision before
  sending it again.
- **`claimed`**: the bot acquires an exclusive 20-minute lease and checks its claim
  number before each action. After expiry, existing action traces are checked
  before any retry.
- **`handled`**: completion is recorded and the lease is released. Decisions that
  are no longer justified become obsolete.

The planned personal automation budget is below 2% per week, including the daily
health reports. The initial limits are specified in
[#10](../../issues/10), [#12](../../issues/12), and [#15](../../issues/15);
the lease and recovery protocol is specified in
[#9](../../issues/9) and [#13](../../issues/13).

## Commands

| Command | Planned role | Available today |
| --- | --- | --- |
| `route` | Choose an agent from available quotas | Explicit error, exit 1 |
| `digest` | Read repository activity through a forge adapter | Explicit error, exit 1 |
| `run` | Compare state, produce decisions, and coordinate delivery | Explicit error, exit 1 |
| `validate` | Validate trusted TOML configuration, `[webhook]` secret permissions, workflows and prompts | Available |
| `migrate` | Convert legacy `sources.json` and loose webhook files to TOML | Available |

Show the available commands:

```sh
cargo run --locked -- --help
```

The `--json` and `--dry-run` interfaces described in the issues belong to later
implementation steps.

## Operator console

Run `agent-supervisor top` to follow agent stalls, supervisor decisions, and
Grok Bot webhook deliveries. The [operator console guide](docs/operator-console.md)
describes the views and keyboard controls.

![Operator console pipeline showing a blocked agent and an accepted webhook using synthetic data](docs/operator-console.png)

## Development

### Supported platforms

| Platform | Runtime and releases | Development and tests |
| --- | --- | --- |
| macOS arm64 (`aarch64-apple-darwin`) | Supported (release binary and Homebrew tap) | Supported |
| Linux | Not packaged for release | Supported (CI runs on Ubuntu 24.04) |
| Linux under WSL | Not packaged for release | Supported (build, lint, and test) |
| Native Windows (e.g. `x86_64-pc-windows-msvc`) | Not supported | Not supported |

Release binaries are built on `macos-15` for `aarch64-apple-darwin` and
published to the Homebrew tap with `depends_on :macos` and
`depends_on arch: :arm64`. Live runtime integrations expect a Unix/macOS host
(`launchd`, `herdr`, `codexbar`, POSIX `$HOME` / `$XDG_STATE_HOME` paths, and
Unix file permissions).

On Windows hosts, develop and run Cargo checks inside **Linux under WSL** from
a checkout with LF line endings. Do not use **native Windows** toolchains or
point native Windows builds at state directories:

- **State persistence:** atomic writes sync the parent directory via
  `File::open(dir)?.sync_all()` after `fs::rename`. Native Windows rejects
  opening a directory handle this way with access denied (error 5) after the
  target file has already been replaced.
- **Unix-only permissions and tests:** `[webhook]` `secret_file` permission
  checks (`0600` / `0400`), `migrate` secret tightening, and parts of the test
  suite depend on Unix filesystem APIs (`std::os::unix::fs`, `#![cfg(unix)]`).
- **Unverified lints and targets:** CI checks `rustfmt`, strict Clippy
  (`-D warnings`), and workspace tests only on Ubuntu 24.04; native Windows
  targets are not checked and can fail platform-specific lints (such as
  `large_enum_variant`).

### Toolchain and checks

Rust **1.98.1**, edition **2024**, with rustfmt and Clippy is pinned in
`rust-toolchain.toml`. Rustup selects the toolchain when a Cargo command runs in
this checkout. Direct dependencies use exact versions, and `Cargo.lock` is
committed.

Run the tests from the repository root:

```sh
cargo test --locked
```

Run formatting and lint checks:

```sh
cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings
```

The integration tests exercise the executable: help must list all three commands,
and every skeleton must fail explicitly with empty stdout. CI runs on Ubuntu
24.04, caches Rust build artifacts, and selects parallel Rust and workflow gates
by changed paths. The final `ci` check accepts successful or skipped gates and
rejects failures or cancellations.

Dependabot checks Cargo and GitHub Actions weekly with a three-day cooldown.
Same-repository Dependabot PRs, including major updates, are eligible for squash
merge after CI succeeds on their current head.

## Roadmap

The v4 plan is broken down into the following issues. The bootstrap supplies the
foundation; the remaining rows describe future work.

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
