# Direct workflow dispatch

Configure `checkout`, `policy`, `user`, and `workflows` directly on each repository in
the trusted `config.toml` used by `run` (with optional `[dispatch]` settings):

```toml
version = 1

[dispatch]
completion_confirm_secs = 300

[bitbucket]
bkt_context = "work"

[linear]
team = "ENG"
workspace = "work"
assignee_id = "linear-user-id"

[linear.targets]
"ENG-42" = ["acme-corp/web"]

[contexts.work]
bot = "work-bot"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
checkout = "/opt/work-bot/checkouts/service"
policy = "assigned"
user = "work-bot"
workflows = ["ticket"]

[contexts.work.repositories."acme-corp/web"]
forge = "bitbucket"
checkout = "/opt/work-bot/checkouts/web"
policy = "assigned"
user = "linear-user-id"
bot = "{work-bot-uuid}"
workflows = ["ticket"]
```

The directory containing `config.toml` is the trusted configuration directory holding
Markdown prompts as described in [workflow configuration](workflow-config.md). It must be
outside analyzed worktrees. Checkout paths identify existing repositories for both
`github` and `bitbucket` forges;
`herdr worktree create` creates the task checkout without changing user focus.
A repository also needs an eligible `policy` (`assigned` or `trusted`). Missing policies
and `observe` policies never authorize an agent launch. Existing source,
assignment, capacity and hourly guards apply, along with any configured weekday
window. The debounce applies to dispatches other than queued `issue_start` decisions.
Authentication stays inside the local CLIs (`gh`, `bkt` and
`linear`); the supervisor does not read or pass tokens. The selected
provider's usage and guard windows must all remain below 85%; unavailable quota
suspends launches. No new dependency or shell command interpolation is used.

## Supported forges and trackers

Direct dispatch resolves workflow rules using each repository's configured `forge`
(`github` or `bitbucket`):

- **GitHub repositories (`forge = "github"`)**: GitHub Issues (`ticket_ready`, `resume`)
  and pull requests (`pr_opened`, `ci_failed`, `ci_passed`, `review_requested`, `resume`)
  through `gh`.
- **Bitbucket Cloud repositories (`forge = "bitbucket"`)**: pull requests (`pr_opened`,
  `ci_failed`, `ci_passed`, `review_requested`, `resume`) through `bkt` (honoring
  `bitbucket.bkt_context` and `--bkt-context`).
- **Linear tickets (`[linear]`)**: ready and resumed tickets (`ticket_ready`, `resume`)
  through `linear` (honoring `linear.workspace` and `--linear-workspace`), dispatched into
  the unique managed GitHub or Bitbucket repository declared in `[linear.targets]`.
  Work branches use `<ISSUE-ID>-workflow` (for example `ENG-42-workflow`).

The direct executor consumes managed ticket and PR decisions for those forges and
trackers. Its triggers
are `ticket_ready`, `ci_failed`, `resume`, `review_requested`, `ci_passed` and
`blocked`. A previous step's `next` transition takes precedence over matching
`on` entries. Otherwise the highest resolved priority wins, with workflow/step
identity breaking ties. A known PR also resolves the intervening `pr_opened`
wait transition before a CI reaction. Resolved priorities feed the common queue and resolved
caps tighten its limits. A candidate with no matching step is excluded during planning,
with the unresolved event shown in the pass report and the inspection queue. Other
eligible candidates can still be dispatched. A candidate whose matched step uses
`wait` or `human` remains visible in the plan as `WORKFLOW_WAIT` or `WORKFLOW_HUMAN`
without consuming a launch slot or blocking other eligible candidates; live passes
record a `workflow_human` decision for eligible `human` steps without sending an
agent prompt. Conditions currently supported at the
execution boundary are `assigned` and `open`; unsupported or unmet conditions
refuse execution. The obsolete `structured` condition is accepted as a no-op.
For GitHub and Linear tickets, `ticket.acceptance` receives the complete issue body or
description. Step visit
limits are durable. Repository overrides are reloaded for every dispatch, and
prompt content and skills come from the same
configuration snapshot. Required values that are unavailable refuse execution.
Previous completed steps expose `steps.<workflow>.<step>.result` as `completed`,
scoped to the work item. Prompt data does not grant tool permissions.

Codex, `agy` and `cursor-agent` run through Herdr's native `agent start` command
(`--kind codex`, `agy` and `cursor`, respectively). Before creating or resuming,
the executor searches Herdr workspaces by task branch and verifies the checkout's
forge origin (`github.com` or `bitbucket.org`). Multiple matching panes require human selection. A busy, blocked
or unknown session is retained without sending another prompt. Blocked input
must be resolved by a human before a controlled resume.

After a terminal is observed and ready, the executor saves the workflow step
binding and submission counters before sending the prompt. Recovery confirms a
start after observing new working/blocked activity or a new completion counter.
An uncertain submission holds capacity only while its terminal exists. Closing
the workspace releases the binding and its active decisions on the next
successful Herdr observation. An interrupted launch before prompt submission
can safely search for a session again.

Finished work releases compute capacity. A single `done` or `idle` observation
with an advanced `completion_seq` does not complete a workflow step: completion
is confirmed only after the bound Herdr session stays `done` or `idle` with the
same `completion_seq` across consecutive passes for `completion_confirm_secs`
(positive integer seconds in `[dispatch]`, defaulting to `300`). Returning to
`working`, `blocked`, `unknown`, or advancing `completion_seq` on another turn
resets confirmation. A confirmed completed ticket step without its expected PR
(declared by a `pr_opened` transition) creates a `finished_without_pr` decision
and `missing_pull_request` incident when the live forge observation confirms the
absence. Immediately before delivering a `finished_without_pr` webhook, the
supervisor rechecks the bound Herdr session and withholds delivery if the
session is `working`, `blocked`, `unknown`, unconfirmed, or has started another
turn. Pending or sent `finished_without_pr` decisions become `obsolete` and the
matching `missing_pull_request` incident resolves when the bound Herdr session
returns to `working`, even if no PR exists yet. An unchanged issue with a live
completed binding keeps its step context. A new ticket update can trigger
another step. Closing the workspace removes the binding; completed step results
and attempt counters survive. Legacy reservations are read for migration and
omitted from subsequent state writes.

For red CI, both the check's `head_sha` and the live PR head must match the
normalized PR head, which is the revision the CI fix workflow expects. Immediately
before prompt submission, the executor rechecks the live remote PR head and
verifies the target terminal's checkout origin, branch and local `HEAD` commit
against that expected revision. When the local revision differs or cannot be
verified, the executor defers without sending a prompt, consuming a fix attempt
or modifying local changes. The executor classifies check output, and GitHub Actions job logs or Bitbucket Pipelines
step logs when available,
as code failure, infrastructure failure or unknown. Infrastructure and unknown
failures request human diagnosis without consuming a code fix attempt. Code fixes
are deduplicated by PR, head and check identity; at most two attempts are allowed
per PR, including across head changes and supervisor restarts. Attempt consumption
and failure identity are saved before submission, so an uncertain submission also
consumes its attempt. A later failure after the second attempt escalates.

A configured `ci_passed` wait/human step silently retires the green CI decision.
Herdr's explicit `blocked` status creates a human decision on the next poll,
subject to normal notification debounce. The three-hour no-progress threshold
remains the fallback. Notifications use the optional existing webhook; without
one, decisions remain visible in persisted state and inspection. These human
notifications do not reserve compute or require an available agent quota.

Without `dispatch`, the existing webhook delivery remains available. `--dry-run`
simulates scheduling without executing Herdr mutations; `tick --dry-run` previews
without writing state. `--observation-only` disables direct execution as well as
notifications.

Agent steps may opt into a named [execution profile](workflow-config.md#optional-execution-profiles).
The selected profile supplies the Herdr agent kind, model argument, optional
Claude settings path and quota pool. The execution binding records the resolved
profile and its rule origin before prompt submission. The supervisor records
profile use before starting an agent so an interrupted launch requires review
if the session cannot be identified. An existing session can
receive a profiled prompt only when the supervisor has evidence of its original
profile. An incompatible or unverified profile requires human review. The
supervisor relies on the operator's local harness configuration and records the
settings file path as part of the launch intent. Herdr's session observation
reports the harness kind and lifecycle, so manual in-session model changes
cannot be verified by the supervisor.

## Inactivity and review requests

An inactive pull request alone does not request human intervention or launch
an agent. Existing inactivity notices are archived when reevaluated. Operator
notifications that were delivered wait for acknowledgement after the timeout,
so the supervisor does not resend them automatically.

Periodic collection surfaces an outstanding review as `review_requested`
with its pull request identity. On Bitbucket Cloud, the repository must be
configured for collection with a user or an explicit reviewer. The read-only
adapter uses individual pull request details for reviewers and participants,
within its request budget. It uses the authenticated account of the selected
Bitbucket context unless a review reviewer is explicitly configured. On
GitHub it uses the `reviewRequests` connection with the engine reviewer or the
repository user. A direct review step can also use the configured bot when no
repository user is set. Incomplete review evidence defers review
delivery and leaves previously recorded decisions available for reevaluation.

### Direct review agents and pull request scope

To launch a review in Herdr, enable a workflow with an agent step triggered by
`review_requested` and leave the repository's [review engine](review.md)
unconfigured. The step can select a Claude or Codex profile.

When a direct review agent stops, its compute slot is released. The step completes
only after the forge shows a verdict by the requested account on that PR and head.
GitHub uses a submitted approval or changes-requested review for the exact commit,
or a verdict summary/comment bound to that head. Bitbucket Cloud accepts a
top-level PR comment or a comment on the evaluated commit with the exact
`<!-- pr-verdict:<pr>:<head-sha-12> -->` marker on its first line. An older
engine commit comment without the PR marker needs human reconciliation because
multiple PRs can share the commit.

A complete lookup with no verdict allows at most one automatic retry. Each
submission, including the first, consumes the persisted budget for that PR and
head. A lower step visit limit still applies. Incomplete lookups defer attempts.
When the budget is exhausted the plan displays `REVIEW_VERDICT_HUMAN`. A verdict
published afterward can still complete the step. The supervisor also reconciles
previously completed direct reviews whose request remains active.

```toml
[profiles.reviewer]
harness = "codex"
provider_pool = "codex"

[workflows.pull-request-review.steps.review]
on = ["review_requested"]
priority = 100
action = "agent"
profile = "reviewer"
prompt = "prompts/review.md"
variables = ["repo", "pr.head", "pr.description"]
required_variables = ["pr.head"]

[contexts.work.repositories."example-org/service"]
forge = "github"
user = "automation-agent"
checkout = "/opt/checkouts/service"
policy = "assigned"
workflows = ["pull-request-review", "ticket"]
exclude_destination_branches = ["staging", "main"]
ci_fix_only_own_pull_requests = true
exclude_ci_check_keys = ["external-advisory"]
```

Include the existing `ticket` workflow if the repository also handles tickets
or CI fixes. A review step at priority 100 is planned ahead of a ticket step at
60, within the shared `active_agents` limit. A still-current webhook review
parked without an agent question can resume through Herdr. The supervisor uses
the PR and head commit to recognize completed reviews.

- `exclude_destination_branches` applies to review and CI-fix dispatch. Branch
  names are matched exactly. An unavailable destination defers dispatch when
  the list is nonempty.
- `ci_fix_only_own_pull_requests` requires the PR author to match the effective
  forge account (`bot` on the repository or context, then repository `user`).
  Use a login on GitHub and an account UUID on Bitbucket Cloud. If this option
  is enabled, missing identity data defers the fix.
- `exclude_ci_check_keys` matches stable values exactly. Use the GitHub check
  name, the Bitbucket commit status key or the Bitbucket pipeline step name.
  The key `pipeline` matches Bitbucket pipeline aggregate results. The list
  does not use run IDs, attempt numbers or timestamps.

All three options are optional and default to empty lists or `false`. Candidates
filtered during planning leave the launch slot available. Direct CI dispatch
rechecks the configured scope against the forge before submitting the prompt.
A refused correction does not count as an attempt. The review engine retains
its existing permission checks, including `prohibited`.
