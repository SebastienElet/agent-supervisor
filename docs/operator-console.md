# Operator console

`agent-supervisor top` refreshes saved local state every second and renders a
split-rail operator console built around work-item-centric correlated timelines.
Herdr stall durations are measured at the last tracking pass. The configured
threshold defaults to three hours of unchanged progress signals.

## Layout

- **Single-line status bar**: Shows mode (`LIVE`, `DRY-RUN`, `PAUSED`),
  `UNINIT` / `DEGRADED` notices when applicable, supervisor `ACTIVE`, separate
  `MANUAL` sessions, `OPEN`, hourly `WAKEUPS`, non-zero alert counts only
  (omitting zero counters), human-readable review wait (e.g. `7m` or `1h01m`),
  actionable self-update skips/failures, and right-aligned last pass clock time
  (`pass HH:MM`) with next-pass countdown (`NEXT MM:SS`).
- **Left work rail (1 line per item)**: Groups active work into `ATTENTION`,
  `AGENTS & QUEUE`, and a strictly bounded `RECENT` section with left status
  glyphs (`▲`, `◆`, `◌`, `!`, `●`, `✓`, `·`), short work identifiers (`#42` or
  `repo#42` in multi-repo workspaces, never truncating issue/PR numbers), and
  compact right-aligned indicators (`3h12m`, `ARBIT`, `DEFER`, `2 f.`). Closed
  decisions (`OBSOLETE`, `HANDLED`) remain available in `All` (`3`).
- **Right contextual inspector**: Displays the selected item's heading, compact
  status/delivery badges, essential fields and links, followed by an
  antechronological (newest-first) **correlated timeline** containing only
  events related to that item (reconciled native session hooks such as
  `tool_failure:timeout` or `permission_wait`, decision transitions, webhook
  HTTP receipts, worktree overlaps, loop warnings, and cleanups) formatted on
  one concise line per event with `HH:MM:SS` clock times.
- **Responsive narrow layout**: Below 100 columns (e.g. 80×24 Herdr/tmux
  splits), the side-by-side split-rail folds cleanly into a stacked layout
  (compact work rail above contextual inspector) with a compact status bar.

## Views, filtering and activity stream

| Key | View / toggle |
| --- | --- |
| `1` | Attention (default): grouped actionable work and managed items; omits excluded candidates |
| `2` | Observations: excluded candidates, tracked working agents, work-source decisions and unlinked events |
| `3` | All: complete grouped pipeline including excluded candidates, pass deferrals and webhooks |
| `4` | Queue: planned work in scheduler order with decision reasons and correlated inspector |
| `5` / `t` | Global Activity / Pass timeline: color-coded stream with collapsed quiet passes and category filters (`c` / `Tab`: `All`, `Urgent`, `Hooks`, `Webhooks`) |
| `6` | Webhooks: grouped sends and delivery/recovery failures |
| `7` / `m` | Metrics: autonomous outcome aggregates (sample size, observation window, pending work, missing coverage, comparable workloads, workflow steps) and incident metrics |
| `/` | Live filter on visible items or global activity (`Enter` applies, `Esc` clears) |

Use `j`/`k` or the arrow keys to select an item and `PgUp`/`PgDn` to scroll the
inspector or global activity feed. Pressing `?` switches the right inspector to
the inline `Rules (?)` sub-tab showing workflow and planning rule provenance
without obscuring the work list; pressing `a` switches the inspector to inline
`Arbitrate (a)`. `Esc` (or `?` again in Rules) returns to `Detail`.

The detail includes source URLs where available. Herdr issue links are
correlated from the workspace's local GitHub issue branch and origin, with the
terminal ID as fallback. Workspace labels and raw Git remote URLs are excluded
from normalized snapshots.

`p` pauses or resumes `run`. On a decision row, `i` requests that its work item
be ignored and `r` requests a new evaluation and wake-up. Requests apply on
the next pass. An existing lease, including an expired lease awaiting trace
checking, blocks relaunch. Ignoring an item cannot recall a wake-up already
sent. Wake-ups group eligible decisions; the queue consumes the same planner as `run`.

`f` starts one immediate `run` using the same state root and mode. Supply `top
--config PATH` or repeatable `--repo OWNER/NAME` when the forced pass should use a
source selection other than the normal default configuration. A forced pass
honours pause, debounce, the hourly cap, routing, leases and budget. Exit with `q`
after the forced pass finishes. There is no background polling process.

Wake-ups can run around the clock unless a [weekday window](run-sources.md#planning-policies)
is configured. The default debounce is 10 minutes for notifications and dispatches
other than queued `issue_start` decisions. The default rolling limit is four wake-ups per hour.
Grok Bot usage does not block delivery unless
`[budget] max_grok_bot_usage_percent` is set in `config.toml`; when
configured, usage at or above that exclusive upper bound or unavailable usage
defers webhook delivery (shown as `budget_deferral` in the pass report and
`DEFERRED` in `top`), while local coding-agent dispatch stays independent. Daily
and weekly wake-up counts, cost estimates and their former caps remain reporting
values; they never block delivery.

## Snapshots and `status` digest

`agent-supervisor top --snapshot [--view VIEW]` renders a selected view once
through Ratatui's test backend and prints the frame, without terminal setup or
control writes.

`agent-supervisor status` prints a concise, copyable human-readable digest
containing:

- a compact KPI header (mode, health alerts, ASCII capacity bars, and recent
  pass/hook/webhook/cleanup counts);
- a 1-line-per-item work table sorted by urgency (`PRIO`, `STATE`, `WORK`,
  `AGENT`, `AGE`, `NEXT / BLOCKER`);
- a condensed event summary grouped by category rather than raw log lines.

`agent-supervisor status --json` preserves the existing structured JSON schema
for scripts. Both `status` and `top --snapshot` support `--state-dir PATH`,
`--dry-run` and `--at TIMESTAMP`, and never acquire the run lock, collect
sources or read configuration/secrets.
The capacity header, review metrics, preview and rule explanations are described
in [Planning and inspection](planning-inspection.md). When optional
[provider pools](workflow-config.md#optional-provider-pool-capacity-and-circuit-breaking)
are configured or tripped, the header shows each pool's shared usage, circuit
state, failure reason and next retry timestamp, and the pipeline detail, queue
and `?` explain sub-tab surface `PROVIDER_CAPACITY`, `PROVIDER_OUTAGE` and
`Next retry`.

`run` writes bounded pass observations and queue priorities to `observations.json`
next to `state.json`. Observation-write failures are reported without changing
pass results or delivery. Health retains the last 20 attempts; earlier failures
are unknown when upgrading an existing installation. Decision summaries and transitions retain their reasons. Each successful grouped
wake-up records its decision IDs, recommended agent and, for the HTTP transport,
the response status, delivery ID and destination name (when routed per context).
HTTP rejections record the status. Generic
delivery or recovery failures retain a diagnostic code, and delivery can remain
uncertain after a timeout or interrupted pass. Dry-run sends are marked simulated.
Raw adapter diagnostics, webhook bodies, headers, URLs and secrets are excluded.
The evaluator records reasons for observations that do not result in a decision,
including non-actionable event types, incomplete data, resolved review threads
and operator ignores. Events without a retained decision have unknown reasons
when an earlier pass did not record one. Older observations may lack agent and
delivery metadata. Existing state files remain readable.

## Personal and work sources

Every open issue in the monitored personal GitHub repositories is eligible,
including issues present on the initial baseline. No label or automatic exclusion
list is used. A linked open pull request or an in-progress supervisor decision or
lease prevents a second issue launch. Live Herdr worktrees on `issue-N-*`,
`issue/N-*` or `issues/N-*` branches are also correlated through their local GitHub
origin. These reads use local Git only, without optional locks, network access or
credential lookup. Detached or differently named sessions need their supervisor
decision/lease to retain issue identity. Only issue keys are normalized; paths and
raw remote URLs are discarded. Handled or obsolete decisions alone do not
exclude an issue that is still open. Explicit operator ignores suppress future
wake-ups for that work item.

The GitHub digest reads one repository at a time. It starts with five open PRs
and, when enabled, twenty open issues. Each list follows its own cursor. The
digest supports up to 25 open PRs and 100 additional pages of 60 issues per
repository. A PR with more than ten review threads gets a separate read for up
to 50 threads. The repository, PR number and head commit must still match.

A failed or unfinished list retains its previous state and defers the affected
work. Other repositories continue while quota permits. The digest checks the
remaining quota before each request and stops below the configured threshold
(20% by default). Dispatch verification can perform a second collection.

Bitbucket and Linear sources remain observable but do not produce wake-ups.
`run --observation-only` also disables personal wake-ups. Use separate mode/state
roots for personal and work installations; control files are local to that root.

## Interactive queue actions

Select work in the queue (`4`) or pipeline using `j`/`k`. Selection applies to
that item; the priority picker consumes its next key without switching views.

| Key | Action |
| --- | --- |
| `p` | Pause/resume the mode-scoped runner |
| `P` | Choose `0`–`3` to write P0–P3 to the forge; another key cancels |
| `n` | Start only the selected work item in one guarded pass |
| `Enter` | Focus the item's known Herdr agent session |
| `?` | Show the decision and winning configuration rules |
| `a` | Open arbitration for triage or blocked work |
| `i` / `r` / `f` | Keep ignore, relaunch and force-pass controls |

`P` updates an existing GitHub native Priority field (issue field or project
single-select) when present. Multiple native sources or missing/ambiguous options
require arbitration in the forge first. Otherwise it replaces priority labels
with the selected P0–P3 label, preserving other labels read from the forge. Create
these labels in the repository before use. The label replacement is one API
update; avoid concurrent label edits during that update. Linear items use native
priority and require a unique managed target repository. Unsupported identities,
incomplete metadata, API errors and unconfirmed writes show a diagnostic; mutations
are never retried automatically. Priority stays in the forge, with no local
priority override. Press `f` after a successful write to collect the new priority.

`n` invokes `run --only-work WORK_ID` and requires direct workflow dispatch. It
filters candidates before selection while retaining the complete workload. It
never falls back to another item and keeps pause, assignment, dependencies,
readiness, capacity, leases, quota, time window, debounce and hourly guards. This
selection is transient and does not change the saved repository configuration.

Arbitration shows the blocker and available actions. In the panel, `Enter` joins,
`i` ignores and `r` requests a guarded relaunch of a retained decision. Resolve
missing scheduling metadata or dependencies in the forge; resolve an ambiguous
Linear target in `[linear.targets]` in `config.toml`, then
refresh with `f`. Arbitration does not turn incomplete work into launchable work.
Unknown repository identities remain read-only. `Esc` closes the panel;
`PgUp`/`PgDn` scroll decision details and field-by-field workflow provenance.
Saved planning rules and currently loaded workflow rules are labeled separately.

When opt-in [worktree overlap advisories](run-sources.md#worktree-overlap-advisories-opt-in)
are enabled in `config.toml`, `top`'s Attention view shows one read-only
advisory row per affected worktree pair within the same repository (labeling
overlapping hunks, nearby hunks or shared paths, along with rename, binary and
untracked indicators and base-relative line ranges). Missing bases, unreadable
worktrees or truncated summaries add an incomplete-coverage advisory row.
`status --json` exposes the same structured data under `worktree_overlaps`.
Advisories never trigger checkouts, merges, rebases, automatic holds or patch
content sharing.

When opt-in [loop detection warnings](run-sources.md#loop-detection-warnings-opt-in)
are enabled in `config.toml`, `top`'s Attention view shows one `WARNING` row
per active repeated-tool-failure or oscillating-diff episode (with bounded
sanitized evidence: normalized error class and event IDs, or shortened SHA-256
diff fingerprints and cycle counts). If a confirmed incident already exists for
the same task, the warning links that incident ID, fingerprint and any matching
validated fix leads. `status --json` exposes the same data under `loop_warnings`.
Warnings are observation-only and never kill, relaunch, publish an issue or wake
a bot.

When opt-in [autonomous outcome metrics](outcome-metrics.md) are enabled in
`config.toml`, `top` adds a compact header summary line and exposes the
`Metrics` view (`7` / `m`, or `top --snapshot --view metrics`) showing sample
size, observation window, pending work, missing coverage, comparable workloads
and workflow step attempts. `status --json` exposes the full structure under
`metrics.autonomous_outcomes`, keeping unknown token usage explicitly `unknown`
/ `null`. Metrics are observation-only and never alter routing or send external
telemetry.

Observe repositories visibly disable `p`, `P`, `n`, `i`, `r` and `f`. Execution
checks reload source policy before accepting a mutation, including after a
priority picker was opened. Missing or invalid policy also disables controls.
Joining and explanation remain available. On an empty/global view, pause and
force-pass require at least one explicitly managed repository; the runner still
excludes observe repositories. Snapshot rendering remains read-only and uses
saved policy without loading configuration.
