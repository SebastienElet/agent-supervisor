use std::{collections::BTreeMap, error::Error, fs, path::PathBuf};

use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::{Candidate, CandidateKind, Priority, Readiness, StepTrigger};
use agent_supervisor_runtime::{
    observations::Observations,
    plan::PlanSnapshot,
    run::{RunError, dispatch::DispatchCommand},
};
use agent_supervisor_store::store::{MachineState, RunLockAcquisition, StateStore};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

pub(in crate::inspect) struct NoopCommands;

impl DispatchCommand for NoopCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        Err(RunError::WakeupDispatch {
            message: format!("unexpected command {program} {args:?}"),
        })
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        Err(RunError::WakeupDispatch {
            message: format!("unexpected text command {program} {args:?}"),
        })
    }
}

pub(in crate::inspect) fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inspect")
}

pub(in crate::inspect) fn temp_dir(prefix: &str) -> Result<PathBuf, Box<dyn Error>> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "supervisor-{prefix}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir_all(&root)?;
    Ok(root)
}

pub(in crate::inspect) const fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

pub(in crate::inspect) fn issue_candidate(
    repo: &str,
    num: u64,
    priority: Priority,
    readiness: Readiness,
    author: &str,
    queued_at: Timestamp,
) -> Result<Candidate, Box<dyn Error>> {
    let work_id = format!("{repo}#{num}");
    Ok(Candidate {
        id: format!("issue:{work_id}"),
        work_id,
        repository: Some(RepositoryId::parse(repo)?),
        human_request: None,
        trigger: StepTrigger::Automatic,
        readiness,
        step_score: None,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority,
        queued_at,
        author: Some(author.into()),
        assignees: vec![],
        labels: vec![],
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: vec![],
        available: true,
    })
}

pub(in crate::inspect) const fn empty_plan_snapshot(
    candidates: Vec<Candidate>,
    quota_used_percent: Option<f64>,
) -> PlanSnapshot {
    PlanSnapshot {
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
        review_yield_details: BTreeMap::new(),
        candidates,
        workload: vec![],
        quota_used_percent,
        default_provider_pool: None,
    }
}

pub(in crate::inspect) fn save_state_and_observations(
    store: &StateStore,
    state: &MachineState,
    observations: &Observations,
) -> Result<(), Box<dyn Error>> {
    save_state_bundle(store, state, observations, None)
}

pub(in crate::inspect) fn save_state_bundle(
    store: &StateStore,
    state: &MachineState,
    observations: &Observations,
    blocked_json: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(state)?;
    lock.save_observations(observations)?;
    if let Some(raw) = blocked_json {
        let value: Value = serde_json::from_str(raw)?;
        lock.save_blocked_file(store.mode(), &value)?;
    }
    lock.release()?;
    Ok(())
}
