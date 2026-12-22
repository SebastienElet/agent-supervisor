# Direct workflow dispatch

Add a `dispatch` object to the trusted `sources.json` used by `run`:

```json
{
  "dispatch": {
    "config_dir": "/opt/work-bot/supervisor-config",
    "context": "work",
    "bot": "work-bot",
    "repositories": {
      "acme-corp/service": "/opt/work-bot/checkouts/service"
    }
  }
}
```

The configured directory contains the validated workflow catalog and Markdown
prompts described in [workflow configuration](workflow-config.md). It must be
outside analyzed worktrees. Checkout paths identify existing repositories;
`herdr worktree create` creates the task checkout without changing user focus.
A repository also needs an eligible `planning.repositories` rule. Missing rules
and `observe` policies never authorize an agent launch. Existing GitHub source,
assignment, capacity, weekday, debounce and hourly guards still apply. The selected
provider's usage and guard windows must all remain below 85%; unavailable quota
suspends launches. No new dependency or shell command interpolation is used.

The direct executor consumes managed GitHub ticket and PR decisions. Its triggers
are `ticket_ready`, `ci_failed`, `resume`, `review_requested`, `ci_passed` and
`blocked`. A previous step's `next` transition takes precedence over matching
`on` entries. Otherwise the highest resolved priority wins, with workflow/step
identity breaking ties. A known PR also resolves the intervening `pr_opened`
wait transition before a CI reaction. Resolved priorities feed the common queue and resolved
caps tighten its limits. A missing matching step refuses execution. Conditions currently supported at the
execution boundary are `assigned`, `structured` and `open`; unsupported or unmet
conditions refuse execution. Step visit limits are durable. Repository overrides
are reloaded for every dispatch, and prompt content and skills come from the same
configuration snapshot. Required values that are unavailable refuse execution.
Previous completed steps expose `steps.<workflow>.<step>.result` as `completed`,
scoped to the work item. Prompt data does not grant tool permissions.

Codex, `agy` and `cursor-agent` run through Herdr's native `agent start` command
(`--kind codex`, `agy` and `cursor`, respectively). Before creating or resuming,
the executor searches Herdr workspaces by task branch and verifies the checkout's
GitHub origin. Multiple matching panes require human selection. A busy, blocked
or unknown session is retained without sending another prompt. Blocked input
must be resolved by a human before a controlled resume.

Reservations are saved as `Starting` before external effects. Submission intent,
terminal identity and lifecycle counters are persisted before sending the prompt.
The executor confirms `Dispatched` only after observing new working/blocked
activity or a new completion counter. A disconnected or stalled submission stays
reserved; recovery observes the existing session and never repeats that prompt.
An interruption before submission releases the reservation for a new session
search. Finished work releases compute capacity. A completed ticket step without
its expected PR (declared by a `pr_opened` transition) creates a
`finished_without_pr` decision; incomplete forge data
defers that conclusion.

An unchanged issue retains its completed reservation to prevent automatic restart
loops. An issue update strictly after `reserved_at` releases that reservation once
the work is inactive. Completed PR reservations, including issues with an open
linked PR, are retired. Retirement also removes the old execution record and
archives its decision and obsolete `finished_without_pr` alert.

Inspect saved reservations with `agent-supervisor status --json`. To release a
completed reservation without editing state, run:

```sh
agent-supervisor release-reservation 'owner/repository#135' --state-dir /path/to/state
```

Use the exact work ID from `reservations`; `--dry-run` selects isolated dry-run
state. The command holds the pass lock, refuses active or uncertain submissions
and existing or unreadable leases, and saves the release atomically. Releasing an
absent reservation is a no-op. The next pass evaluates the work with the usual
session, eligibility, capacity and delivery guards.

For red CI, both the check's `head_sha` and the live PR head must match the
normalized PR head. The head is checked again before prompt submission. The
executor classifies check output, and GitHub Actions job logs when available,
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
