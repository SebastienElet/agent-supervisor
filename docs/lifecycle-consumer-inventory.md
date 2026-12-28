# Lifecycle consumer inventory

Inventory of callers, couplings, and live production usage for legacy and
peripheral subsystems before cleanup (#302, #304, #305). No code is removed in
this change.

- **Audited baseline:** `main` at `9188fd4`
- **Codebase evidence:** static caller graph across `src/` and `crates/*/src/`
- **Production evidence:** read-only structural inspection of the active local
  supervisor installation (`~/.config/agent-supervisor/`,
  `~/.local/state/agent-supervisor/`, `~/.claude/settings.json`, and the active
  `launchd` agent) on `2026-12-28`, recording only section presence, file
  counts, and enum/status aggregates

## Summary

| Subsystem / component | Production use | Disposition | Follow-up / prerequisite |
| --- | --- | --- | --- |
| 1a. Claim leases, action markers, and `handled/` records | No active writer (`claims/` empty; 25 historical `handled/` files from `2026-12-25`) | **candidate for removal** | Relocate `claims::clock` helpers (`elapsed_seconds`, `add_duration`); keep `state.json` history compatibility |
| 1b. Legacy `PlanState.reservations` | No (`#[serde(skip_serializing)]`, absent from live `state.json`) | **candidate for removal** | Keep discard-on-load or verify frozen fixtures per [state-schema.md](state-schema.md) |
| 1c. Legacy webhook planned-dispatch, retry-requeue, and Grok Bot budget gate | No planned webhook dispatch; operator notification webhooks (`[webhook]`, `[webhooks.*]`) are active | **defer** (keep operator notifications) | Split operator notifications from planned webhook dispatch under #304 before deleting legacy wake-up/budget paths |
| 2. Incidents, fix memory, and incident publication | Collection runs unconditionally (47 resolved historical incidents, `active = 0`); fix memory (`0`) and publication (unconfigured) unused | **candidate for removal** | Fix status noise in #302; retain `planning.incidents` discard-on-load when deleting in #305 |
| 3. Outcome metrics | No (`[outcome_metrics]` unset; absent from `state.json`; `0/20` passes) | **candidate for removal** | Safe isolated deletion in #305; retain `planning.outcome_metrics` discard-on-load |
| 4. Loop detection | No (`[loop_detection]` unset; absent from `state.json`; `0/20` passes) | **candidate for removal** | Safe isolated deletion in #305; retain `planning.loop_detection` discard-on-load |
| 5. Worktree overlaps | No (`[worktree_overlaps]` unset; cache absent; `0/20` passes) | **candidate for removal** | Safe isolated deletion in #305 |
| 6a. Session events spool ingestion (`events ingest`) | No (`[session_events]` unset; `session-events/` absent; no Claude hooks; `0/20` passes) | **candidate for removal** | Decouple `run/provider_circuits.rs` and `run/reconcile.rs` before removal in #305 |
| 6b. Agent decision events (`events question`, `events reserve-linear-update`) | Yes (live agent prompts invoke `events question`; live `state.json` holds active `linear_status_reservations`) | **keep** | Preserve CLI entrypoints and state handlers when removing `events ingest` |
| 7. Legacy config migration (`migrate`) | No (`config.toml` active; legacy files migrated on `2026-12-24`/`2026-12-25`) | **candidate for removal** | Keep `config.toml` `url_env` / `secret_env` support used by the current `launchd` wrapper |
| 8. Status rows showing historical builds and stale decisions | Active defect visible in live state (47 historical builds, 12 pending `pr_comment`, 1 sent `ticket_update`) | **defer** | Targeted directly by #302 |
| 9. `self_update` | Yes (`[self_update] enabled = true`; ran in `14/20` recent passes) | **keep** | Explicitly excluded from deletion by #298 |

## 1. Legacy decision and claim flow

The earlier notification architecture routed work items through a webhook bot
("Grok Bot") that acquired filesystem leases under `claims/`, tagged external
actions with `ActionMarker` tokens, and wrote completion markers under
`handled/`. Direct Herdr dispatch (`WorkflowDispatcher`) now handles automated
launches, while webhooks still carry operator notifications (`agent_question`
and `declared_blocked`).

### 1a. Claim leases, action markers, and `handled/` records

- **Disposition:** `candidate for removal`
- **Source locations:**
  - `crates/agent-supervisor-store/src/claims/{mod,clock,error,marker,model,reconcile,store}.rs`
  - `crates/agent-supervisor-store/src/claims/store/{authorization,persistence}.rs`
  - `crates/agent-supervisor-store/src/store/fs/paths.rs` (`claims_dir`, `handled_dir`, `claim_path`, `handled_path`)
  - `crates/agent-supervisor-store/src/store/fs.rs` (`read_handled_record`, `write_handled_record`, `list_handled_decisions`)
  - `crates/agent-supervisor-store/src/store/machine/decisions.rs` (`mark_decision_claimed`, `mark_decision_handled`)
- **Callers:**
  - **Write API (`try_acquire*`, `renew`, `complete`, `ActionMarker`, `MarkedPullRequestMerge`, `claims::reconcile`):** tests only (`crates/agent-supervisor-store/tests/*`, `crates/agent-supervisor-runtime/tests/*`). No production binary code acquires a claim lease or emits an `ActionMarker`.
  - **Runtime readers:** `crates/agent-supervisor-runtime/src/webhook/recovery.rs` (`reconcile_decisions`), `run/reconcile.rs` (`detect_marked_workspace_trace`, `classify_pending_decisions`), `run/pass.rs` (`write_handled_record` for workspace-trace recovery), `run/human.rs` (`resume_parked_reviews`), `run/personal.rs` (`has_live_lease`, `read_handled_record`), `run/planning.rs` (`ClaimStore::read_lease`), `crates/agent-supervisor-store/src/control.rs` (`apply` skips ignore/relaunch while a lease exists).
  - **Inspection readers:** `crates/agent-supervisor-runtime/src/projection.rs` (`decision_rows`, `history_rows`), `src/inspect/pipeline.rs` (`claimed`/`handled`/`expired` status labels).
  - **Shared time utilities (coupling):** `agent_supervisor_store::claims::{elapsed_seconds, add_duration}` are imported by `src/inspect/pipeline.rs`, `src/inspect/pipeline_local.rs`, `crates/agent-supervisor-runtime/src/inspection/mod.rs`, `crates/agent-supervisor-runtime/src/run/delivery/webhooks.rs`, `crates/agent-supervisor-config/src/runtime_settings.rs`, and `crates/agent-supervisor-store/src/incidents/{mod,model}.rs`.
- **Production usage and evidence:** No active consumer. In
  `~/.local/state/agent-supervisor/`, `claims/` has `0` entries (last modified
  `2026-12-25`), `handled/` holds `25` historical files untouched since
  `2026-12-25`, and `0/14` active decisions carry `last_claim_number`. Historical
  `state.json` `history[]` retains `21` entries with `last_claim_number` and `43`
  entries with status `handled`.
- **Notes for #305:** Move `elapsed_seconds` and `add_duration` out of `claims`
  before deleting the module. Keep deserialization compatibility for historical
  `DecisionRecord` entries (`last_claim_number`, `Handled`/`Claimed` transitions)
  per [state-schema.md](state-schema.md).

### 1b. Legacy `PlanState.reservations`

- **Disposition:** `candidate for removal`
- **Source locations:**
  - `crates/agent-supervisor-store/src/planning.rs` (`Reservation`, `ReservationDelivery`, `PlanState.reservations` marked `#[serde(skip_serializing)]`)
  - `crates/agent-supervisor-runtime/src/run/dispatch/recovery/submissions.rs` (`reconcile_legacy_reservations`)
- **Callers:**
  - `crates/agent-supervisor-runtime/src/run/dispatch/recovery.rs` (drains and retires any leftover legacy reservations)
  - `crates/agent-supervisor-runtime/src/projection.rs` (`pending_blocker` check for `ReservationDelivery::Starting`)
- **Production usage and evidence:** Not used. Absent from live `state.json`
  `planning` keys because it is already `#[serde(skip_serializing)]` and drained
  on live passes.
- **Notes for #305:** Because `PlanState` uses `#[serde(deny_unknown_fields)]`,
  replace with a discard-on-load field (or migrate in `MachineStateInput`) if
  frozen fixtures under `crates/agent-supervisor-store/tests/fixtures/` still
  carry `reservations`.

### 1c. Legacy webhook planned-dispatch, retry-requeue, and Grok Bot budget gate

- **Disposition:** `defer` (keep operator notification webhooks; defer removal of
  legacy planned-dispatch webhook routing and Grok Bot budget gate until #304)
- **Source locations:**
  - `crates/agent-supervisor-webhook/src/{lib,config,error,payload,secret_file,sign,transport}.rs`
  - `crates/agent-supervisor-runtime/src/webhook/{mod,recovery,resolve,retry,routing}.rs` and `webhook/routing/{dispatcher,lookup,worktrees}.rs`
  - `crates/agent-supervisor-runtime/src/run/delivery.rs` (`dispatch_deliveries`, `dispatch_wakeups_if_allowed`), `run/delivery/webhooks.rs`
  - `crates/agent-supervisor-runtime/src/run/dispatch/notifications.rs` (operator notifications)
  - `crates/agent-supervisor-runtime/src/budget.rs`, `crates/agent-supervisor-planning/src/budget.rs`, `crates/agent-supervisor-planning/src/budget/{calendar,error,guard,policy}.rs`, `crates/agent-supervisor-process/src/usage.rs`
  - `src/run/cli.rs` (`--wakeup-cost-percent`, `--morning-reports-cost-percent`, `RoutedWebhookDispatcher` fallback when `sources.dispatch` is absent)
- **Callers:**
  - **Active operator notification path:** `run/delivery.rs` -> `run/dispatch/notifications.rs` -> `RoutedWebhookDispatcher` (`webhook/routing/*` + `agent-supervisor-webhook`) delivers `agent_question` and `declared_blocked` alerts.
  - **Legacy planned-dispatch path:** `run/delivery.rs::dispatch_wakeups_if_allowed` falls through to `dispatch_routed_webhooks` only when `WorkflowDispatcher` is not constructed (`uses_webhook_for_planned_dispatch() == true`). `webhook/recovery.rs` also handles operator-notification transition to `AwaitingHuman` after delivery, alongside legacy ack-timeout requeue (`DecisionRetryPolicy`).
  - **Grok Bot budget gate:** `run/delivery.rs::webhook_budget_deferral` calls `budget.rs` / `agent-supervisor-planning::budget` on every pass with pending decisions; when no Grok Bot limit is configured, it returns `Allow`.
- **Production usage and evidence:** Webhooks **are** used in production for
  operator notifications: `~/.config/agent-supervisor/config.toml` configures
  both `[webhook]` (`url_env`, `secret_env`) and a named `[webhooks.<name>]`
  destination; `observations.json` records a webhook delivery in `1/20` recent
  passes; `state.json` `history[]` holds `22` `webhook` deliveries (`2` with
  `human_context`). Planned automated work uses direct dispatch (`34` `direct`
  deliveries in `history[]`, `2` active `direct` decisions).
- **Notes for #304/#305:** Separating operator notification delivery from legacy
  planned webhook wake-ups belongs in the unified lifecycle (#304).
  `crates/agent-supervisor-webhook/src/sign.rs` (`sign_payload`) has no caller
  in `transport.rs`.

## 2. Incidents, fix memory, and incident publication

- **Disposition:** `candidate for removal`
- **Source locations:**
  - Store: `crates/agent-supervisor-store/src/incidents/{mod,model,memory,metrics}.rs`, `crates/agent-supervisor-store/src/planning.rs` (`PlanState.incidents`)
  - Forge: `crates/agent-supervisor-forge/src/incidents.rs` (`IssueForge`, `GithubIssues`)
  - Runtime: `crates/agent-supervisor-runtime/src/incidents/{mod,collect,publication}.rs`
  - Config: `crates/agent-supervisor-config/src/document.rs` (`incidents: Option<PublicationConfig>`)
  - CLI & UI: `src/incidents/{mod,cli}.rs` (`agent-supervisor incidents`), `src/inspect/incidents.rs`, `src/inspect/metrics.rs` (`render_incidents_summary`), `src/inspect/header.rs`, `src/inspect/status_digest.rs`
  - Docs: `docs/incidents.md`
- **Callers:**
  - **Runtime pass:** `run/pass.rs` calls `inputs.collect_incidents(&mut state, &planned)` **unconditionally** on every baseline and diff pass, recording tasks in `tasks_by_version` and `tasks_by_build` and observing blocked/unverified/missing-PR agents into `planning.incidents`. `publish_incidents` runs only when `[incidents]` is configured in `config.toml` and not `--observation-only`.
  - **CLI:** `src/main.rs` -> `agent-supervisor incidents {list,qualify,bind-fix,record-fix,publish}`.
  - **Inspection:** `inspection/mod.rs` (`incidents` and `metrics.incidents` JSON keys), `inspection/scope.rs` (`filter_incidents_for_inspection`), `src/inspect/status_digest.rs` (`collect_alerts`, `render_status_builds`), `src/inspect/pipeline.rs` (`incidents::rows`), `src/inspect/header.rs`, `src/inspect/metrics.rs`.
  - **Cross-subsystem readers:** `crates/agent-supervisor-runtime/src/loop_detection/mod.rs` (attaches confirmed incident links), `crates/agent-supervisor-runtime/src/outcome_metrics/{mod,helpers}.rs` (reads `incidents.fix_work` and `incidents.incidents`).
- **Production usage and evidence:**
  - `[incidents]` is **not configured** in `~/.config/agent-supervisor/config.toml` (publication disabled).
  - Live `state.json` contains `planning.incidents` populated solely by the
    unconditional pass collector: `incidents = 47` (all `47` have
    `resolved = true`, `publication` is `34` `arbitration` and `13` `local`),
    `active = 0`, `fixes = 0`, `fix_work = 0`, `intents = 0`,
    `tasks_by_build = 47` (across `17` distinct `harness_build_id` values),
    `tasks_by_version = 2`.
  - No production consumer uses `incidents qualify`, fix memory (`fixes` /
    `fix_work`), or GitHub incident publication (`intents`). Unconditional
    collection populates the historical-build status line tracked in #302.
- **Notes for #302/#305:** Fix the status display regression in #302 first.
  When deleting in #305, both cross-subsystem readers (`loop_detection`,
  `outcome_metrics`) are also removal candidates, and `PlanState.incidents` must
  keep discard-on-load compatibility for existing `state.json` files containing
  `planning.incidents`.

## 3. Outcome metrics

- **Disposition:** `candidate for removal`
- **Source locations:**
  - Store: `crates/agent-supervisor-store/src/outcome_metrics/{mod,model,observe,aggregate,report,summary}.rs`, `crates/agent-supervisor-store/src/planning.rs` (`PlanState.outcome_metrics`), `store/machine.rs` (validation)
  - Runtime: `crates/agent-supervisor-runtime/src/outcome_metrics/{mod,helpers}.rs`, `run/advisories.rs`, `run/preview.rs`, `run/api.rs`, `run/model.rs`, `run/sources.rs`
  - Config: `crates/agent-supervisor-config/src/{document,validation}.rs`, `config_tools/migrate_legacy.rs`
  - CLI & UI: `src/run/cli.rs`, `crates/agent-supervisor-runtime/src/inspection/mod.rs` (`metrics.autonomous_outcomes`), `src/inspect/metrics.rs`, `src/inspect/status_digest.rs`, `src/inspect/tui.rs` (view `7:metrics`)
  - Docs: `docs/outcome-metrics.md`
- **Callers:**
  - `run/pass.rs` -> `run/advisories.rs::evaluate_advisories` -> `outcome_metrics::evaluate_pass` (early-returns `None` unless `config.enabled == true`).
  - `run/preview.rs::preview_outcome_metrics` (same opt-in gate).
  - Read-only projections in `inspection/mod.rs`, `src/inspect/status_digest.rs`, and `src/inspect/tui.rs`.
  - Strictly observational: no planner, dispatcher, cleanup, or webhook caller reads `outcome_metrics`.
- **Production usage and evidence:** Not used. `[outcome_metrics]` is absent from
  `config.toml` (defaults to disabled), `planning.outcome_metrics` is absent from
  live `state.json`, and `0/20` passes in `observations.json` contain
  `outcome_metrics`.
- **Notes for #305:** Retain discard-on-load handling for `planning.outcome_metrics`
  only if any persisted fixture includes it; otherwise safe to remove as one
  self-contained PR.

## 4. Loop detection

- **Disposition:** `candidate for removal`
- **Source locations:**
  - Store: `crates/agent-supervisor-store/src/loop_detection/mod.rs`, `crates/agent-supervisor-store/src/planning.rs` (`PlanState.loop_detection`)
  - Runtime: `crates/agent-supervisor-runtime/src/loop_detection/{mod,evaluate,failures,git,oscillation}.rs`, `run/advisories.rs`, `run/preview.rs`, `run/api.rs`, `run/model.rs`, `run/sources.rs`, `observations.rs` (`Observations.loop_warnings`)
  - Config: `crates/agent-supervisor-config/src/{document,validation}.rs`, `config_tools/migrate_legacy.rs`
  - CLI & UI: `src/run/cli.rs`, `src/run/cli/summary.rs`, `crates/agent-supervisor-runtime/src/inspection/{mod,events}.rs`, `src/inspect/loops.rs`, `src/inspect/pipeline.rs`, `src/inspect/status_digest.rs`, `src/inspect/timeline_advisories.rs`, `src/inspect/timeline_collect.rs`
  - Docs: `docs/run-sources.md` (`[loop_detection]`)
- **Callers:**
  - `run/pass.rs` -> `run/advisories.rs::evaluate_loop_detection` -> `loop_detection::evaluate_pass` (early-returns `Ok(None)` unless `config.enabled == true`).
  - `run/preview.rs` (same opt-in gate).
  - Read-only projections in `observations.rs`, `inspection/{mod,events}.rs`, `src/run/cli/summary.rs`, `src/inspect/{loops,pipeline,status_digest,timeline_advisories,timeline_collect}.rs`.
  - Strictly observational: no planner, dispatcher, cleanup, or webhook caller reads `loop_detection`.
- **Production usage and evidence:** Not used. `[loop_detection]` is absent from
  `config.toml` (defaults to disabled), `planning.loop_detection` is absent from
  live `state.json`, and `observations.json` has `loop_warnings = None` across
  `0/20` passes.
- **Notes for #305:** Self-contained removal candidate. Check `state.json` /
  `observations.json` serde compatibility if any frozen fixture includes
  `loop_detection` or `loop_warnings`.

## 5. Worktree overlaps

- **Disposition:** `candidate for removal`
- **Source locations:**
  - Config: `crates/agent-supervisor-config/src/runtime_settings.rs` (`WorktreeOverlapConfig`), `document.rs`, `validation.rs`
  - Store paths: `crates/agent-supervisor-store/src/store/fs/paths.rs` (`worktree_overlap_cache_file`), `crates/agent-supervisor-store/src/store/fs.rs` (`save_worktree_overlap_cache`)
  - Runtime: `crates/agent-supervisor-runtime/src/worktree_overlaps/{mod,cache,compare,diff,git,parse}.rs`, `run/advisories.rs`, `run/pass.rs`, `run/preview.rs`, `run/api.rs`, `run/model.rs`, `run/sources.rs`, `observations.rs` (`Observations.worktree_overlaps`), `config_tools/migrate_legacy.rs`
  - CLI & UI: `src/run/cli.rs`, `src/run/cli/summary.rs`, `crates/agent-supervisor-runtime/src/inspection/mod.rs`, `src/inspect/overlaps.rs`, `src/inspect/pipeline.rs`, `src/inspect/status_digest.rs`, `src/inspect/timeline_advisories.rs`, `src/inspect/timeline_collect.rs`, `src/inspect/timeline.rs` (`EntryCategory::Overlap`)
  - Docs: `docs/run-sources.md` (`[worktree_overlaps]`), `docs/operator-console.md`
- **Callers:**
  - `run/pass.rs` -> `run/advisories.rs::evaluate_worktree_overlaps` -> `worktree_overlaps::inspect_worktrees` (early-returns `None` unless `config.enabled == true`).
  - `run/preview.rs` (same opt-in gate).
  - Read-only projections in `observations.rs`, `inspection/mod.rs`, `src/run/cli/summary.rs`, and `src/inspect/*`.
  - Strictly observational: no planner, dispatcher, cleanup, or webhook caller reads `worktree_overlaps`.
- **Production usage and evidence:** Not used. `[worktree_overlaps]` is absent
  from `config.toml` (defaults to disabled), `worktree-overlap-cache.json` does
  not exist in `~/.local/state/agent-supervisor/`, and `observations.json` has
  `worktree_overlaps = None` across `0/20` passes.
- **Notes for #305:** No persisted `state.json` field (`PlanState` does not store
  overlaps); cache lives in its own optional file and `Observations` omits
  `worktree_overlaps` when `None`.

## 6. Session events

The `agent-supervisor events` CLI namespace groups two distinct capabilities with
opposite production status. They must be treated separately during removal.

### 6a. Native session-event spool ingestion and reconciliation (`events ingest`)

- **Disposition:** `candidate for removal`
- **Source locations:**
  - Domain: `crates/agent-supervisor-domain/src/session_event.rs`
  - Store: `crates/agent-supervisor-store/src/session_events/{mod,claude_hook,spool}.rs`, `crates/agent-supervisor-store/src/planning.rs` (`PlanState.session_events`), `store/fs/paths.rs` (`session_events_dir`)
  - Runtime: `crates/agent-supervisor-runtime/src/run/session_events.rs`, `run/session_events/{classify,reconcile}.rs`, `run/pass.rs`, `run/reconcile.rs`, `run/preview.rs`, `run/api.rs`, `run/model.rs`, `run/sources.rs`
  - Config: `crates/agent-supervisor-config/src/{document,validation}.rs`, `config_tools/migrate_legacy.rs`
  - CLI & UI: `src/events/mod.rs` (`EventsCommand::Ingest`), `src/run/cli.rs`, `src/run/cli/summary.rs`, `crates/agent-supervisor-runtime/src/inspection/{mod,events}.rs`, `src/inspect/status_digest.rs`, `src/inspect/timeline_collect.rs`
  - Docs: `docs/session-events.md` (hook ingestion sections)
- **Callers and couplings:**
  - **Runtime pass:** `run/reconcile.rs::prepare_pass` and `run/pass.rs::initialize_baseline_pass` scan `<state-dir>/session-events/` on every pass (`SessionEventConfig::default().enabled == true`, no-op when directory is absent/empty).
  - **Coupling 1 — Provider circuit breakers (`crates/agent-supervisor-runtime/src/run/provider_circuits.rs`):** `session_events/reconcile.rs` calls `provider_circuits::record_accepted_session_event`, and `provider_circuits.rs` reads `planning.session_events.sessions` and `recent_events` to detect provider infrastructure failures and corroborate half-open probes.
  - **Coupling 2 — Unmarked trace escalation (`crates/agent-supervisor-runtime/src/run/reconcile.rs::has_session_event_trace`):** checks `planning.session_events.sessions` after webhook delivery timeout.
  - **Coupling 3 — Advisory readers (both removal candidates):** `loop_detection/{mod,evaluate,failures}.rs` and `outcome_metrics/mod.rs`.
- **Production usage and evidence:** Not used. `[session_events]` is absent from
  `config.toml`, `~/.local/state/agent-supervisor/session-events/` does not
  exist, `~/.claude/settings.json` contains no `agent-supervisor` or `events
  ingest` hooks, `planning.session_events` is absent from live `state.json`, and
  `0/20` passes in `observations.json` report `session_events`.
- **Notes for #305:** Before deleting `session_events`, explicitly decouple
  `run/provider_circuits.rs` (preserve Herdr/history-based probe signals if
  provider circuits stay) and `run/reconcile.rs::has_session_event_trace`. Retain
  discard-on-load compatibility for `planning.session_events` if fixtures include
  it.

### 6b. Decision event commands (`events question` and `events reserve-linear-update`)

- **Disposition:** `keep`
- **Source locations:**
  - `src/events/mod.rs` (`EventsCommand::Question`, `EventsCommand::ReserveLinearUpdate`, `record_question`, `update_state`)
  - `crates/agent-supervisor-store/src/store/machine/decisions.rs` (`record_agent_question`, `reserve_linear_status_update`)
  - `crates/agent-supervisor-store/src/planning.rs` (`PlanState.linear_status_reservations`)
  - `crates/agent-supervisor-runtime/src/run/dispatch/workflow/agent_prompt.rs` (instructs spawned agents to run `agent-supervisor events question --decision ... --state-dir ...`)
- **Production usage and evidence:** Actively used in production. Spawned agent
  prompts emit the exact `agent-supervisor events question` command against
  `~/.local/state/agent-supervisor`, and live `state.json` contains an active
  `planning.linear_status_reservations` entry (`len = 1`).
- **Notes for #305:** Keep both subcommands (either under `events` or under a
  renamed command only if prompts are migrated together). Do not delete
  `src/events/mod.rs` wholesale when removing `events ingest`.

## 7. Legacy config migration

- **Disposition:** `candidate for removal`
- **Source locations:**
  - CLI: `src/main.rs` (`SupervisorCommand::Migrate`), `src/config/cli.rs` (`MigrateArgs`, `run_migrate`)
  - Runtime: `crates/agent-supervisor-runtime/src/config_tools/{migrate,migrate_contexts,migrate_legacy,migrate_rules}.rs`, `config_tools/mod.rs` (`migrate_config_dir`)
  - Config path detection: `crates/agent-supervisor-config/src/paths.rs` (`LEGACY_CONFIG_FILES`, `detect_legacy_files`, `is_legacy_config_path`, `legacy_migration_hint`)
  - Docs: `docs/run-sources.md` (migration instructions)
- **Callers:**
  - `agent-supervisor migrate` CLI subcommand (`src/config/cli.rs`).
  - `crates/agent-supervisor-config/src/lib.rs` and `crates/agent-supervisor-runtime/src/run/sources.rs` call `detect_legacy_files` / `is_legacy_config_path` / `legacy_migration_hint` only to fail closed with a migration error when legacy files (`sources.toml`, `workflows.toml`, `sources.json`) exist without `config.toml`; runtime never loads legacy formats.
- **Production usage and evidence:** Migration already completed.
  `~/.config/agent-supervisor/` runs on `config.toml` (updated `2026-12-28`) with
  archived `sources.json.migrated-20261224-toml`,
  `sources.toml.migrated-20261225-config`, and
  `workflows.toml.migrated-20261225-config` backups; no active `sources.json`,
  `sources.toml`, or `workflows.toml` remain.
- **Notes for #305:** Keep `crates/agent-supervisor-runtime/src/config_tools/validate.rs`
  (`agent-supervisor validate`). The active `launchd` plist still reads
  `webhook-url` and `webhook-secret` into `AGENT_SUPERVISOR_WEBHOOK_URL` /
  `AGENT_SUPERVISOR_WEBHOOK_SECRET`, and `config.toml` references `url_env` and
  `secret_env`; removing `migrate` must not remove `url_env` / `secret_env`
  support in `agent-supervisor-config` or `agent-supervisor-webhook`.

## 8. Status rows showing historical builds and stale decisions

- **Disposition:** `defer` (targeted by #302; keep `status` and `top` views, fix
  their stale/historical data sources in #302 and replace the underlying
  decision lifecycle in #304)
- **Source locations:**
  - Historical incident builds & counts:
    - `src/inspect/incidents.rs` (`render_status_builds`)
    - `src/inspect/status_digest.rs` (`render_kpi` calling `render_status_builds`; `collect_alerts` reading `/metrics/incidents/distinct_incidents`)
    - `src/inspect/header.rs` (`incidents` counter reading `/metrics/incidents/distinct_incidents`)
    - `crates/agent-supervisor-store/src/incidents/metrics.rs` (`IncidentState::metrics` aggregates every stored incident in `incidents` and every entry in `tasks_by_build` regardless of `resolved`)
  - Stale `sent` decisions and legacy `"Grok Bot · sent"` label:
    - `crates/agent-supervisor-runtime/src/run/reconcile.rs` (`should_reevaluate_decision` only re-evaluates `Pending` in `Live` mode, so a `Live` `Sent` `ticket_update` for a now-closed issue is never obsoleted by `obsolete_unjustified_decisions`)
    - `src/inspect/pipeline.rs` (`decision_row` defaults every `sent` decision without a matching webhook receipt — including direct-dispatched `ticket_update` — to `"Grok Bot · sent"`)
    - `src/inspect/pipeline_webhooks.rs` (`legacy_webhook_row` fallback `"Grok Bot · sent"`)
  - Stale `pending` comment decisions with no matching workflow step:
    - `crates/agent-supervisor-runtime/src/run/evaluate.rs` / `evaluate/pull_request.rs` (`evaluate_pr_comment` keeps `pr_comment` decisions `Justified` as long as the PR is open and the comment/thread exists, regardless of workflow step resolution)
    - `crates/agent-supervisor-runtime/src/run/planning.rs` (`discard_ineligible_pending` only inspects `issue_start`, `ticket_update`, `ticket_comment`, and `relaunch-*`, never `pr_comment` or unmatched resume steps)
- **Callers:**
  - `agent-supervisor status` (`src/inspect/mod.rs` -> `status_digest::render`)
  - `agent-supervisor status --json` (`inspection::read_snapshot_at`)
  - `agent-supervisor top` (`src/inspect/tui.rs` -> `pipeline::rows`, `header.rs`, `metrics.rs`)
- **Production usage and evidence:** Directly reproduces in live state:
  - `planning.incidents` holds `47` incidents where `resolved = true` (`active = 0`)
    and `47` `tasks_by_build` entries, causing `status` to report `47`
    historical builds on the `Incidents` line and count resolved incidents in
    `Alerts`.
  - `state.json` `decisions[]` holds `14` active decisions: `12` `pending`
    `pr_comment` (`delivery_channel = None`), `1` `pending` `ticket_update`
    (`delivery_channel = direct`), and `1` `sent` `ticket_update`
    (`delivery_channel = direct`, which renders with the `"Grok Bot · sent"`
    fallback whenever no webhook receipt matches).
- **Notes for #302:** Address all three behaviors in #302 without deleting the
  underlying subsystems prematurely; once #305 removes `incidents`, the
  incident status line disappears cleanly.

## 9. `self_update` (retained)

- **Disposition:** `keep`
- **Source locations:**
  - Process: `crates/agent-supervisor-process/src/self_update.rs` (`SelfUpdateRunner`, `SystemSelfUpdateRunner`)
  - Runtime: `crates/agent-supervisor-runtime/src/self_update/{mod,git,install}.rs`
  - Config: `crates/agent-supervisor-config/src/{model,document,lib,resolve,provenance,validation}.rs` (`SelfUpdateConfig`)
  - Pass & observations: `crates/agent-supervisor-runtime/src/run/pass.rs`, `run/dispatch/policy.rs`, `run/sources.rs`, `observations.rs` (`SelfUpdateObservation`, `last_self_update`)
  - CLI & UI: `src/run/cli.rs`, `src/run/cli/summary.rs`, `crates/agent-supervisor-runtime/src/inspection/{mod,events}.rs`, `src/inspect/{self_update,header,pipeline,status_digest,timeline_advisories,timeline_collect}.rs`
  - Docs: `docs/workflow-config.md` (`[self_update]`)
- **Callers:**
  - `run/pass.rs::execute_locked_pass` runs `self_update::run` at the end of live passes when `[self_update] enabled = true`.
  - Read-only status/TUI reporting via `observations.last_self_update`.
- **Production usage and evidence:** Actively used. `[self_update] enabled = true`
  is set in `~/.config/agent-supervisor/config.toml`; `14/20` recent passes in
  `observations.json` include a `self_update` report and `last_self_update` is
  populated. Issue #298 explicitly keeps `self_update` enabled and out of the
  deletion set.

## Deletion prerequisites for #305

Before removing any candidate subsystem in #305 (one block per PR), satisfy
these couplings uncovered by this inventory:

1. **Extract time helpers from `claims`:** move `elapsed_seconds` and
   `add_duration` out of `crates/agent-supervisor-store/src/claims/clock.rs`
   before deleting `claims/`.
2. **Preserve live `events` subcommands:** keep `events question` and
   `events reserve-linear-update` intact when removing `events ingest` and
   `session_events`.
3. **Decouple `provider_circuits` from `session_events`:** update
   `crates/agent-supervisor-runtime/src/run/provider_circuits.rs` and
   `run/reconcile.rs::has_session_event_trace` before removing
   `planning.session_events`.
4. **Maintain `state.json` upgrade compatibility:** `PlanState` and
   `MachineState` enforce `#[serde(deny_unknown_fields)]` (see
   [state-schema.md](state-schema.md)). Any removal of `planning.incidents`,
   `planning.outcome_metrics`, `planning.loop_detection`,
   `planning.session_events`, `planning.reservations`, or historical claim fields
   must discard or migrate legacy keys on load so live `state.json` files and
   frozen schema fixtures continue to load cleanly.
