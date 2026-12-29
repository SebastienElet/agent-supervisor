# Agent Supervisor

## Pointers

- Lifecycle contract: `crates/agent-supervisor-domain/src/lifecycle/`
- Workflow prompt configuration: `crates/agent-supervisor-config/src/` (`workflow.rs`, `prompt.rs`)
- Validation commands: `.github/workflows/ci.yml`
- Runtime and release target: macOS arm64 (`.github/workflows/release.yml`)

## Conventions

- Write issues, commits, and pull requests in English.
- Use Conventional Commits for commits and pull request titles.
- Include `Closes #<number>` in every pull request except Dependabot.
- Do not commit progress ledger files.
