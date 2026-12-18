# Operator console

`agent-supervisor top` refreshes local state every second. It shows recent pass and
wake-up events, decision reasons and source URLs, and upcoming work in inspection
priority order. Wake-ups still group eligible decisions; the displayed order is
an explanation for the operator, not a promise of serial execution.

Use `j`/`k` or the arrow keys to select a decision. `p` pauses or resumes `run`;
`i` requests that its work item be ignored; `r` requests a new evaluation and
wake-up for the selected item. Requests apply on the next pass. An existing lease,
including an expired lease awaiting trace checking, blocks relaunch. Ignoring an
item cannot recall a wake-up already sent.

`f` starts one immediate `run` using the same state root and mode. Supply `top
--config PATH` or repeatable `--repo OWNER/NAME` when the forced pass should use a
source selection other than the normal default configuration. A forced pass
honours pause, debounce, the hourly cap, routing, leases and budget. Exit with `q`
after the forced pass finishes. There is no background polling process.

Wake-ups retain the 10-minute debounce, rolling limit of four per hour, configured
time window and Monday-Friday restriction. Grok Bot usage at or above 85%, or
unavailable usage, blocks delivery. Daily and weekly wake-up counts, cost estimates
and their former caps remain reporting values; they never block delivery.

`top --snapshot` renders the same panels once through Ratatui's test backend and
prints the frame, without terminal setup or control writes. `status --json` emits
health and counters for scripts. Both support `--state-dir PATH` and `--dry-run`,
and never acquire the run lock, collect sources or read configuration/secrets.

`run` writes bounded pass observations and queue priorities to `observations.json`
next to `state.json`. Observation-write failures are reported without changing
pass results or delivery. Health retains the last 20 attempts; earlier failures
are unknown when upgrading an existing installation. Decision summaries and
transitions retain their existing reasons. Raw adapter and webhook diagnostics
are not copied into the observation file. Existing state files remain readable.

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
