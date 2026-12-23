# Common workflow queue

`plan(snapshot, policy, state, now)` compares ready workflow steps without I/O or
state mutation. Every candidate remains in the output with its selection or wait
reason. Repository policies default to `observe`; these items cannot launch,
including P0 and one-off human requests.

The queue sorts by these keys, in order:

1. A one-off human request recorded in the forge (`human_request`).
2. Native priority P0.
3. Descending step score.
4. Native priority P1, P2, P3 (P2 when absent).
5. Oldest `queued_at` timestamp.
6. Stable candidate `id`.

`human_request` references a forge and an external request ID. It represents an
observed forge request, never a local priority toggle. A high rank does not bypass
readiness, dependencies, assignment, capacity, quota or time guards. A blocked P0
waits and the next eligible item can run. Snapshot producers must retain the
original enqueue timestamp; pending decisions use their durable creation time.
Legacy serialized candidates using `created_at` remain readable.

## Scores

`PlanPolicy.step_scores` configures the defaults. In `sources.json`:

```json
{
  "planning": {
    "step_scores": {
      "review": 100,
      "ci_fix": 90,
      "resume": 80,
      "linear_ticket": 70,
      "github_ticket": 60
    },
    "linear_targets": {
      "ACME-42": ["acme-corp/service"]
    }
  }
}
```

Omitted scores keep their defaults; unknown score keys are rejected. Scores are
signed integers. A candidate's optional `step_score` takes precedence over its
kind's default and carries the resolved workflow step's `priority` from
`workflows.toml`. Configuration resolution stays in `config`; the planner does
not load files, render prompts or interpret workflow conditions.

## Readiness and repository selection

A review uses `StepTrigger::ReviewRequested` with its own forge request reference.
A completed review, approval or CI event alone is not a request to review.
`Readiness::WaitingForCi` returns `WAITING_FOR_CI` and selects no compute action.
Waiting work remains open with zero active slots. Live working, unknown, blocked
and unverified submitted supervisor-launched sessions retain their slots.
Manual Herdr sessions do not consume capacity or suspend dispatch, though a manual
session already working on a ticket still blocks launching that same ticket.
`Readiness::Blocked` returns `BLOCKED`.

Linear targets are explicit policy input keyed by the ticket identifier. Exactly
one distinct target repository must resolve. Missing, empty or multiple targets
produce `NEEDS_TRIAGE`, requesting human arbitration; no repository is chosen by
availability or list order. The resolved repository still needs an eligible
repository policy. Linear sessions count against that target's
capacity. `run` retains unresolved Linear items in its plan rather than dropping
them.

The default limits remain three active agents, six open tasks, one active agent
per repository and one workflow launch per pass. Capacity limits count only
supervisor-launched sessions (plus open PRs for open tasks); manual Herdr agents
are reported separately and never reduce or suspend supervisor dispatch. Resumes of existing tasks are
allowed at six open tasks. Several events for the same work item may share one
launch; they do not create extra compute slots. Cleanup consumes no compute.
Any configured weekday window, coding-agent 85% quota guard, unknown-quota suspension, ten-minute debounce
and four wake-ups per hour also apply to human and P0 requests. An uncertain start consumes a slot while the observed terminal exists. Planning
uses the live workload and selects within the pass without persisting capacity.

This is the planning boundary for #89. Review-request collection and forge actions
belong to #91; resolved-step dispatch and controlled execution belong to #84.
Existing completed-review events continue to request follow-up work rather than
being reinterpreted as new review requests.
