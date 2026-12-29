use std::{cell::Cell, time::Duration};

use agent_supervisor_config::{Permission, WorkflowConfig};
use agent_supervisor_domain::{CommitSha, Timestamp};
use agent_supervisor_runtime::review::{
    CodingAgent, Evaluation, Outcome, Result as ReviewResult, ReviewLockAcquisition, Snapshot,
    Target, advance_unlocked, try_acquire_review_lock,
};
use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};

use crate::{
    forge_support::{AgentStub, ForgeStub, Harness, TestResult, target},
    runtime_support::ts,
};

struct LockingCheckAgent {
    store: StateStore,
    target: Target,
    now: Timestamp,
    run_lock_free: Cell<bool>,
    review_lock_busy: Cell<bool>,
    concurrent_outcome_in_progress: Cell<bool>,
}

impl CodingAgent for LockingCheckAgent {
    fn evaluate(
        &self,
        config: &WorkflowConfig,
        target: &Target,
        snapshot: &Snapshot,
    ) -> ReviewResult<Evaluation> {
        let review_busy = matches!(
            try_acquire_review_lock(self.store.paths(), &self.target)?,
            ReviewLockAcquisition::Busy
        );
        self.review_lock_busy.set(review_busy);

        let concurrent_forge = ForgeStub::new().map_err(|err| err.to_string())?;
        let concurrent_agent = AgentStub::default();
        let concurrent = advance_unlocked(
            &self.store,
            config,
            target,
            &concurrent_forge,
            &concurrent_agent,
            &self.now,
            Duration::from_millis(50),
        )?;
        self.concurrent_outcome_in_progress
            .set(concurrent == Outcome::InProgress && concurrent_agent.calls.get() == 0);

        if let RunLockAcquisition::Acquired(lock) = self
            .store
            .try_acquire_run_lock()
            .map_err(|err| err.to_string())?
        {
            self.run_lock_free.set(true);
            let mut state = lock
                .load_state()
                .map_err(|err| err.to_string())?
                .unwrap_or_else(|| MachineState::empty(RunMode::Live, self.now.clone()));
            state
                .planning_mut()
                .handled_events
                .insert("concurrent-pass-event".to_owned());
            lock.save_state(&state).map_err(|err| err.to_string())?;
            lock.release().map_err(|err| err.to_string())?;
        }

        Ok(Evaluation {
            head: CommitSha::parse(snapshot.head.as_str()).map_err(|err| err.to_string())?,
            needs_fix: false,
            changes: "Reviewed cleanly".into(),
            tests: "Passed".into(),
            caveats: "None".into(),
        })
    }
}

#[test]
fn advance_unlocked_releases_run_lock_during_evaluation_and_preserves_concurrent_state()
-> TestResult {
    let harness = Harness::new()?;
    let config = harness.default_config()?;
    let state_dir = harness.join("state");
    let store = StateStore::new(&state_dir, RunMode::Live);
    let now = ts("2026-12-15T14:00:00Z")?;
    let forge = ForgeStub::new()?;
    let agent = LockingCheckAgent {
        store: store.clone(),
        target: target(),
        now: now.clone(),
        run_lock_free: Cell::new(false),
        review_lock_busy: Cell::new(false),
        concurrent_outcome_in_progress: Cell::new(false),
    };

    let outcome = advance_unlocked(
        &store,
        &config,
        &target(),
        &forge,
        &agent,
        &now,
        Duration::from_millis(200),
    )?;
    assert_eq!(outcome, Outcome::Done);
    assert!(
        agent.run_lock_free.get(),
        "RunLock must be released before CodingAgent::evaluate runs"
    );
    assert!(
        agent.review_lock_busy.get(),
        "Dedicated per-target review lock must be held during CodingAgent::evaluate"
    );
    assert!(
        agent.concurrent_outcome_in_progress.get(),
        "Concurrent advance_unlocked for the same target must return InProgress without running CodingAgent"
    );

    let persisted = store.load_state()?.ok_or("persisted state")?;
    assert!(
        persisted
            .planning()
            .handled_events
            .contains("concurrent-pass-event"),
        "Concurrent state written while CodingAgent ran must not be clobbered"
    );
    let writes = forge.writes.borrow();
    assert_eq!(
        writes.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
        [Permission::Publish, Permission::Approve, Permission::Merge]
    );
    Ok(())
}
