# Planning and inspection

`run`, `tick --dry-run`, `explain`, `status --json` and `top` use the pure
`plan(snapshot, policy, state, now)` engine. Plans retain every candidate, its
machine-readable reason, a readable explanation, capacity counters and the inputs
used for evaluation. No additional scheduling order is introduced by inspection.

## Preview a pass

```sh
agent-supervisor tick --dry-run --config /path/to/sources.json --json
```

This collects sources and Herdr, reconciles observations, decisions, live workflow bindings,
claims and pending operator controls in memory, and computes the queue against the
live state. It creates no state directory or lock, acknowledges no control request,
performs no cleanup, and sends no webhook or agent launch. The report retains the
live state mode and sets `preview: true`; `wakeups` and `sent_decisions` remain
empty. Repeated previews over identical observations and time produce identical
plans. External reads can fail; those errors leave the live files intact.

`run --dry-run` retains its existing, separate behavior: it persists simulated
state under `dry-run/`. `tick` requires `--dry-run` explicitly.

## Inspect the saved queue

```sh
agent-supervisor status --json
agent-supervisor top --snapshot --view queue
agent-supervisor explain
agent-supervisor explain --json --at 2026-12-15T14:00:00Z
```

Inspection recomputes from the last successful pass's saved source snapshot and
policy, live workload as observed at that pass, delivery history, pause and ignore controls, and the
inspection time. It does not collect sources. The last observed forge and Herdr facts are stored
in `observations.json` for display; scheduling verifies fresh source results. `source_observed_at` identifies the
saved snapshot; the plan input's `evaluated_at` identifies this evaluation. A
failed pass or mismatched state revision makes saved candidates degraded. Old
installations without saved planning inputs report `planning_inputs_available:
false`; run a successful pass to populate them. The legacy pipeline remains
available without inventing planning inputs.

`status --json` exposes `planned_queue`, `capacity` (including `active`
supervisor-launched slots, `manual` Herdr sessions separately, and optional
`provider_pools` capacity and circuit status), decision reasons (including
`PROVIDER_CAPACITY`, `PROVIDER_OUTAGE` and `next_retry_at`) and `metrics`.
`explain` prints the same provider pool summary with reason, circuit state
(`closed`, `open`, `probe_ready`, `half_open`) and next retry timestamp, and
recomputes probe eligibility when `--at` advances past cooldown. The queue view
follows the planner's order, including excluded candidates. Its header shows
current supervisor `ACTIVE`, separate `MANUAL` sessions, `OPEN`, hourly
`WAKEUPS`, `NEXT MM:SS` until the nominal two-minute polling interval has
elapsed, and a compact summary line for configured or tripped provider pools. `run` and `tick --dry-run` summaries
likewise report `supervisor_agents` and `manual_agents` separately alongside
`herdr_agents`.
`NEXT 00:00` means due; the console does not start a polling daemon.

Review wait is the elapsed time since each review candidate's durable enqueue
timestamp. The header shows the longest review wait. Reviewed-then-merged counts
only PR identities observed with a submitted review while open and subsequently
observed merged, either in an adapter snapshot or through an existing confirmed
cleanup target. This reuses cleanup discovery without extra forge calls. Repeated
reads and restarts do not increment the same PR twice.
Historical merges, disappearance from an open-only forge query, and merges without
an earlier observed review are not inferred. Metric coverage is included in JSON.

## Explain workflow rule winners

```sh
agent-supervisor explain --config-dir /path/to/trusted-config \
  --context work --forge github --repo acme-corp/api --bot work-bot
```

The selected repository's resolved configuration accompanies the saved plan.
Every provided field reports its final value and winning global, context/forge,
organization or exact-repository rule. Lists replace inherited lists, including
explicit empty lists; transition targets retain their own field origins. Global
prohibitions are reported separately and remain enforced by configuration
validation. Undeclared identities, untrusted paths and invalid configuration fail
without writes. `--json` exposes the same field provenance under `resolution`.

Workflow resolution and saved runtime planning policy are displayed separately:
this command does not execute workflow steps or replace the runtime policy with a
newly edited configuration. Resolved workflow execution belongs to the workflow
executor.
