# Opt-in Jcode experiment

## Verdict

**Defer (no-go for v0.5 production dispatch).** Claude Code remains the default
harness. `workflows.toml` production profiles, `sources.json`, `observe`
repository policies, and installations without `jcode` are unchanged.

This decision rests on direct verification of pinned `jcode 1.11.7`
(`/opt/homebrew/bin/jcode`, `v1.11.7-dev`), `herdr 0.9.5`, and
`claude 2.1.353 (Claude Code)`. Two mandatory safety and lifecycle guarantees
required by `agent-supervisor` do not hold for `jcode 1.11.7`:

1. **Permissions and interactive approvals:** Headless `jcode run` has no
   interactive approval prompt. Its `pre_tool` policy hooks fail open on timeout
   or spawn/exit errors, and `permissionDecision: "ask"` returns a tool error
   instead of pausing for human approval.
2. **Herdr lifecycle and session correlation:** `herdr 0.9.5` does not include
   `jcode` in `herdr agent start --kind`, has no native `jcode` restore target,
   and Jcode's observer hooks do not emit `PermissionRequest` events or an
   authoritative `blocked` lifecycle.

`jcode` is therefore not added to production `WorkflowDispatcher` or
`workflows.toml` `Harness`. Instead, `agent-supervisor experiment jcode`
provides an opt-in, isolated comparison command with minimal CLI adapters so
matched tasks can be replayed safely once shared provider credentials and
upstream fixes exist.

## Verification matrix for pinned Jcode `1.11.7`

| Area | Status | Observed behavior (`jcode 1.11.7` / `herdr 0.9.5`) |
| --- | --- | --- |
| Launch | Partial (blocks production) | `jcode run --json` accepts `-p`, `-m`, `-C`, `--no-update`, `--no-serverless`, `--no-selfdev`, and a private `--socket`. `herdr 0.9.5` rejects `--kind jcode`. |
| Resume | Partial | `jcode run --resume <session-id>` resumes a native session and returns its `session_id`, but Herdr has no `jcode` restore target and `turn_start` hooks report `run` rather than `resume`. |
| Cancellation | Partial | No native `jcode run --timeout` or `--max-budget-usd` flag. Cancellation relies on external process termination (`SIGTERM`/`SIGKILL`) and `JCODE_RUN_AUTO_POKE=0`. |
| Permissions | Unsupported (blocks production) | No headless interactive approval prompt. `pre_tool` hooks fail open by design; `"ask"` cannot pause for human approval. |
| Telemetry | Partial | Usage telemetry (`Usage telemetry: enabled`) and release auto-update checks are enabled by default. Passing `JCODE_NO_TELEMETRY=1`, `DO_NOT_TRACK=1`, and `--no-update` disables them (`Usage telemetry: disabled`, `Opt-out source: environment`). |
| Session correlation | Partial (blocks production) | Headless JSON exposes `session_id`, but observer hooks are detached fire-and-forget spawns with no `PermissionRequest` hook, no structured `api_error` enum, and no Herdr `blocked` state authority. |

## Recorded limitations

- **Default provider auto-detection:** `jcode -p/--provider` defaults to `auto`
  (resolving to `Antigravity` via `/opt/homebrew/bin/agy` on the verification
  host), and a running shared daemon ignores startup provider/tool flags. The
  adapter refuses `provider = "auto"`, isolates each run on a private
  `--socket`, and flags any provider or model mismatch in output as
  `refused_provider_drift` (`verdict.decision = "no_go"`).
- **Token normalization:** Jcode documents that provider-reported token counts
  are not normalized across providers (for example, cached input inclusion
  differs between OpenAI and Anthropic). When either adapter omits or partially
  reports token usage, the experiment keeps `token_usage` as `null` (`unknown`)
  rather than coercing it to `0`.
- **Resource measurements:** Elapsed wall-clock time (`elapsed_ms`) and stream
  sizes (`stdout_bytes`, `stderr_bytes`) are always recorded. Peak RSS
  (`peak_rss_kib`) is sampled from `/proc/<pid>/status` on Linux and reported as
  `null` when unavailable or on non-Linux hosts.
- **No live provider replay on the verification host:** On the host where
  `jcode 1.11.7` was verified, `claude auth status` reported `loggedIn: false`
  (`authMethod: "none"`) and `jcode auth status` reported no shared configured
  provider credentials (`claude`, `anthropic-api`, and `openai` were all
  `not_configured`). Live matched-task runs require operator credentials for a
  shared provider and model.

## Criteria to revisit adoption

Re-evaluate production adoption only after all four conditions hold on a new
pinned Jcode version and updated Herdr release:

1. Upstream Herdr supports `--kind jcode`, session restore (`jcode --resume`),
   and authoritative `blocked` / approval / interrupt / exit lifecycle states.
2. Jcode provides a fail-closed approval mechanism that pauses for human
   confirmation without executing gated tools on timeout or hook error.
3. Jcode enforces explicit provider and model pinning without silent fallback
   or shared-daemon flag overrides.
4. Matched-task replays on identical commits with shared credentials show
   comparable or better test pass rate, intervention count, elapsed time,
   resource use, and token efficiency relative to Claude Code.

## Opt-in matched-task replay usage

Create a JSON task specification outside analyzed repositories:

```json
{
  "repository": "/path/to/local/repo",
  "commit": "0123456789abcdef0123456789abcdef01234567",
  "provider": "claude",
  "model": "claude-sonnet-4-5",
  "max_budget_usd": "1.00",
  "timeout_secs": 120,
  "allowed_env_vars": ["ANTHROPIC_API_KEY"],
  "tasks": [
    {
      "id": "fix-parser",
      "prompt": "Fix the failing parser test without pushing.",
      "resume_prompt": "Verify formatting and test results.",
      "test_command": ["cargo", "test", "--locked"]
    }
  ]
}
```

Run a read-only dry run or observe-only check first (no worktrees created, no
agents launched):

```sh
agent-supervisor experiment jcode --spec /path/to/spec.json --dry-run --json
agent-supervisor experiment jcode --spec /path/to/spec.json --observe-only --json
```

Run the isolated matched-task comparison:

```sh
agent-supervisor experiment jcode \
  --spec /path/to/spec.json \
  --pinned-jcode-version 1.11.7 \
  --json
```

Use `--claude-bin` and `--jcode-bin` to point to explicit binaries (or fake
executables in CI).

## Safety guarantees enforced by the runner

- **Isolated worktrees from identical commits:** Each arm runs in a fresh
  temporary local clone detached at the resolved commit SHA. `origin` is
  removed and local `url.disabled://.pushInsteadOf` rules block `git push` over
  `https://`, `http://`, `ssh://`, and `git@`. The source repository is never
  mutated, and temporary worktrees are deleted and verified clean after each
  arm.
- **No publication or production writes:** The command never writes to
  `state.json`, `sources.json`, `workflows.toml`, Herdr, webhooks, or remote
  forges. Forge and webhook secrets (`GH_TOKEN`, `GITHUB_TOKEN`,
  `GH_ENTERPRISE_TOKEN`, `BKT_TOKEN`, `BITBUCKET_TOKEN`, `LINEAR_API_KEY`,
  `AGENT_SUPERVISOR_WEBHOOK_*`) are always stripped even if listed in
  `allowed_env_vars`.
- **No approval bypasses:** Claude Code runs with `--permission-mode default`
  and never passes `--dangerously-skip-permissions`,
  `--allow-dangerously-skip-permissions`, or `bypassPermissions`.
- **Pinned version and missing-binary isolation:** Before executing Jcode, the
  adapter runs `jcode version --json` with telemetry disabled and refuses any
  semver mismatch (`refused_version_mismatch`). If `jcode` is absent, the
  experiment marks Jcode `unavailable` while existing supervisor commands and
  Claude Code installations continue unaffected.
