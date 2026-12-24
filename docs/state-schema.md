# Persisted state schema compatibility

`state.json` stores durable machine state (`MachineState` and `PlanState`) across
restarts, in-place upgrades and `self_update` rebuilds. `observations.json` also
embeds `PlanState` under `plan.input.state`.

Persisted state types keep strict validation (`#[serde(deny_unknown_fields)]`,
`STATE_SCHEMA_VERSION` checks and domain invariants in `MachineState::new`) so
corrupt files and unmigrated field changes fail loudly instead of silently
dropping persisted state such as pending review intents, executions or decisions.

## Rules for schema changes

Every change to a struct serialized into `state.json` (or embedded in
`observations.json`) must preserve clean in-place upgrades from prior releases:

- **Add a field**: give the new field `#[serde(default)]` (via a struct-level or
  field-level default) and, where appropriate, `skip_serializing_if` so older
  files omitting the field load with the expected default.
- **Rename a field**: retain backward-compatible deserialization with
  `#[serde(alias = "<old_name>")]` on the renamed field (for example,
  `#[serde(alias = "pr_fixes")]` on `PlanState::reviews`), or implement an
  explicit lossless migration in `MachineStateInput` / `TryFrom`. Serialization
  writes only the canonical name. Payloads containing both the old and new keys
  remain rejected so conflicting state is never overwritten silently.
- **Retire a field**: do not delete a field from a `deny_unknown_fields` struct
  while existing `state.json` files may still contain it. Either migrate its
  data on load and omit it when writing (`MachineStateInput.adapters` ->
  `adapter_memory`), retain it with `#[serde(skip_serializing)]`
  (`PlanState.reservations`), or explicitly discard the legacy key on load with
  `#[serde(rename = "<old_name>", skip_serializing, deserialize_with = ...)]`.
- **Make an incompatible change**: increment `STATE_SCHEMA_VERSION` and add an
  explicit versioned migration. Unsupported versions fail closed with
  `StoreError::UnsupportedSchemaVersion`.

## Upgrade behavior

- Read-only commands (`top`, `status`, `explain`, `tick --dry-run`) load prior
  `state.json` and `observations.json` files without acquiring the run lock or
  rewriting files on disk.
- The next `agent-supervisor run` pass loads the migrated state, preserves
  existing planning and decision data, and atomically rewrites `state.json` and
  `observations.json` using the canonical field names.

## Required regression coverage

Frozen historical `state.json` fixtures live under
`crates/agent-supervisor-store/tests/fixtures/` and are exercised by
`crates/agent-supervisor-store/tests/store/schema_compat.rs`:

- Never edit an existing historical fixture to mask a field rename or removal.
- When adding, renaming or retiring persisted fields, update or add a fixture
  covering the new canonical shape alongside the existing historical fixtures
  and verify both `run` and read-only `top` / `status` recovery.
