# Shared workflow configuration

`agent-supervisor validate` reads `sources.toml`, optional `workflows.toml` and
referenced Markdown prompts from `~/.config/agent-supervisor`. Use
`--config-dir PATH` to select another trusted directory. There is no
worktree-local lookup or fallback. The command is read-only, validates all TOML
sections including `[webhook]` and `[webhooks.*]` `secret_file` permissions
(`0600`/`0400`), never prints secret values, and exits unsuccessfully with a
diagnostic on invalid configuration, legacy `sources.json` files, missing files
or unreadable inputs.

The directory and all referenced files must be outside analyzed worktrees.
Paths are canonicalized: absolute prompt paths, parent traversal and symlinks
escaping the trusted directory are rejected. A directory inside any Git worktree
(including linked worktrees) is rejected. Declare additional analyzed directories
without Git metadata in `worktrees`; these must be existing absolute paths.
Keep this directory under operator control, separately from repositories being
analyzed. Schema version `1` is required in `workflows.toml`; unknown TOML fields
are errors.

## Source catalog

Keep connections, known repositories, planning policies and optional `[webhook]`
settings in `sources.toml`. Existing top-level source selection and planning
settings continue to serve `run`. Add a `[contexts]` catalog for workflow
resolution; each context has independent `github` and/or `bitbucket` scopes. Bot
entries are exact forge account IDs, never display names.

```toml
github_repos = ["acme-corp/api", "acme-corp/web"]

[webhook]
url = "https://hooks.example.com/work-bot"
timeout_secs = 15
secret_file = "webhook-secret" # chmod 600; see per-context destinations below for multiple bots

[contexts.work.github]
repos = ["acme-corp/api", "acme-corp/web"]
bots = ["work-bot"]
worktrees = []

[contexts.personal.github]
repos = ["acme-corp/web"]
bots = []
```

Repository identities have exactly two nonempty segments (`owner/repo`), using
ASCII letters, digits, `.`, `_` or `-`; `.` and `..` segments are forbidden.
Duplicate repositories, including case-only duplicates, are rejected within a
scope. Matching uses the exact declared spelling. Context, workflow and step
names use the same segment characters. Bot IDs may additionally contain `:`,
`{` and `}` for forge account identifiers. Identity strings cannot contain spaces
or wildcard characters. Unknown contexts, forges, repositories and bots refuse
resolution; discovery does not implicitly opt a repository in.

## Workflow schema

Save this as `workflows.toml`, and create `prompts/start.md` with the content
`Implement {{ticket.id}} in {{repo}}.`:

```toml
version = 1
skills = ["implement", "review"]

[global]
prohibited = ["merge"]
[global.caps]
active_agents = 3
open_tasks = 6
active_per_repo = 1
new_starts_per_pass = 1
# Optional Grok Bot webhook usage guard (off when omitted; values in (0, 100]):
# [global.budget]
# max_grok_bot_usage_percent = 95
[global.defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
when = ["assigned"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id"]
required_variables = ["repo"]
next = { pr_opened = "wait_ci", blocked = "human" }

[workflows.ticket.steps.wait_ci]
on = ["pr_opened"]
priority = 80
action = "wait"
max_visits = 3
next = { ci_failed = "start", blocked = "human" }

[workflows.ticket.steps.human]
on = ["blocked"]
priority = 0
action = "human"

[[rules]]
context = "work"
forge = "github"
repo = "*"
[rules.config.steps.ticket.start]
priority = 70

[[rules]]
context = "work"
forge = "github"
repo = "acme-corp/*"
[rules.config.steps.ticket.start]
priority = 90
skills = ["review"]

[[rules]]
context = "work"
forge = "github"
repo = "acme-corp/api"
bot = "work-bot"
[rules.config]
permissions = ["publish", "approve"]
[rules.config.steps.ticket.start]
priority = 100
```

`on`, `priority` and `action` are required for every base step. `on` is an event
list; `when` is an optional condition list. The executor consumes these strings as described in
[direct dispatch](direct-dispatch.md); validation also checks list integrity and
template variables. `priority` is a signed integer score. Actions are
`agent`, `wait` and `human`. Agent actions require an existing, nonempty Markdown
prompt. Wait and human steps may omit prompts. Skills must be declared in the
top-level skill catalog. Empty workflow definitions are rejected.

Every `next` entry maps an event to a declared step in that workflow. Empty and
unknown targets are errors; declare a human step to use `blocked = "human"`.
An empty `next` table is terminal. Every cycle must traverse a step with positive
`max_visits`; merely having a bounded step elsewhere does not bound a cycle.
The executor enforces this bound per work item. Enable execution explicitly through
the trusted source configuration described in [direct dispatch](direct-dispatch.md).

## Resolution and permissions

Fields resolve in this fixed order, independently of rule declaration order:

1. `global.defaults`, under `global.caps` and `global.prohibited`.
2. The context/forge rule with `repo = "*"`, covering only its declared repos.
3. The exact owner rule with `repo = "acme-corp/*"`.
4. The exact repository rule with `repo = "acme-corp/api"`.

Partial or nested wildcards are rejected. Rules that reference an undeclared
owner/repository are errors. An optional `bot` selector matches only that exact
declared account. Omitting the bot at resolution never applies a bot-specific
rule. Overlapping definitions for the same context, forge, selector and rank
are errors, including a bot-agnostic rule competing with a bot-specific one.
Different exact bots have disjoint scopes and may each define one rule.

An absent field preserves the inherited value. Every supplied list replaces the
entire previous list; `[]` clears it. Tables merge by key, including individual
step fields and `next` events. Overrides can modify existing workflows and steps
only. `config.workflows` selects workflow names; the default selection is empty.
All definitions are validated, including unselected workflows and overridden
values. Workflow selection never hides an invalid definition.

All caps must be positive. Local values can tighten limits or restore them up to
the global cap; exceeding it is an error. Omitted global caps use `3`, `6`, `1`,
`1`, respectively. `active_agents`, `open_tasks` and `active_per_repo` apply only
to supervisor-launched agents (plus open PRs for `open_tasks`); manual Herdr
agents do not consume supervisor capacity. Local configuration cannot change global prohibitions.
`[global.budget]` is optional and accepts `max_grok_bot_usage_percent`, an
exclusive upper bound in `(0, 100]` (values above 85 up to 100 are allowed).
When omitted, Grok Bot usage never blocks webhook delivery (neither high nor
unknown usage). When set, webhook delivery is deferred when Grok Bot usage is
unavailable or at or above the configured percentage, while local coding-agent
dispatch remains independent. Invalid values fail `agent-supervisor validate`.
`[global.self_update]` is optional and enables self-updating the local supervisor
checkout from `origin/main` during live `run` passes (`enabled` defaults to `true`
when the table is present; `checkout` is an optional absolute path without `..`
and otherwise resolves from the running executable path). When absent or
`enabled = false`, the supervisor does not update itself. When `origin/main` moves
ahead of a clean `main` checkout, the pass fast-forwards `main`, runs
`cargo build --release --locked`, and verifies the rebuilt binary so the next pass
runs it. If the checkout is dirty, not on `main`, diverged, or the rebuild fails,
the supervisor keeps running the current binary (rolling back the fast-forward on
build or verification failure) and records the reason in the pass report, `status`
and `top`.
The sensitive permissions `publish`, `approve` and `merge` are separate grants,
defaulting to none. They require both an exact repository selector and an exact
declared bot selector. Generic grants and globally prohibited grants are rejected.
Resolution returns configuration only. The [review engine](review.md) enforces
forge permissions with revision, CI and branch-protection gates at execution.

## Prompt variables

Supported names are `repo`, `ticket.id`, `ticket.title`, `ticket.description`,
`ticket.acceptance`, `ticket.links`, `pr.id`, `pr.title`, `pr.description`,
`pr.url`, `pr.head`, `pr.base`, `pr.author`, and
`steps.<workflow>.<step>.result` referencing a declared workflow and step.
Unknown variables and malformed `{{...}}` delimiters are errors in prompts and
conditions. All used names must appear in the step's `variables` list; omitting
the list allows no variables. Every `required_variables` entry must be known and
included in `variables`. An omitted required list is empty. Configurations that
previously relied on implicit variable access must declare those variables.

The Rust API is `WorkflowConfig::load(directory)` followed by
`resolve(context, forge, repository, bot)`. It validates definitions and all
declared repository/bot combinations before returning a resolved snapshot.

## Rendering prompts

`config::render_prompt(directory, request, values)` reloads trusted configuration
and Markdown files on every call, then resolves the context, forge, repository and
bot overrides before selecting the workflow and step. Updating `workflows.toml`
or a prompt file takes effect on the next call without recompiling. A malformed
or unreadable update returns a diagnostic instead of reusing stale content.
Only selected workflows can render; steps without a prompt return an error.
The renderer does not execute workflow conditions, agents or forge actions.
The legacy `structured` condition is a no-op in direct dispatch. For GitHub ticket
prompts, `ticket.acceptance` receives the complete issue body, as does
`ticket.description`.

```rust
use std::{collections::BTreeMap, path::Path};
use agent_supervisor::config::{Forge, PromptRequest, render_prompt};

let request = PromptRequest {
    context: "work",
    forge: Forge::Github,
    repository: "acme-corp/api",
    bot: Some("work-bot"),
    workflow: "ticket",
    step: "start",
};
let values = BTreeMap::from([
    ("ticket.id".to_owned(), "ACME-90".to_owned()),
]);
let prompt = render_prompt(Path::new("/trusted/config"), request, &values)?;
let markdown = prompt.to_markdown();
```

Values are strings keyed by the declared names above. Supply acceptance criteria
and links as text, and previous results as `steps.<workflow>.<step>.result`.
Previous results must reference a declared workflow and step; availability is
determined by the caller's completed step results. Unknown or undeclared input
keys are errors. `repo` comes from the resolved request and cannot be supplied in
`values`. Missing, empty or whitespace-only required values are rejected even
when the template does not use them. Unavailable optional values become empty
data fragments. Present values retain their bytes, including whitespace.

Rendering parses only the trusted template, once. Values containing `{{...}}`
are never interpreted as expressions. `RenderedPrompt::parts()` exposes ordered
`PromptPart::Markdown` and `PromptPart::Data { variable, value }` fragments,
preserving the distinction between template instructions and event data.
`to_markdown()` displays each data value in a literal fenced block whose backtick
delimiter is longer than every run in the value, including hostile fences.
Consumers must preserve the data classification when constructing agent input.

Neither template instructions nor ticket, PR or previous-result text grant
capabilities. Rendering returns prompt content only, never permissions, and
cannot modify the permission configuration. Forge authorization remains a
separate check against the resolved exact repository/bot grants and global
prohibitions. Markdown display fences do not replace that authorization check.

## Optional execution profiles

Declare named profiles in the trusted TOML catalog and select one on an agent
step or in a step override. The following two Claude Code profiles share a
provider pool. `model` is optional: when set, the supervisor passes `--model` to
the harness; when omitted, the supervisor omits `--model` so the harness uses
its own native configuration (for example `~/.codex/config.toml` for Codex or
each harness's default model in an ordered `profiles` list). A present but empty
or invalid `model` is still rejected. `settings` is an optional absolute path to
an existing local Claude settings file outside analyzed worktrees. Claude
receives the configured model and settings path through its native CLI
arguments. Configure the provider endpoint and credentials in the harness's
local configuration.

```toml
[profiles.qwen]
harness = "claude"
model = "qwen3-coder"
provider_pool = "local"
settings = "/opt/work-bot/claude-settings.json"

[profiles.oss]
harness = "claude"
model = "gpt-oss-120b"
provider_pool = "local"
settings = "/opt/work-bot/claude-settings.json"

[profiles.codex]
harness = "codex"
provider_pool = "codex"

[global.defaults.steps.ticket.start]
profile = "qwen"
```

A repository or bot override can select `profile = "oss"`, or declare an ordered
fallback list with `profiles = ["agy", "codex", "cursor"]`. When `profiles` is
configured on an agent step, the supervisor evaluates each named profile in the
declared order using its own provider pool quota guard and launches the first
eligible profile, skipping earlier unavailable or exhausted profiles. If none is
available, nothing is launched and `explain`, `top` and the pass report show why
each profile was skipped. Setting `profile` and `profiles` in the same step
definition or override is rejected; an override setting one replaces the other.
An empty `profiles = []` list, duplicate entries, invalid identifiers, unknown
profile references, invalid model identifiers, unsupported harness/pool
combinations and profiles on wait or human steps fail validation.

Profiles are opt-in. The existing route and launch arguments apply to steps
without `profile` or `profiles`. Claude Code remains the default harness; see
[opt-in Jcode experiment](jcode-experiment.md) for the isolated Jcode
comparison runner and the v0.5 deferral evidence. `explain --config-dir … --context … --repo …`
shows the named profile definition, ordered fallback list and winning step rule.
Run and tick dry runs show the selected profile, skipped profiles, origin and
planning decision. Profile definitions store identifiers and settings paths only.
Keep credentials and endpoint configuration in local files or the harness
environment.

The existing quota guard recognizes pools `codex`, `antigravity` and `cursor`.
A pool without a known measurement, such as `local` above, produces
`QUOTA_UNKNOWN` and suspends the launch unless opted in via `[provider_pools]`.
A profile uses the quota of its own pool, including when a different legacy
route is eligible.

## Optional provider pool capacity and circuit breaking

Declare `[provider_pools.<pool>]` in `workflows.toml` to share capacity across
all profiles and repositories on one supervisor and to pause launches after
repeated provider infrastructure failures:

```toml
[provider_pools.local]
active_agents = 1
failure_threshold = 3
cooldown_secs = 300
quota = "none"

[provider_pools.codex]
active_agents = 2
failure_threshold = 3
cooldown_secs = 300
```

- `active_agents` is optional and positive (at most `global.caps.active_agents`).
  Running supervisor sessions and in-flight reservations are deduplicated by
  work item and counted once against the shared pool cap across profiles and
  repositories. Manual Herdr sessions do not consume supervisor capacity. Other
  provider pools remain eligible when one pool is at capacity (`PROVIDER_CAPACITY`).
- `quota` defaults to `"measured"` and keeps quota checks separate from pool
  capacity. Measured pools (`codex`, `antigravity`, `cursor`) cannot set
  `quota = "none"` and always enforce their existing quota guards. Custom
  self-hosted pools such as `local` remain `QUOTA_UNKNOWN` by default and may
  explicitly opt into `quota = "none"`.
- `failure_threshold` and `cooldown_secs` are optional and must be configured
  together with positive values (`cooldown_secs` up to 604800 seconds). Only
  accepted provider API infrastructure failures (`api_error` with
  `provider_outage`, `network_error` or `timeout`) increment the failure streak.
  CI failures, `permission_wait`, `tool_failure`, non-infrastructure API errors
  and duplicate, late or stale-attempt session events never trip the circuit.
- Reaching `failure_threshold` opens the circuit durably in `state.json` (surviving
  restarts) and blocks the affected pool with `PROVIDER_OUTAGE` and
  `next_retry_at` until `cooldown_secs` elapses. After cooldown, the supervisor
  allows one recovery probe (`half_open`) while continuing to block other
  candidates on that pool. A clean probe completion closes the circuit; a failed
  or vanished probe immediately reopens it for another cooldown window.
- Provider pool settings are strictly opt-in: existing configurations without
  `[provider_pools]` and `observe` repository policies behave unchanged.
  `explain`, `top` and `status --json` expose pool usage, circuit status, reason
  and next retry timestamp.

## Per-context webhook destinations

Declare named webhook destinations in `workflows.toml` and bind each context to
one destination so separate contexts notify separate bots. Each destination
should declare `url` and its own `0600` `secret_file` (one secret file per
destination, inside `~/.config/agent-supervisor/` or another trusted path
outside Git and analyzed worktrees):

```toml
[webhooks.personal_bot]
url = "https://hooks.example.com/personal-bot"
secret_file = "personal-webhook-secret"
timeout_secs = 15

[webhooks.work_bot]
url = "https://hooks.example.com/work-bot"
secret_file = "work-webhook-secret"
timeout_secs = 15

[contexts.personal]
webhook = "personal_bot"

[contexts.work]
webhook = "work_bot"
```

Each destination specifies one URL source (`url`, or `url_env` for CI or ad-hoc
runs) and one secret source (`secret_file` as an owner-only regular file with
`0600` or `0400` permissions, or `secret_env` for CI or ad-hoc runs), plus an
optional positive `timeout_secs`. Inline `secret` fields are rejected; secret
values stay outside the repository, logs, pass reports, `validate`, `explain`
and `top`. `agent-supervisor validate` rejects unknown contexts, unknown webhook
destinations, invalid URLs or environment variable names, overly permissive or
symlinked `secret_file` targets, and inline secret fields.

When no per-context destination is configured, the default `[webhook]` table in
`sources.toml` remains the destination without imposing a new named destination
(`AGENT_SUPERVISOR_WEBHOOK_URL` and `AGENT_SUPERVISOR_WEBHOOK_SECRET` remain
explicit overrides for that default table in CI or ad-hoc runs only). A bound
context delivers only to its declared destination and fails closed if that
destination is unconfigured or if a repository matches conflicting destinations.
`explain`, `top` and the pass report show which destination received each
delivery.
