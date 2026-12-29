use std::{error::Error, num::NonZeroU64};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, EventId,
    ExternalId, Forge, NonEmptyText, RepositoryId, Timestamp, Tracker,
    lifecycle::{Repository, TicketIdentity, WorkItemEpoch, WorkItemId},
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, MachineState, RunLock, RunLockAcquisition, RunMode,
    StateStore,
};
use serde_json::Value;

pub(crate) use crate::store_process::{
    ChildGuard, HELPER_ROLE_ENV, HELPER_ROOT_ENV, TempTestDir, emit_marker, parse_mode_env,
    spawn_helper, wait_for_marker,
};

pub(crate) fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

pub(crate) fn text(raw: &str) -> Result<NonEmptyText, Box<dyn Error>> {
    Ok(NonEmptyText::parse(raw)?)
}

pub(crate) fn nz(v: u64) -> Result<NonZeroU64, Box<dyn Error>> {
    NonZeroU64::new(v).ok_or_else(|| "expected non-zero u64".into())
}

pub(crate) fn github_item(
    repo: &str,
    number: &str,
    epoch: u64,
) -> Result<WorkItemId, Box<dyn Error>> {
    Ok(WorkItemId::new(
        Repository::new(Forge::Github, RepositoryId::parse(repo)?),
        TicketIdentity::new(Tracker::GithubIssues, ExternalId::parse(number)?),
        WorkItemEpoch::new(epoch)?,
    ))
}

pub(crate) fn sample_event(suffix: &str) -> Result<EventId, Box<dyn Error>> {
    Ok(format!("github:SebastienElet/agent-supervisor#7:comment={suffix}").parse()?)
}

pub(crate) fn sample_decision(
    id: &str,
    created_at: &str,
) -> Result<DecisionRecord, Box<dyn Error>> {
    Ok(DecisionRecord::new_pending(
        DecisionId::parse(id)?,
        DecisionKind::parse("handle_pr")?,
        vec![sample_event("IC_1")?],
        text("Review feedback needs action")?,
        ts(created_at)?,
    )?)
}

pub(crate) fn sample_adapter_result(collected_at: &str) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: 1,
        adapter: AdapterId::Github,
        collected_at: ts(collected_at)?,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            12,
            Some(4988),
            Some(5000),
            Some(ts("2026-12-15T15:00:00Z")?),
        )?,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    })?)
}

pub(crate) fn sample_large_state(
    mode: RunMode,
    updated_at: &str,
    prefix: &str,
    count: usize,
) -> Result<MachineState, Box<dyn Error>> {
    let mut state = MachineState::empty(mode, ts(updated_at)?);
    state.upsert_adapter(sample_adapter_result(updated_at)?);
    for idx in 0..count {
        let decision = DecisionRecord::new_pending(
            DecisionId::parse(format!("{prefix}-{idx:04}"))?,
            DecisionKind::parse("handle_pr")?,
            vec![sample_event(&format!("{prefix}_{idx}"))?],
            text(&format!(
                "Decision payload {prefix} #{idx} carrying enough bytes to make disk writes non-trivial"
            ))?,
            ts(updated_at)?,
        )?;
        state.insert_pending_decision(decision)?;
    }
    Ok(state)
}

pub(crate) fn set_json_field(
    value: &mut Value,
    key: &str,
    field_value: Value,
) -> Result<(), Box<dyn Error>> {
    value
        .as_object_mut()
        .ok_or("expected JSON object")?
        .insert(key.to_owned(), field_value);
    Ok(())
}

pub(crate) fn acquire_lock(store: &StateStore) -> Result<RunLock, Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock acquisition".into());
    };
    Ok(lock)
}

pub(crate) fn save_state_with_lock(
    store: &StateStore,
    state: &MachineState,
) -> Result<(), Box<dyn Error>> {
    let lock = acquire_lock(store)?;
    lock.save_state(state)?;
    lock.release()?;
    Ok(())
}

pub(crate) fn assert_store_entities(
    store: &StateStore,
    state: &MachineState,
    blocked: &Value,
    obs: &Value,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(store.load_state()?.as_ref(), Some(state));
    assert_eq!(store.read_blocked_file::<Value>()?.as_ref(), Some(blocked));
    assert_eq!(store.load_observations::<Value>()?.as_ref(), Some(obs));
    Ok(())
}
