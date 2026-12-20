# Operator console

`agent-supervisor top` refreshes saved local state every second. The pipeline
shows agent stalls, source events, supervisor decisions, and bot delivery state
with a detail panel for the selected item. Herdr stall durations are measured at
the last tracking pass. The configured threshold defaults to three hours of
unchanged progress signals.

| Key | View |
| --- | --- |
| `1` | Attention: watched agents, decisions, cleanup, pass errors and deferrals |
| `2` | Observations: tracked agents, work-source decisions and events without a retained decision |
| `3` | All: complete pipeline including grouped wake-ups |
| `4` | Queue: planned work in scheduler order with decision reasons |
| `5` | Log: recent pass, wake-up and cleanup events |
| `6` | Webhooks: grouped sends and delivery/recovery failures |

Use `j`/`k` or the arrow keys to select a row and `PgUp`/`PgDn` to scroll the
detail, queue or log. The detail includes source URLs where available. Herdr
issue links are correlated from the workspace's local GitHub issue branch and
origin, with the terminal ID as fallback. Workspace labels and raw Git remote
URLs are excluded from normalized snapshots.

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

Wake-ups retain the 10-minute debounce, rolling limit of four per hour, configured
time window and Monday-Friday restriction. Grok Bot usage at or above 85%, or
unavailable usage, blocks delivery. Daily and weekly wake-up counts, cost estimates
and their former caps remain reporting values; they never block delivery.

`top --snapshot --view observations` renders a selected view once through Ratatui's test backend and
prints the frame, without terminal setup or control writes. `status --json` emits
health and counters for scripts. Both support `--state-dir PATH` and `--dry-run`,
and never acquire the run lock, collect sources or read configuration/secrets.
The capacity header, review metrics, preview and rule explanations are described
in [Planning and inspection](planning-inspection.md).

`run` writes bounded pass observations and queue priorities to `observations.json`
next to `state.json`. Observation-write failures are reported without changing
pass results or delivery. Health retains the last 20 attempts; earlier failures
are unknown when upgrading an existing installation. Decision summaries and transitions retain their reasons. Each successful grouped
wake-up records its decision IDs, recommended agent and, for the HTTP transport,
the response status and delivery ID. HTTP rejections record the status. Generic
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

GitHub issue pagination follows cursors, up to 100 additional pages per pass,
while preserving the rate-limit guard. Incomplete pages, link data or adapters
remain deferred through the existing degraded-scope handling.

Bitbucket and Linear sources remain observable but do not produce wake-ups.
`run --observation-only` also disables personal wake-ups. Use separate mode/state
roots for personal and work installations; control files are local to that root.
