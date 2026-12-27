# Run sources

`run` reads GitHub repositories (`--repo`, repeatable), a Linear team
(`--linear-team`), and Bitbucket Cloud sources, alone or combined in the same pass:

```sh
agent-supervisor run --bitbucket-repo acme-corp/service \
  --bitbucket-repo acme-corp/web --bitbucket-discover \
  --linear-team ENG --linear-workspace work --linear-assignee-id user-id \
  --dry-run --json
```

`--bitbucket-discover` finds repositories where the authenticated user authored
an open PR. It uses `bkt api` to read the current user, accessible workspaces and
workspace-scoped authored PRs. Each selected repository is then collected through
the existing adapter, including its other open PRs. Explicit, configured and
discovered Bitbucket repositories are combined case-insensitively; each repository
is read once and each normalized event is evaluated once. Complete empty discovery
removes previously discovered repositories unless explicitly selected.

Authentication stays inside the local CLIs. `--bkt-context NAME` selects an existing
`bkt` context for every Bitbucket request, including discovery. The supervisor does
not read or pass Bitbucket tokens.

## Local TOML configuration

The default file is `$HOME/.config/agent-supervisor/config.toml`. Override it with
`--config PATH`. `version = 1` is required; unknown fields and wrong types are errors.
Legacy `sources.toml`, `workflows.toml` and `sources.json` files without `config.toml`
fail with a migration error; see
[Migration to single-file config.toml](#migration-to-single-file-configtoml).
Only neutral examples belong in this repository; keep actual source selections local.

```toml
version = 1

[bitbucket]
discover = true

[linear]
team = "ENG"
workspace = "work"
assignee_id = "user-id"

[contexts.work.repositories."acme-corp/service"]
forge = "bitbucket"

[contexts.work.repositories."acme-corp/web"]
forge = "bitbucket"
```

For GitHub, declare repositories with `forge = "github"` under their context
(`[contexts.<context>.repositories."acme-corp/service"]`). Set `collect = false`
on a repository entry when it is only a catalog or Linear target and should not
be polled by `run`. GitHub, Linear and Bitbucket sources can be used alone or
combined in the same pass. The single-team Linear configuration accepts
`team` in TOML or `--linear-team` on the CLI.

Repository lists from `config.toml` and CLI flags are additive. Discovery is enabled if
either requests it. CLI Linear values override the corresponding configured values.
Existing GitHub and Linear options retain their meanings. Polling, state,
timeout and delivery options remain CLI options.

A missing default `config.toml` is ignored unless legacy configuration files exist in
that directory, in which case commands fail closed with a migration hint. A supplied
`--config` file must exist. Unreadable files, invalid TOML, legacy paths, invalid sources
and an empty effective selection fail before source collection, state writes or webhook
delivery. No config file is created automatically.

## Linear discovery

Use the existing Linear CLI credential and the assignee ID already used by the
repository rules. Discovery selects assigned issues in Backlog, Todo and
In Progress, and keeps In Review out of automatic dispatch.

```toml
[linear]
discover = true
assignee_id = "user-id"
teams = ["ENG", "WEB"]
exclude_tickets = ["ENG-42"]
exclude_labels = ["manual"]

[linear.team_targets]
ENG = "example/service"
WEB = "example/web"

[linear.targets]
"ENG-23" = ["example/web"]
```

Omit `teams` and `team` to collect across all teams. The existing `team` setting
or `--linear-team` selects a single team when present. Declare the target
repositories under their contexts, with a matching `user`, dispatch workflow
and checkout. A ticket entry in `linear.targets` takes precedence over its team
default. Tickets with no unique route stay out of dispatch. Exclusions match
ticket keys and label names case-insensitively.

An existing Herdr session or an open PR blocks a new start. The supervisor
recognizes Linear attachments and open PRs collected from the ticket's
configured repository and forge. In a collected PR, use the whole ticket
identifier in the title or source branch. Matching ignores case. The same
evidence retires a previously queued missing-PR notification. If that forge's
PR collection is deferred or incomplete, the supervisor defers the
missing-PR notification until it can check again.
When a GitHub or Bitbucket Cloud attachment has no recognized PR status,
discovery reads the PR with the existing forge CLI credentials and Bitbucket
context. Open PRs block a new start. Closed or declined PRs do not. If a
status cannot be resolved, the ticket stays visible as `NEEDS_TRIAGE`.
A Linear blocking relation is satisfied when the prerequisite is completed or
its linked PRs show a merge and none is still open or unresolved.

Discovery follows attachment and relation cursors with single-issue queries,
including attachment pages on prerequisites. It reuses PR status reads within
a pass and defers unresolved work after the pass limits of 100 forge reads or
200 continuation requests. Linear rate limits defer the collection pass.

## Webhook configuration

The recommended local setup declares each webhook destination in `config.toml`
with `url` and its own `0600` `secret_file` (`0400` is also accepted), one
secret file per destination. Keep loose `webhook-url` files and webhook
environment wiring out of local service definitions.

For a single default destination, configure `[webhook]` in `config.toml`:

```toml
[webhook]
url = "https://hooks.example.com/work-bot"
timeout_secs = 15
secret_file = "webhook-secret"
```

For multiple destinations bound to separate contexts, declare one
`[webhooks.<name>]` table and one dedicated `0600` `secret_file` per
destination in `config.toml`; see
[Per-context webhook destinations](workflow-config.md#per-context-webhook-destinations).

- Specify exactly one URL source (`url` or `url_env`) and exactly one secret source
  (`secret_file` or `secret_env`). Inline `secret` fields are rejected.
- `timeout_secs` is optional and must be positive (defaults to the CLI timeout / 15s).
- `secret_file` may be relative to the configuration directory or absolute, outside
  Git and analyzed worktrees. It must be a regular file (never a symlink) with
  owner-only permissions (`0600` or `0400`); looser permissions are refused.
  Create each secret file with `0600` permissions (for example
  `install -m 600 /dev/null ~/.config/agent-supervisor/webhook-secret`, then
  populate it from your secret manager without echoing secrets into shell
  history).
- **Environment variable overrides (CI and ad-hoc runs only)**:
  `AGENT_SUPERVISOR_WEBHOOK_URL` and `AGENT_SUPERVISOR_WEBHOOK_SECRET` remain
  supported as explicit overrides for the default `[webhook]` table (or to supply
  a default webhook when `[webhook]` is omitted) during CI or ad-hoc CLI runs.
  Named `[webhooks.<name>]` destinations also accept `url_env` / `secret_env`
  for CI or ad-hoc runs, but local deployments should use `url` and `secret_file`.
- Run `agent-supervisor validate` to validate `config.toml`, `[webhook]` and
  `[webhooks.*]` (including `secret_file` permissions and readability), workflows
  and prompts without printing any secret values.

## Migration to single-file config.toml

### Automatic migration (`sources.toml`, `workflows.toml`, `sources.json`, and loose webhook files)

When `config.toml` does not exist yet, run the built-in migration command to
convert `sources.toml` + `workflows.toml` (and legacy `sources.json` or loose
`webhook-url` / `webhook-secret` files) into a single `config.toml`:

```sh
agent-supervisor migrate --dry-run
agent-supervisor migrate
agent-supervisor validate
```

Pass `--config-dir PATH` when migrating a non-default directory. `migrate` validates
the legacy files, merges repositories, caps, contexts, workflows, profiles, webhooks and
dispatch checkouts into `config.toml` written atomically, tightens loose `webhook-secret`
to `0600` if present, backs up replaced files to `*.bak` (`sources.toml.bak`,
`workflows.toml.bak`, `sources.json.bak`, `webhook-url.bak`), and validates the resulting
`config.toml` without printing secret values. `migrate` refuses to overwrite an existing
`config.toml` or existing `.bak` files.

### Moving off shell wrappers and environment wiring

If your scheduled job still exports `AGENT_SUPERVISOR_WEBHOOK_URL` and
`AGENT_SUPERVISOR_WEBHOOK_SECRET` through a shell wrapper:

1. Run `agent-supervisor migrate` if you have not already moved to `config.toml`.
2. Declare `url` and `secret_file` in `config.toml`:
   - Single destination: add `[webhook]` with `url = "..."` and `secret_file = "webhook-secret"`.
   - Multiple destinations: declare each `[webhooks.<name>]` table with its own
     `url` and its own `secret_file` (one file per destination), and bind each
     context with `webhook = "<name>"`.
3. Enforce owner-only permissions on every secret file:
   `chmod 600 ~/.config/agent-supervisor/<secret-file>`.
4. Replace any launchd or systemd shell wrapper and delete
   `AGENT_SUPERVISOR_WEBHOOK_URL` / `AGENT_SUPERVISOR_WEBHOOK_SECRET` wiring
   from the service unit so it executes `agent-supervisor run` directly, then
   reload the unit (see
   [Scheduled execution (launchd and systemd)](#scheduled-execution-launchd-and-systemd)).
5. Verify `config.toml` and `secret_file` permissions in a clean
   environment, then preview a pass:

```sh
env -u AGENT_SUPERVISOR_WEBHOOK_URL -u AGENT_SUPERVISOR_WEBHOOK_SECRET \
  agent-supervisor validate
env -u AGENT_SUPERVISOR_WEBHOOK_URL -u AGENT_SUPERVISOR_WEBHOOK_SECRET \
  agent-supervisor tick --dry-run
```

## Scheduled execution (launchd and systemd)

Service units should start `agent-supervisor run` directly with no shell
wrapper, no secret-reading shell code, and no webhook environment variables.
Each pass reads `config.toml`, referenced prompt files, and every configured
`secret_file` from `~/.config/agent-supervisor/`.

### macOS (`launchd`)

Copy [docs/examples/com.example.agent-supervisor.plist](examples/com.example.agent-supervisor.plist)
to `~/Library/LaunchAgents/com.example.agent-supervisor.plist`, adjust the
binary path (`/opt/homebrew/bin/agent-supervisor` for Homebrew or
`$HOME/.cargo/bin/agent-supervisor` for `cargo install`) and log paths
(`launchd` does not expand `~`), then load it:

```sh
plutil -lint ~/Library/LaunchAgents/com.example.agent-supervisor.plist
launchctl bootout "gui/$(id -u)" ~/Library/LaunchAgents/com.example.agent-supervisor.plist 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.example.agent-supervisor.plist
```

### Linux (`systemd` user units)

Copy [docs/examples/agent-supervisor.service](examples/agent-supervisor.service)
and [docs/examples/agent-supervisor.timer](examples/agent-supervisor.timer) to
`~/.config/systemd/user/`, adjust `ExecStart` if installed outside
`~/.cargo/bin`, then enable the timer:

```sh
systemctl --user daemon-reload
systemctl --user enable --now agent-supervisor.timer
systemctl --user list-timers agent-supervisor.timer
```

## Bitbucket polling and partial reads

All Bitbucket sources share these limits, including discovery, configurable on the CLI
or under an optional `[bitbucket]` table in `config.toml` (CLI flags override TOML):

| Option | TOML key | Default |
| --- | --- | --- |
| `--bkt-context NAME` | `bitbucket.bkt_context` | *(unset)* |
| `--poll-interval-secs SECONDS` | `bitbucket.poll_interval_secs` | 600 |
| `--max-requests-per-pass REQUESTS` | `bitbucket.max_requests_per_pass` | 166 |
| `--requests-per-hour REQUESTS` | `bitbucket.requests_per_hour` | 1000 |

Limits must be positive; the Cloud hourly limit cannot exceed 1000. The pass budget
must fit the configured interval: `max_requests_per_pass * 3600 <= poll_interval_secs
* requests_per_hour`. Attempted `bkt api` calls count even when they fail. The
600-second/166-call defaults permit at most 996 supervisor calls per hour under an
unchanged configuration and one serialized poller. Remaining server quota, `bkt`
internal retries and calls from other clients are not measured.

The existing mode-scoped state stores the last actual Bitbucket collection time.
Earlier invocations skip all Bitbucket calls, including discovery, without moving
that time forward; Linear keeps its existing polling behavior. Use one serialized
poller per context and retain its state. Source/context changes take effect at the
next eligible poll; use separate state roots for unrelated contexts.

Bitbucket Cloud `/pullrequests` listings request `pagelen=50` and follow validated
same-endpoint `next` links up to 10 pages within the pass request budget; abbreviated
PR head commit hashes are resolved via `/commit/{short_hash}` when not already cached
within the pass or persisted in adapter memory; `/comments` and `/tasks` calls are
skipped when Cloud reports `comment_count == 0` or `task_count == 0` (with no
previously open task on that PR); other lists retain the adapter's 100-entry
single-page bound. Repositories are listed before PR fan-out, and PRs deferred by
budget exhaustion (`bitbucket_budget_exhausted`) are prioritized ahead of newer
candidates on the next pass so no repository or tail of PRs is permanently starved.
Continuation beyond those bounds, malformed data, request failures and budget
exhaustion produce partial errors. Incomplete discovery
preserves all previous Bitbucket facts and emits no Bitbucket events. An incomplete
repository or PR preserves its previous facts and emits no events for that scope;
complete scopes and other adapters can still progress. A new adapter's first read
establishes its baseline without emitting historical events. Wake-ups remain grouped
across sources under the existing lock and delivery policies.

## Webhook decision retries

Configure acknowledgement timing and the delivery limit in `config.toml`:

```toml
[webhook_retry]
ack_timeout_secs = 1800
max_attempts = 3
```

Both values must be positive integers fitting in `u32`. Omitted values use the
shown defaults. `max_attempts` counts accepted deliveries, including the first;
existing `sent` transitions count toward the limit after an upgrade. Failed or
skipped deliveries retain their existing pending behavior. A decision without a
claim or handled record may retry after `ack_timeout_secs`, subject to all normal
planning, budget and wake-up guards. At the limit it becomes `awaiting_human`
and receives no further automatic deliveries. Late claims and handled records
remain valid, including handled records written while a decision is pending.
Handled filenames are `handled/<decision-id>`, without a `.json` extension.

Every pass archives PR-scoped decisions as `obsolete` when a complete source
refresh shows their PR merged, closed or absent from the open snapshot. This
applies to pending, sent, claimed and awaiting-human decisions, independent of
the alert kind. Compute capacity counts observed supervisor-launched Herdr sessions.
Incomplete reads preserve affected decisions until a complete refresh.

`status --json` exposes decision status, `sent_count`, `retry_limit` and
`next_retry_at` (null when no automatic retry is scheduled). `top` shows the retry
count, next deadline and the awaiting-human state. This waiting state remains
active until acknowledged or obsolete; reaching the delivery limit does not
assert that the underlying work is complete.

## Merged GitHub PR cleanup

For GitHub repositories declared in `config.toml`, live passes check previously
tracked PRs that leave the open-PR snapshot and also discover linked Herdr
worktrees whose checked-out branch matches an already-merged PR (including PRs
opened and merged between two passes). A confirmed merge must target `main`, and
its merge commit must be reachable from freshly fetched `origin/main`. Fork PRs
and ambiguous workspace matches are skipped.

The supervisor matches the PR branch and repository to a linked Herdr checkout.
Before closing anything, it checks for tracked or untracked changes, worktree
locks and a `working` agent. It delegates closure and checkout removal to
`herdr worktree remove --workspace ID`, without `--force`. Local branch deletion
requires the branch tip to match the merged PR head commit while the merge commit
is reachable from `origin/main`, including squash merges. Remote deletion follows local deletion and uses the PR head SHA as
a lease, preserving a branch that has since changed.

Progress and distinct skip reasons persist in `state.json`; `status --json`
exposes `cleanup_events`, also shown in `top`. Partial failures are retried and
completed cleanups emit no duplicate events. Existing state files need no migration.
CLI-only repositories, Bitbucket and Linear do not enable worktree/branch removal cleanup. `--dry-run`
and pause prevent cleanup; `--observation-only` disables wake-ups while retaining
live cleanup. Herdr and Git subprocesses use the configured command timeout.

## Closing finished Herdr workspaces

On each live pass, the supervisor closes the Herdr workspace of a session **it
launched itself** (tracked in `planning.executions`, including already-open
sessions persisted before an upgrade) across GitHub, Bitbucket and Linear
sources when all of the following hold:

- the agent status is `done` in both the Herdr snapshot and live workspace list
  (not `working`, `blocked`, `unknown`, `idle`, or in an unresolved workspace),
  the execution is verified, and no other agent shares the same workspace;
- the linked pull request is published (open and not draft) or merged, or the
  linked ticket is completed (`in_review`, `done`, `completed` or `closed`);
- the workspace is a linked Git worktree (never the primary checkout or a
  foreign `.git` directory) matching the expected repository;
- the worktree has no uncommitted changes (staged, unstaged, untracked or
  submodule) and no unpushed commits (`HEAD` is contained in a remote-tracking
  branch or equals the merged PR head);
- the work item belongs to the configured owner/bot (never work assigned to or
  authored by someone else) and is not excluded (`observe` policy, `no-agent`,
  `linear.exclude_tickets`, `linear.exclude_labels`, or operator `ignore`);
- no pending human decision for that work item would lose its question or depend
  on the pane remaining open (`declared_blocked`, `finished_without_pr`,
  `dispatch_start_unverified`, `awaiting_human` on the launch decision,
  unsurfaced questions, or decisions without a persisted `question` in
  `human_context`). Decisions whose full question and `work_id` context are
  already persisted independently of the pane (such as `agent_question`) stay
  active and answerable after closure.

Closure calls `herdr workspace close <workspace_id>` only. Worktree checkouts
and local and remote branches are always preserved; `herdr worktree remove` and
branch deletions are never invoked by finished-tab closure. Manual workspaces
opened outside the supervisor are never touched.

Closed finished sessions are recorded in `state.json` (`tab_closes`) so the
supervisor does not relaunch the same ticket in a loop and active/open capacity
accounting stays accurate. Each close (`workspace_closed:<reason>`) or skip
(`skipped:<reason>`) is recorded once per distinct outcome without duplicate
events and exposed in `status --json` (`tab_close_events`) and `top`.
`--dry-run` and pause prevent closing.

Limits: closure applies only to sessions recorded in `state.json`, skips
workspaces hosting multiple agents, and fails closed whenever Herdr, Git or
forge/tracker verification fails or times out.

## Planning policies

Repositories default to `observe`: events remain visible, without agent dispatch or
forge mutation, including cleanup. An explicit `observe` policy on a repository
also vetoes incident publication writes to that target (see [blocked incident loop](incidents.md)).
Opt GitHub repositories into scheduling explicitly in `config.toml`:

```toml
version = 1

[caps]
active_agents = 3
open_tasks = 6
active_per_repo = 2
new_starts_per_pass = 1

[contexts.work.repositories."acme-corp/service"]
forge = "github"
policy = "assigned"
user = "work-bot"
[contexts.work.repositories."acme-corp/service".caps]
active_per_repo = 1

[contexts.work.repositories."acme-corp/web"]
forge = "github"
policy = "trusted"
user = "work-bot"
```

Caps must be positive. `assigned` requires assignment to the configured user;
`trusted` also accepts that user's unassigned issues. Either excludes issues assigned
to someone else. Unassignment is evaluated every pass and immediately before dispatch.
Bitbucket and Linear remain observation sources.

`no-agent` excludes an issue; `needs-design` requests human arbitration. New issues
must be open without a linked open PR or active session. Issue Markdown structure is unrestricted. Incomplete scheduling metadata yields
`NEEDS_TRIAGE`, visible in the queue and JSON plan.

Priorities come from GitHub's native issue `Priority` or Project v2 field, or Linear's
native priority, falling back to `P0`–`P3` / `urgent` labels and then `P2`. Conflicting
or unreadable native fields require triage. GitHub `blockedBy` dependencies wait until
completed; `not_planned` and uncertain resolutions require human confirmation.
Running dependency conflicts are surfaced without interrupting agents.

The pure `plan(snapshot, policy, state, now)` orders P0 work, relevant CI fixes,
resumes, then new P1/P2/P3 issues, oldest first within each rank. Busy repositories
do not stop the scan. Capacity limits (`active_agents`, `active_per_repo`, and
`open_tasks`) apply only to supervisor-launched sessions; manual Herdr agents,
including agents on other repositories, do not consume capacity or suspend
dispatch, while a manual session already working on a ticket still prevents
launching that same ticket (`ACTIVE_SESSION`). Working, unknown, blocked and
unverified submitted supervisor-launched sessions consume active slots as long as
their terminals exist. Open PRs consume task capacity; cleanup consumes no slots.
Repository identity comes from the live worktree origin or a live workflow
binding, and Linear targets resolve through the configured policy. P0 respects the coding-agent 85% quota
threshold, unknown-quota suspension,
10-minute debounce, four wake-ups per rolling hour and any configured weekday window.

Wake-ups and dispatches can run at any hour on any day by default. To restrict
them to weekdays, set both hours under `[wakeup]` in `config.toml`.
For example, this allows starts from 09:00 inclusive to 17:00 exclusive in Paris.

```toml
[wakeup]
window_start_hour = 9
window_end_hour = 17
timezone = "EuropeParis"
```

Hours must satisfy `0 <= window_start_hour < window_end_hour <= 24`. The time
zone defaults to UTC. Setting a time zone alone leaves the schedule unrestricted.

Each mode holds its existing OS pass lock across collection, verification and
delivery. The atomic `state.json` replacement retains notification event identities,
API polling metadata, decision and delivery history, cooldowns, retry deadlines,
attempt counters and workflow result memory. Workflow bindings are kept only
while their terminals exist. Legacy adapter snapshots migrate into event memory;
legacy reservations are discarded. Schema evolution rules for `state.json` are
documented in [Persisted state schema compatibility](state-schema.md). The inspection file retains timestamped
observations. Forge status and active compute are evaluated from fresh results.

Webhook delivery checkpoints an acknowledgement deadline before submission; a
skipped or explicitly rejected delivery restores the previous guard. Uncertain
transport outcomes may retry after the configured acknowledgement deadline or
through an explicit guarded relaunch. A failed agent start before prompt
submission consumes no slot. Delivery IDs and the existing claim protocol provide
the downstream idempotence boundary. Dry runs use the same planner in their
isolated state directory.
`run --json` and `status --json` expose the plan from the latest pass.

## Optional native session events

Optional Claude Code hook ingestion, redaction, reconciliation with Herdr and
`[session_events]` retention limits in `config.toml` are documented in
[native session events](session-events.md).

## Worktree overlap advisories (opt-in)

Worktree overlap inspection is disabled by default so existing configurations
and observe-only setups incur no extra Git reads. Enable it explicitly in
`config.toml`:

```toml
version = 1

[worktree_overlaps]
enabled = true
base_refs = ["origin/main", "main", "origin/master", "master"]
proximity_lines = 3
max_cached_worktrees = 64
max_paths_per_worktree = 256
max_hunks_per_file = 64
max_pairs = 64

[contexts.work.repositories."acme-corp/service"]
forge = "github"
```

All fields under `worktree_overlaps` are optional when omitted (`enabled`
defaults to `false`). `base_refs` must be non-empty and cannot contain
option-like or whitespace characters; all bounds must be positive. Unknown
fields fail configuration validation.

When enabled, each pass groups active Herdr worktrees (`agent_status != done`)
by their canonical Git common directory so identical relative paths in separate
repositories never collide. For each readable worktree, the supervisor resolves
the first existing commit in `base_refs` and compares committed, staged,
unstaged and untracked changes against `git merge-base <base> HEAD` using
read-only Git commands (`--no-optional-locks`, no checkout, merge, rebase or
remote network access).

Pairwise comparison within a repository distinguishes:

- **Overlapping hunks**: base-relative line ranges or insertion points that
  directly overlap (including edits across renames sharing the same base blob).
- **Nearby hunks**: non-overlapping base-relative hunks separated by at most
  `proximity_lines` untouched base lines.
- **Shared paths**: the same base or current path touched by both worktrees
  with far-apart hunks, pure renames, binaries, untracked files or drifted base
  blobs.

Bounded per-worktree summaries are persisted atomically in
`worktree-overlap-cache.json` inside the mode-scoped state directory (`tick
--dry-run` reads any existing cache without writing). Cache entries key off
hashed checkout identity, base ref, upstream tip, `HEAD`, merge base and
working-tree state, so upstream merges advancing the base ref refresh summaries
automatically. Missing bases, unreadable worktrees and bound truncations record
incomplete coverage rather than failing the pass. Advisories never place an
automatic hold on planning, work equally with `observe` repositories and
`--observation-only`, and omit patch contents and local checkout paths from
cache, `observations.json`, `status --json` and `top`.

## Loop detection warnings (opt-in)

Observation-mode loop detection is disabled by default so existing configurations
and observe-only setups incur no extra Git reads or state writes. Enable it
explicitly in `config.toml`:

```toml
version = 1

[loop_detection]
enabled = true
repeated_failure_threshold = 3
oscillation_cycles = 2
max_history_per_attempt = 32
max_tracked_attempts = 64

[contexts.work.repositories."acme-corp/service"]
forge = "github"
```

All fields under `loop_detection` are optional when omitted (`enabled` defaults
to `false`). `repeated_failure_threshold` must be between `2` and `64`,
`oscillation_cycles` between `2` and `16`, `max_history_per_attempt` between `4`
and `256` (and at least `max(repeated_failure_threshold, 2 * oscillation_cycles)`),
and `max_tracked_attempts` between `1` and `512`. Unknown fields fail
configuration validation.

When enabled, each pass tracks bounded per-attempt history in `state.json` under
`planning.loop_detection` (omitted when empty; `tick --dry-run` evaluates in
memory without modifying `state.json` or spool files):

- **Repeated normalized tool failures**: counts reconciled `tool_failure`
  [native session events](session-events.md) per safe `error_class` without
  intervening progress. Once an error class reaches `repeated_failure_threshold`,
  one warning episode is emitted; subsequent occurrences update the existing
  episode count without duplicating warnings.
- **Oscillating diffs**: hashes each active worktree's `HEAD`, Git status,
  staged diff summary and bounded working-tree contents into a redacted SHA-256
  fingerprint using read-only Git commands (`--no-optional-locks`). Consecutive
  identical snapshots collapse; alternating `A/B/A/B` fingerprints reaching
  `oscillation_cycles` emit one warning episode for that pair.
- **Resets and quiet paths**: forward progress (a new unseen `HEAD` commit, a
  new unseen diff fingerprint, advancing Herdr `completion_seq`, `AgentStatus::Done`,
  a new PR head SHA or a newly passing CI run) or a new attempt resets the window
  and clears active warnings. Passing test loops, `permission_wait`, CI/quota/review
  waits, `api_error` events, and `provider_outage` / `rate_limit` errors stay quiet.
- **Observation only & incident correlation**: a warning never kills, relaunches,
  publishes an issue, or wakes a bot. When a true blockage is confirmed by the
  [blocked incident loop](incidents.md), the warning attaches the existing
  incident ID, fingerprint, publication state and any matching validated fix leads
  without creating duplicate incidents. Checkout paths, file names, patch text,
  prompts, raw arguments and command output are never persisted or displayed.

## Autonomous outcome metrics (opt-in)

Local autonomous outcome aggregates by profile, version, workflow step and task
class are disabled by default. Enable `[outcome_metrics]` in `config.toml` as
documented in [autonomous outcome metrics](outcome-metrics.md). Existing
configurations and `observe` policies remain unchanged, unknown token usage
stays unknown, and metrics never alter routing or send external telemetry.
