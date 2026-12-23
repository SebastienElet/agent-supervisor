# Autonomous outcome metrics

Autonomous outcome metrics extend [incident metrics](incidents.md#incident-metrics)
with local, observation-only aggregates grouped by execution profile, supervisor
version, workflow step, and task class. Metrics stay strictly local in the
mode-scoped `state.json` under `planning.outcome_metrics`: they never alter
routing, dispatch, planning priorities, or send external telemetry.

## Opt-in configuration

Autonomous outcome collection is **disabled by default** so existing
`sources.json` and `state.json` files and `observe` policies behave unchanged
with zero extra state writes. Enable it explicitly in `sources.json`:

```json
{
  "github_repos": ["acme-corp/service"],
  "outcome_metrics": {
    "enabled": true,
    "window_secs": 2592000,
    "abandoned_after_secs": 604800,
    "max_tasks": 512,
    "max_attempts_per_task": 32
  }
}
```

All fields under `outcome_metrics` are optional (`enabled` defaults to `false`).
Bounds:

- `window_secs`: retention window for resolved tasks (`60`–`31536000` seconds;
  default 30 days).
- `abandoned_after_secs`: inactivity timeout on complete reads before an
  unmerged, inactive task is marked `abandoned` (`60`–`31536000` seconds;
  default 7 days). Partial adapter reads never mark tasks abandoned.
- `max_tasks`: maximum retained tasks (`1`–`4096`; default `512`). Resolved
  oldest tasks evict first and increment `missing_coverage.evicted_tasks`.
- `max_attempts_per_task`: maximum retained attempts per task (`1`–`256`;
  default `32`). Exceeding the cap sets `attempts_truncated` and surfaces in
  `missing_coverage`.

Unknown fields fail configuration validation. `observe` repository policies and
`--observation-only` keep blocking dispatch, webhooks, and forge mutations while
still recording local observations when `outcome_metrics.enabled` is `true`.
`tick --dry-run` evaluates outcome metrics in memory without modifying
`state.json`.

## Task outcomes vs. attempts

Task outcomes and attempts are tracked separately so retries or repeated passes
never inflate completed task counts:

- **Task outcomes (`TaskOutcome`)**:
  - `pending`: task is still open or active. Excluded from resolved outcome
    denominators and reported separately under `pending_work`.
  - `merged`: pull request confirmed merged via forge snapshot, automated review
    `merge` completion, or confirmed cleanup merge. `merged` is strictly
    terminal and correlated across issue and PR keys so a merged task counts
    **once**, even across duplicate passes or cleanup confirmations.
  - `abandoned`: pull request closed without merge, tracked ticket closed
    without a merged PR, operator-ignored tracked task, or tracked task
    inactive past `abandoned_after_secs` on a complete read.
- **Attempts (`AttemptRecord`)**: individual execution runs per
  `(workflow, step, visit)` (or session attempt). Each attempt records its own
  profile, version, elapsed seconds, `is_retry`, outcome (`running`,
  `succeeded`, `failed`, `abandoned`), and optional reported token usage.

## Metric definitions

- **Autonomous merge**: a `merged` task with at least one recorded agent
  attempt, zero manual reviews (any submitted review from an actor outside the
  repository's configured bot user marks `manual_review`), zero human
  interventions, and `task_class != incident_fix`.
- **First CI pass**: latched from the first PR head SHA with completed CI
  checks. Passes only if every check on that head completed with `attempt == 1`
  and a passing conclusion (`success`, `neutral`, or `skipped`). Any failure on
  that first head latches `failed` permanently even if a later retry commit
  passes. Tasks without observed completed first CI checks stay `null` and are
  counted in `missing_coverage.tasks_without_ci_observation`.
- **Retries**: attempts marked `is_retry` (step visit `> 1` or CI-fix retry
  steps). Reported both at task level (`tasks_with_retries`, `total_retries`)
  and step/attempt level (`retry_attempts`).
- **Human interventions**: deduplicated by stable identifier per task across six
  kinds: `manual_review`, `permission_wait`, `workflow_human_step` (including
  `ci_intervention`), `awaiting_human_decision`, `incident_arbitration`, and
  `operator_control` (relaunch / ignore). Re-observing the same review, event,
  decision, or incident never inflates intervention counts.
- **Elapsed time**: task elapsed time spans `first_observed_at` to `terminal_at`
  (resolved tasks only) without extrapolating through downtime; attempt elapsed
  time spans `started_at` to `ended_at` (or `last_seen_at`). Reported as
  observed count, total, mean, and exact median seconds.
- **Reported token usage**: optionally extracted from bounded
  [native session events](session-events.md) (`token_usage` / Claude hook
  `usage`) and deduplicated by `event_id`. **Unknown usage stays unknown**:
  attempts and tasks without reported usage remain `null` / `unknown` and are
  never coerced to `0`.

## Mixed-profile attribution and comparable workloads

- **Single-profile tasks (`by_profile`)**: include only tasks where every
  recorded attempt used the same named profile.
- **Mixed-profile tasks (`mixed_profiles`)**: tasks touching more than one
  profile (or combining a named profile with an unattributed attempt) are
  excluded from single-profile buckets and attributed separately under
  `mixed_profiles.overall` and `mixed_profiles.by_combination` (sorted
  `profile_a+profile_b`). At the workflow-step level (`by_workflow_step`), each
  attempt is still attributed to its own profile.
- **Unattributed tasks**: tasks with no profile attribution are excluded from
  `by_profile` and counted in `sample_size.unattributed_tasks` and
  `missing_coverage.tasks_without_profile`.
- **Task class (`TaskClass`)**: deterministically derived from ticket labels
  (`bug`/`fix`/`defect`/`regression`, `feature`/`feat`/`enhancement`,
  `refactor`/`cleanup`/`tech-debt`/`chore`, `docs`/`documentation`, with
  optional `type:`/`task:`/`kind:` prefixes), incident-fix binding
  (`incident_fix`), or standalone `ci_fix`/`review` context. Missing or
  conflicting labels classify as `unknown`.
- **Compare similar workloads only**: `comparable_workloads` groups tasks
  strictly by identical `(task_class, version)` (excluding `unknown` task
  classes and missing/mixed versions). Compare profiles only within the same
  comparable workload bucket and check sample size, pending work, and missing
  coverage before drawing conclusions.

## Denominators

Every rate returns `null` (never `0`) when its denominator is zero:

| Metric | Numerator | Denominator |
| --- | --- | --- |
| `autonomous_merge_rate` | `autonomous_merged_tasks` | `resolved_tasks` (`merged_tasks + abandoned_tasks`; `pending_tasks` excluded) |
| `merge_rate` | `merged_tasks` | `resolved_tasks` (`merged_tasks + abandoned_tasks`; `pending_tasks` excluded) |
| `first_ci_pass_rate` | `first_ci_passed_tasks` | `first_ci_observed_tasks` (tasks with a completed first CI outcome) |
| `retry_task_rate` | `tasks_with_retries` | `sample_size` (all observed tasks in bucket) |
| `human_intervention_rate` | `tasks_with_human_intervention` | `sample_size` (all observed tasks in bucket) |
| `mean_tokens_per_reported_attempt` | `total_tokens` across reported attempts | `reported_attempts` (attempts with unknown usage excluded) |
| `mean_tokens_per_fully_reported_task` | `total_tokens` across fully reported tasks | `reported_tasks` (partial and unknown tasks excluded) |

## Inspection (`status` and `top`)

- `agent-supervisor status --json` exposes the full structure under
  `metrics.autonomous_outcomes` (`enabled`, `observation_window`, `sample_size`,
  `pending_work`, `missing_coverage`, `denominators`, `overall`, `by_profile`,
  `mixed_profiles`, `by_version`, `by_task_class`, `by_workflow_step`,
  `comparable_workloads`, and `comparison_guidance`).
- `agent-supervisor status` appends a concise `Outcomes` summary when
  `outcome_metrics` is enabled or populated.
- `agent-supervisor top` shows a compact outcomes header line when active and
  provides the dedicated `Metrics` view (`7` or `m`, or
  `agent-supervisor top --snapshot --view metrics`) with observation window,
  sample size, pending work, missing coverage, comparable workloads, workflow
  step attempts, and explicit `unknown` token usage.
