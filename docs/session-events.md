# Native session events

Native session event ingestion is optional and starts with Claude Code hooks.
Signals are recorded as bounded local observations and reconciled during the
existing periodic `run` and `tick --dry-run` passes. Herdr and forge state remain
authoritative for session lifecycle, PR outcomes, step completion and permissions.

## Opt-in Claude Code hooks

Install hook commands in `~/.claude/settings.json` (or an operator-managed Claude
settings file referenced by a profile) to forward lifecycle events to
`agent-supervisor events ingest`:

```json
{
  "hooks": {
    "SessionStart": [
      {
        "matcher": "",
        "hooks": [{ "type": "command", "command": "agent-supervisor events ingest --source claude-hook" }]
      }
    ],
    "PermissionRequest": [
      {
        "matcher": "",
        "hooks": [{ "type": "command", "command": "agent-supervisor events ingest --source claude-hook" }]
      }
    ],
    "PostToolUseFailure": [
      {
        "matcher": "",
        "hooks": [{ "type": "command", "command": "agent-supervisor events ingest --source claude-hook" }]
      }
    ],
    "StopFailure": [
      {
        "matcher": "",
        "hooks": [{ "type": "command", "command": "agent-supervisor events ingest --source claude-hook" }]
      }
    ],
    "Stop": [
      {
        "matcher": "",
        "hooks": [{ "type": "command", "command": "agent-supervisor events ingest --source claude-hook" }]
      }
    ]
  }
}
```

Supported Claude Code hook events map strictly to five normalized kinds:

| Claude Code hook | Normalized kind | Safe error class |
| --- | --- | --- |
| `SessionStart` | `start` | `none` |
| `PermissionRequest` / `Notification` (`permission_prompt`) | `permission_wait` | `none` |
| `PostToolUseFailure` | `tool_failure` | Classified enum (`tool_execution_failed`, `permission_denied`, `timeout`, `network_error`, `rate_limit`, `provider_outage`, `unknown`) |
| `StopFailure` | `api_error` | Classified enum (`rate_limit`, `authentication_failed`, `billing_error`, `provider_outage`, `invalid_request`, `model_not_found`, `context_limit`, `timeout`, `network_error`, `unknown`) |
| `Stop` | `stop` | `none` |

Non-permission `Notification` events are ignored without writing; unknown hook
events fail closed. `events ingest` never prints Claude Code permission approval
decisions and never exits with code `2`.

When hooks are not installed (the `session-events/` spool directory is absent or
empty), periodic passes preserve existing snapshot-only behavior without writing
empty session-event structures into `state.json`.

## Bounded records and redaction before persistence

`agent-supervisor events ingest` reads at most 64 KiB from stdin (or `--input
PATH`), discards prompts, raw arguments, `tool_input`, `tool_response`, command
output, file paths, transcript paths and free-form error text before writing, and
atomically publishes a bounded local JSON record (at most 2048 bytes) under
`<state-dir>/session-events/<event-id>.json`:

```json
{
  "schema_version": 1,
  "event_id": "claude-0123456789abcdef0123456789abcdef",
  "source": "claude_code",
  "session": "sess-01",
  "terminal_id": "term-1",
  "attempt": 1,
  "timestamp": "2026-12-23T10:00:00Z",
  "kind": "tool_failure",
  "error_class": "timeout"
}
```

Use `--source record` to ingest a pre-normalized local record directly; unknown
fields (such as `prompt`, `arguments`, or `command_output`) are strictly rejected.
Optional `token_usage` (`input_tokens`, `output_tokens`, optional
`cache_read_tokens`, `cache_write_tokens`, `total_tokens`) is accepted on local
records and extracted from Claude Code hook `usage` / `token_usage` objects when
valid; absent or partial usage remains unknown (`None`).
Optional `terminal_id` defaults to `HERDR_TERMINAL_ID` when set; `attempt`
defaults to `AGENT_SUPERVISOR_ATTEMPT` or `1`.

## Atomic writes, periodic pass replay and authority

Each record is staged into a synced temporary file, linked into place without
overwriting existing files, and parent-directory synced. Identical replays of the
same `event_id` are idempotent duplicates; conflicting content for an existing
`event_id` fails closed. Symlinks in the spool directory are never followed.

During each periodic `run` pass:

1. Spool records are read, validated (isolating malformed, oversized and symlinked
   entries without failing the pass) and sorted deterministically by
   `(timestamp, attempt, event_id)`.
2. Duplicate `event_id`s, out-of-order late events, events at or before the
   retention watermark, and stale-attempt events (`attempt` below the session's
   active attempt or workflow execution visit count) cannot mutate session state
   or repeat actions.
3. Accepted events reconcile against live Herdr snapshots, active workflow
   executions and forge state. A `stop` alone never completes a PR step, prunes an
   execution binding, obsoletes a decision or grants permission.
4. `state.json` is atomically committed before consumed spool files and stale
   temporary files are removed. A crash before commit replays all spool files on
   the next pass; a crash after commit deduplicates them safely before cleanup.

## Retention and configuration

Existing `config.toml` files without `[session_events]` work unchanged with
defaults. Optional `[session_events]` settings configure retention bounds or
disable ingestion explicitly:

```toml
version = 1

[session_events]
enabled = true
max_retained_events = 256
max_seen_ids = 1024
max_sessions = 64
max_age_secs = 604800

[contexts.work.repositories."acme-corp/service"]
forge = "github"
```

Setting `enabled = false` skips spool ingestion and preserves snapshot-only
passes even when hooks are installed. When seen event IDs are evicted by count or
age (`max_age_secs`), the store advances `retention_watermark` so replaying an
evicted event is rejected as `late`.

`observe` repository policies and `--observation-only` continue to prevent agent
dispatch, webhooks and forge mutations while still recording observations.

## Read-only dry runs and inspection

- `agent-supervisor events ingest --dry-run --json` reads, redacts and validates
  hook input without creating directories or writing files.
- `agent-supervisor tick --dry-run --json` reads and reconciles spooled events in
  memory without modifying `state.json` or removing spool files.
- `agent-supervisor status --json` exposes reconciled sessions, recent bounded
  events and ingestion counters under `session_events`; `agent-supervisor top`
  lists sanitized session events in its activity feed.

## Operator questions

A workflow agent can record a concrete question on the launch decision before
stopping. The generated prompt supplies the decision ID and state root.
`agent-supervisor events question --decision ID --state-dir PATH` takes one
UTF-8 line on standard input, with a 1 KiB limit. It accepts a submitted local
execution and stores the question without reading a transcript. Retry the
local command if the supervisor holds the state lock.

A human notification's webhook carries its decision ID. Look up that ID in
`state.json` under `decisions[]`, or under `history[]` once archived.
`human_context.work_id` identifies the ticket, pull request or unbound session.
`human_context.question` holds the recorded question. In a live pass, when a
relevant operator notification has no explicit question, the supervisor may
read a bounded tail of its linked Herdr pane. It keeps only the last
recognizable Codex or Claude response, removes interface lines, masks URLs
and recognizable credentials, and keeps at most 1,500 characters. This can
fill in pending, sent, or awaiting-human decisions without changing delivery.
A JSON `null` means neither source yielded a question. The webhook carries
the decision ID without the free-form text.

Before each permitted Linear status update, agents use
`agent-supervisor events reserve-linear-update --decision ID --state-dir PATH`
against the same supervisor state root. The command reserves one of five slots
in a rolling five-minute window under the shared state lock. It makes no
Linear request. Treat each reservation as permission for one immediate
attempt, including attempts that fail. Every agent that updates statuses must
use the same guard for the limit to cover all agents.
