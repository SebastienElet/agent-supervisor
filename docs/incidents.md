# Blocked incident loop

`run` records an incident when an attached agent reports `blocked`, or dispatch
reports an unverified start or completion without an expected PR. The incident
retains the local task, step, supervisor version, attempts, timestamps and filtered
error facts. Re-observation, changing the observation sequence while still blocked,
and restarting reuse the active incident. Observing progress or the disappearance of a session closes that episode.
The no-progress fallback also records a still-working agent after its blocked
threshold. CI, quota and review scheduling waits alone do not create incidents.

Incidents and the write-ahead intent journal live in the mode-scoped runtime
`state.json`, under `planning.incidents`. Existing state defaults to an empty
incident collection. The existing run lock and synced atomic state replacement
serialize detection, qualification, publication and recovery. No repository journal
or web interface is used.

## Diagnosis and arbitration

Known dispatch failures classify as `harness`. Infrastructure failures classify as
`environment`; regression failures classify as `project`. An otherwise blocked
agent remains uncertain and requests arbitration in `top`'s Attention view. Press
`a` on its incident row for the observable fact and qualification instructions.

```sh
agent-supervisor incidents list
agent-supervisor incidents qualify INCIDENT_ID start-unverified
agent-supervisor incidents qualify INCIDENT_ID missing-pull-request
agent-supervisor incidents qualify INCIDENT_ID infrastructure-unavailable
agent-supervisor incidents qualify INCIDENT_ID regression-failed
```

Qualification records a human-selected observable fact from a closed vocabulary.
It accepts no free-form logs or work context. Only qualified harness incidents are
published as new issues. Project and environment diagnoses remain local. There is
no automatic LLM invocation; uncertain diagnoses require human arbitration.

## Publication scope

Publication is opt-in in `sources.toml`:

```toml
github_repos = ["acme-corp/service", "acme-corp/harness"]

[planning.repositories."acme-corp/service"]
policy = "trusted"
user = "work-bot"

[planning.repositories."acme-corp/harness"]
policy = "trusted"
user = "work-bot"

[incidents]
target = "acme-corp/harness"
allowed_sources = ["acme-corp/service", "acme-corp/harness"]
```

`run` publishes eligible incidents with this configuration. Explicit publication
is also available with `agent-supervisor incidents --config PATH publish`.
`--state-dir` selects the same runtime state for every incident command.
`--dry-run`, `tick --dry-run`, `--observation-only`, `observe` repositories,
unresolved sources and sources outside the allowlist cannot publish. An explicit
`observe` policy on `incidents.target` takes precedence over `incidents.target`
and vetoes automatic publication, explicit publication and pending intent
recovery with a clear error (without forge reads or writes); omitting
`incidents.target` from `planning.repositories` or configuring `assigned` or
`trusted` allows writes to that target.

The supervisor builds issue bodies from fixed neutral templates and typed facts.
Task identities, repository names, custom step names, prompts, arbitrary errors,
raw logs, local build identifiers, branch names and environment values never enter
the body. The version must be three numeric components. Unknown evidence, changed
filtered errors or a journal body that differs from its sanitized template suspend
publication. Transport errors are reported without subprocess output. Raw errors
are not collected into incidents.

A fingerprint covers the component, normalized step and normalized error; dates,
paths and variable identifiers are replaced before hashing. The supervisor lists
open target issues and appends a separately marked occurrence to a matching issue.
Each occurrence is published once, with locally known frequency and cumulative
blocked time at publication. Continuing observations update local time without
creating repeated comments. Issue bodies include expected and observed behavior,
a neutral minimal repro, hypothesis, proposed fix and regression test.

## Recovery and human review

Before a create or comment, the supervisor durably checkpoints the target, action,
incident ID, marker and sanitized payload. After confirmation it atomically records
the issue number and forge revision with the completed intent. Pending intents are
processed before new publications. Recovery lists target issue bodies, including
closed issues, or the intended issue's comments for the marker before retrying.
It avoids GitHub's search index for recovery. Incomplete, unavailable or ambiguous
discovery refuses publication; a failed write leaves its intent pending.
Reads have a 20-second command timeout and a maximum of 100 pages of 100 entries.
The recovery contract covers one supervisor sharing its locked runtime state;
separate machines with independent state do not share that lock.

Loop issues carry `<!-- supervisor-incident-loop -->`. The PR fix flow refuses
automatic handling when the PR body, a linked closing issue, an `incident/` branch,
or a local fix binding identifies it as an incident fix. A passing regression test
and human review are required; the supervisor never approves or merges these PRs.
Incomplete GitHub closing-issue discovery also refuses automatic handling.

Bind separately created fix work before running it:

```sh
agent-supervisor incidents bind-fix INCIDENT_ID acme-corp/harness#7
```

Work on the published issue itself is bound automatically. If that fix blocks,
the supervisor appends the new blocked fact to the original issue and requests
arbitration in `top`. It never opens a successor issue. The fix's source must still
be explicitly allowed for publication. A publication failure creates no issue about
the failure and never starts another incident loop.

## Validated fix memory

After human review, a passing regression test and merge, record the fix locally:

```sh
agent-supervisor incidents record-fix INCIDENT_ID acme-corp/harness#19 \
  --regression-test unacknowledged_start_survives_restart \
  --scope harness --fixed-version 0.4.0
```

The command reads GitHub to verify the PR number, target repository, merge timestamp
and merge commit. The operator supplies the regression test identifier and first
fixed version; the command does not infer a test result or a release from a merge.
`--scope harness` applies to matching fingerprints across sources;
`--scope repository` applies only to the original source repository. A fix must
reference a published original harness incident in the PR's repository. Identical
recording is idempotent; conflicting metadata is refused without replacing memory.
Unavailable or incomplete merge evidence leaves state unchanged.

Fix memory lives under `planning.incidents.fixes` in runtime `state.json`, with the
same lock and atomic persistence as publication. No dependency on an external
memory service, repository file or LLM is required. Existing runtime state loads
with empty memory and task telemetry; incident and publication identities survive.

Every new blockage consults this history before arbitration. A matching qualified
fingerprint on an older installed version suggests an upgrade; an equal or newer
version records a possible recurrence referencing the previous fix. Comparison uses
numeric `major.minor.patch` versions, without guessing prerelease or unknown
versions. Unknown evidence receives only a similar-step lead: memory does not qualify
it or authorize a write. `incidents list` and `top` incident details show the PR,
regression test, scope, fixed version and assessment for human verification before
any optional LLM escalation. A supervisor upgrade during an active blockage closes
the old version's occurrence and opens one for the new version.

Recurrence publications include only the previous PR number and numeric fixed
version when that PR belongs to the configured target. Test identifiers and other
local memory metadata never enter forge payloads. The write-ahead journal freezes
this reference with the occurrence, so recovery uses the same sanitized body.

## Incident metrics

Incident duration reports **observed blocked time** (`observed_blocked_time`),
keeping missing polling coverage and wall-clock elapsed span distinct across
this guide, `top`, `status` and `status --json`:

- **Observed blocked time (`blocked_seconds`)**: cumulative confirmed blocked
  seconds summed across tasks over consecutive blocked polls separated by at
  most the observation gap threshold (`600` seconds / 10 minutes). Repeated
  observations at the same timestamp add `0`. Observing recovery (unblocked, a
  scheduling wait, or a disappeared session) closes the incident without adding
  the interval since the previous blocked poll to `blocked_seconds`.
- **Unobserved gaps (`unobserved_gap_seconds`, `unobserved_gaps`)**: intervals
  exceeding `600` seconds between consecutive observations of an active
  incident—whether the resumed observation shows continued blockage or
  recovery—are recorded as missing coverage rather than confirmed blockage.
- **Elapsed span (`elapsed_seconds`)**: total wall-clock seconds from
  `first_seen` to `last_seen` across incidents, including any unobserved gaps
  and the final recovery poll interval.

`top` shows distinct fingerprint groups, cumulative observed blocked time and
any unobserved gap in the status bar (`INC ...`) and incident detail pane, and
exposes observed blocked time, unobserved gaps, elapsed span, post-deployment
recurrences and the `observed_blocked_time` rule in the `Metrics` view (`7` /
`m`). `status --json` exposes the same fields (`blocked_seconds`,
`unobserved_gap_seconds`, `unobserved_gaps`, `elapsed_seconds` and
`time_definition`) under `metrics.incidents`, and per-incident
`blocked_seconds`, `unobserved_gap_seconds` and `unobserved_gaps` under
`incidents.incidents`. A recurrence counts once per occurrence, even if several
prior fixes match. Repeated passes do not add occurrences or tasks.

The header also shows up to three identified versions; `status --json` exposes all
versions under `metrics.incidents.by_version`, per-build aggregates under
`metrics.incidents.by_build`, and the running binary identity under `build`.
Each build may carry an optional compile-time local build identifier (from
`AGENT_SUPERVISOR_BUILD_ID` or the Git `HEAD` commit at build time, without
requiring a Git checkout at runtime; absent identifiers are reported explicitly as
`null` / `unknown`). Build identifiers distinguish local builds sharing one Cargo
version in `--version`, `status`, `top` and `incidents list`, while keeping
release-level `by_version` aggregates and numeric fix-memory comparisons separate.
Neither a merge nor a matching build identifier proves deployment, and build
metadata never enters public incident payloads. Each rate is distinct observed
fingerprints per 100 distinct observed task identities for that installed supervisor
version (or local build). Candidates, workload, executions and attached-agent observations feed the
runtime task census, including healthy tasks. Task identities are stored as digests.
A task observed on two supervisor versions belongs to each version's denominator.
Unknown versions are excluded from version rates but retained in overall totals.
Historical incidents remain visible; rates only include incidents whose tasks have
been observed by the census, and a missing denominator is `null`, never zero.
For opt-in task-level and attempt-level autonomous outcome aggregates across
profiles, versions, workflow steps and task classes, see
[autonomous outcome metrics](outcome-metrics.md).
