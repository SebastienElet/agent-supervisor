# Scoped forge actions and review

`agent-supervisor review` polls one pull request and advances the review workflow
configured under `[contexts.<context>.repositories."<owner/repo>".bots."<bot>".review]`.
It starts only when the configured user's stable account ID has a review request
on that PR. Invoke it again to resume waiting work, for example from the same
local scheduler that invokes `run`. It uses the supervisor's existing state root
and exclusive run lock. It does not launch a web UI or require an agent ledger.

Configure the workflow (under any chosen name, such as `review-loop`) and Markdown prompts
in `config.toml` inside the trusted directory outside analyzed worktrees. Only an exact
repository/bot entry can opt in; context- or owner-level settings cannot grant review
execution or sensitive permissions.

```toml
version = 1

[workflows.review-loop.steps.review]
on = ["review_requested"]
priority = 100
action = "agent"
prompt = "prompts/review.md"
variables = ["repo", "pr.head", "pr.description"]
required_variables = ["pr.head"]

[workflows.review-loop.steps.fix]
on = ["changes_requested"]
priority = 90
action = "agent"
prompt = "prompts/fix.md"
variables = ["repo", "pr.head", "steps.review-loop.review.result"]
required_variables = ["pr.head", "steps.review-loop.review.result"]

[contexts.work]
bots = ["1001"]

[contexts.work.repositories."acme-corp/service"]
forge = "github"

[contexts.work.repositories."acme-corp/service".bots."1001"]
workflows = ["review-loop"]
permissions = ["publish", "approve", "merge"]

[contexts.work.repositories."acme-corp/service".bots."1001".review]
workflow = "review-loop"
reviewer = "2001"
checkout = "/opt/work-bot/checkouts/service"
agent_home = "/opt/work-bot/coding-home"
tests = ["cargo", "test", "--locked"]
```

Declare these repositories and bot IDs under the matching context in `config.toml`.
The numbers above are neutral fixture IDs. GitHub uses numeric
account IDs from `/user` and `requestedReviewer.databaseId`; Bitbucket Cloud uses
account UUIDs, including braces. Logins and display names never activate a grant.
For Bitbucket, use `forge = "bitbucket"`, UUIDs for `bot` and `reviewer`, and an
existing `bkt` context matching `context`.

```sh
agent-supervisor validate --config-dir /opt/work-bot/supervisor-config
agent-supervisor review --config-dir /opt/work-bot/supervisor-config \
  --context work --forge github --repo acme-corp/service --bot 1001 --pr 7
```

The dedicated checkout must be clean on the PR source branch, with the exact
repository as `origin`. A stale checkout is fetched and fast-forwarded only to
the observed remote head. Fork checkouts, divergent branches and further head
churn require human preparation. The engine does not reset or discard local
work. Configure Codex authentication and Git commit/push credentials separately
in `agent_home`; it must differ from the engine home and be outside the checkout.
The native runner uses `codex exec --json`, read-only review, and `workspace-write`
fixes with user configuration and execution rules disabled. It parses the final
JSON report (`needs_fix`, `changes`, `caveats`) strictly. An invalid, empty,
incomplete or failed result waits for a human.

Coding, tests and Git commands run with a cleared environment, the coding home,
and the inherited executable search path. They receive no engine forge token or
workflow permission list. The coding home needs its own tools and credentials;
the executable search path must be trusted. This separates action authority and
credentials supplied to subprocesses; it is not filesystem isolation against
an agent able to read other accounts' files. Use OS account isolation when that
threat is in scope. Engine `gh`/`bkt` authentication stays in the supervisor's
environment. `publish`, `approve`, and `merge` are independent engine permissions;
they do not authorize any coding-agent tool.

The review prompt runs first. Only `needs_fix = true` runs the fix prompt, with
the previous review available as data. The configured test command must finish
successfully. Fixes are staged before testing; tests changing the checkout are
refused. Successful fixes are committed and pushed normally using coding
credentials, then reviewed and tested again at the new remote head before a
verdict is published. There are at most three evaluations per invocation;
continued head churn returns `reverify` for a later invocation. Failed tests,
pushes, dirty checkouts and changed local HEAD wait for a human.

GitHub verdicts are PR review comments with explicit `commit_id`, containing
changes, tests and caveats. Approval also names that commit. Before every write,
the engine rereads the authenticated account and PR head. Approval and merge
additionally require the `work` context, green CI for that exact head, a clean
merge state, satisfied branch protections and no additional required approver.
Missing or unknown evidence never authorizes a sensitive action. Merge uses the
REST `sha` precondition, without admin bypass or deferred auto-merge. A head
change discards the old evaluation and triggers a new review and tests.

Bitbucket Cloud verdicts use commit comments on the evaluated hash with a
first-line `<!-- pr-verdict:<pr>:<head-sha-12> -->` marker to bind the comment
to the pull request. Its approval
and merge APIs do not offer the revision precondition required by this workflow,
so these actions always wait for a human. No unsafe emulation of a conditional
write is attempted.

Before a forge mutation, the engine atomically saves its intent in existing
machine state. It records confirmed completion afterward. Repeated invocations
skip confirmed actions. An interrupted, timed-out, rejected or unconfirmed write
retains its intent and returns `human`; it is never blindly retried. Reconcile
the exact repository, PR, action and commit with the forge before clearing an
intent in machine state while the supervisor is stopped. Old machine states
without `reviews` load with an empty map, and legacy `pr_fixes` entries migrate
into `reviews` on load (see [Persisted state schema compatibility](state-schema.md)). Work waiting for CI or a human retains
no coding process or compute reservation.

The JSON result is `disabled`, `waiting_for_request`, `waiting_for_ci`,
`reverify`, `human` with a reason, or `done`. Successful execution of the command
can report a waiting state; malformed configuration or failed state persistence
returns a nonzero exit status. A live `run` pass can advance a configured
review request through the same engine and persisted progress.
