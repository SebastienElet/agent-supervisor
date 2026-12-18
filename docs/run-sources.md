# Run sources

`run` reads a single GitHub selection (`--repo`, repeatable) or a Linear team
(`--linear-team`), and can combine either with Bitbucket Cloud sources:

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

## Local JSON configuration

The default file is `$HOME/.config/agent-supervisor/sources.json`. Override it with
`--config PATH`. All fields are optional; unknown fields and wrong types are errors.
Only neutral examples belong in this repository; keep actual source selections local.

```json
{
  "bitbucket_repos": ["acme-corp/service", "acme-corp/web"],
  "bitbucket_discover": true,
  "linear_team": "ENG",
  "linear_workspace": "work",
  "linear_assignee_id": "user-id"
}
```

For GitHub, use `"github_repos": ["acme-corp/service"]`. The existing exclusion
between GitHub repositories and a Linear team remains in force. Bitbucket can be
used alone, with GitHub, or with Linear. Linear workspace and assignee require a
team, supplied either in the file or on the CLI.

Repository lists from the file and CLI are additive. Discovery is enabled if either
requests it. CLI Linear values override the corresponding configured values.
Existing GitHub and Linear options retain their meanings. Polling, context, state,
timeout and delivery options remain CLI options.

A missing default file is ignored. A supplied file must exist. Unreadable files,
invalid JSON, invalid sources and an empty effective selection fail before source
collection, state writes or webhook delivery. No config file is created automatically.

## Bitbucket polling and partial reads

All Bitbucket sources share these limits, including discovery:

| Option | Default |
| --- | --- |
| `--poll-interval-secs SECONDS` | 600 |
| `--max-requests-per-pass REQUESTS` | 100 |
| `--requests-per-hour REQUESTS` | 1000 |

Limits must be positive; the Cloud hourly limit cannot exceed 1000. The pass budget
must fit the configured interval: `max_requests_per_pass * 3600 <= poll_interval_secs
* requests_per_hour`. Attempted `bkt api` calls count even when they fail. The
600-second/100-call defaults permit at most 600 supervisor calls per hour under an
unchanged configuration and one serialized poller. Remaining server quota, `bkt`
internal retries and calls from other clients are not measured.

The existing mode-scoped state stores the last actual Bitbucket collection time.
Earlier invocations skip all Bitbucket calls, including discovery, without moving
that time forward; Linear keeps its existing polling behavior. Use one serialized
poller per context and retain its state. Source/context changes take effect at the
next eligible poll; use separate state roots for unrelated contexts.

Lists retain the adapter's 100-entry bound. Continuation metadata, malformed data,
request failures and budget exhaustion produce partial errors. Incomplete discovery
preserves all previous Bitbucket facts and emits no Bitbucket events. An incomplete
repository or PR preserves its previous facts and emits no events for that scope;
complete scopes and other adapters can still progress. A new adapter's first read
establishes its baseline without emitting historical events. Wake-ups remain grouped
across sources under the existing lock and delivery policies.

## Merged GitHub PR cleanup

For repositories in the file's `github_repos`, live passes check previously tracked
PRs that leave the open-PR snapshot. A confirmed merge must target `main`, and its
merge commit must be reachable from freshly fetched `origin/main`. Fork PRs and
ambiguous workspace matches are skipped.

The supervisor matches the PR branch and repository to a linked Herdr checkout.
Before closing anything, it checks for tracked or untracked changes, worktree
locks and a `working` agent. It delegates closure and checkout removal to
`herdr worktree remove --workspace ID`, without `--force`. Local branch deletion
requires ancestry or identical contents on `main` for every changed path, including
squash merges. Remote deletion follows local deletion and uses the PR head SHA as
a lease, preserving a branch that has since changed.

Progress and distinct skip reasons persist in `state.json`; `status --json`
exposes `cleanup_events`, also shown in `top`. Partial failures are retried and
completed cleanups emit no duplicate events. Existing state files need no migration.
CLI-only repositories, Bitbucket and Linear do not enable cleanup. `--dry-run`
and pause prevent cleanup; `--observation-only` disables wake-ups while retaining
live cleanup. Herdr and Git subprocesses use the configured command timeout.
