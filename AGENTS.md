# Agent Supervisor — Contributor Instructions

## Architecture and boundaries

- **Lifecycle contract:** `crates/agent-supervisor-domain/src/lifecycle/` is the canonical typed lifecycle contract. Do not duplicate it in parallel state structures or prose copies.
- **Configuration-driven behavior:** Runtime behavior comes from operator configuration (`crates/agent-supervisor-config/`). Read dispatch and review policies from that configuration instead of hardcoding them.
- **Configurable prompts:** Keep workflow instructions in configurable Markdown prompts rather than embedding them in the binary.
- **Incremental evolution:** Evolve the existing system incrementally; do not rewrite it from scratch.

## Platform and validation

- **Target platform:** Runtime and releases target **macOS arm64** (`aarch64-apple-darwin`). Development and tests support macOS and Linux (including WSL with LF checkouts); native Windows is unsupported.
- **Native validation commands** (toolchain pinned in `rust-toolchain.toml`, also enforced in `.github/workflows/ci.yml`):
  - `cargo fmt --all --check`
  - `cargo clippy --workspace --locked --all-targets -- -D warnings`
  - `cargo test --workspace --locked`
- **Source size gate:** Keep Rust files under `src/` and `crates/*/src/` within the CI 500-line limit.

## Contribution conventions

- Write issues, commits, and pull requests in English.
- Use Conventional Commits for commit messages and PR titles; merge pull requests with squash merges.
- Include `Closes #<number>` in every pull request description except Dependabot PRs.
- Do not commit progress ledger files.
