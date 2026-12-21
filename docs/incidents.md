# Blocked incident loop

`run` records an incident when an attached agent reports `blocked`, or dispatch
reports an unverified start or completion without an expected PR. The incident
retains the local task, step, supervisor version, attempts, timestamps and filtered
error facts. Re-observation, changing the observation sequence while still blocked,
and restarting reuse the active incident. Observing progress closes that episode.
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

Publication is opt-in in `sources.json`:

```json
{
  "github_repos": ["acme-corp/service", "acme-corp/harness"],
  "planning": {
    "repositories": {
      "acme-corp/service": { "policy": "trusted", "user": "work-bot" },
      "acme-corp/harness": { "policy": "trusted", "user": "work-bot" }
    }
  },
  "incidents": {
    "target": "acme-corp/harness",
    "allowed_sources": ["acme-corp/service", "acme-corp/harness"]
  }
}
```

`run` publishes eligible incidents with this configuration. Explicit publication
is also available with `agent-supervisor incidents --config PATH publish`.
`--state-dir` selects the same runtime state for every incident command.
`--dry-run`, `tick --dry-run`, `--observation-only`, `observe` repositories,
unresolved sources and sources outside the allowlist cannot publish.

The supervisor builds issue bodies from fixed neutral templates and typed facts.
Task identities, repository names, custom step names, prompts, arbitrary errors,
raw logs and environment values never enter the body. The version must be three
numeric components. Unknown evidence, changed filtered errors or a journal body
that differs from its sanitized template suspend publication. Transport errors are
reported without subprocess output. Raw errors are not collected into incidents.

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
