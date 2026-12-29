use std::{error::Error, num::NonZeroU64, time::Duration};

use agent_supervisor_domain::{
    AdapterResult, CiConclusion, CiRun, CiStatus, Comment, NonEmptyText, Timestamp,
};
use agent_supervisor_planning::wakeup::{
    UtcOffset, WakeupBlockReason, WakeupDeferral, WakeupGate, WakeupPolicy, WindowTimezone,
};
use agent_supervisor_process::route::CodexbarRunner;
use agent_supervisor_runtime::run::{
    DEFAULT_POLL_INTERVAL, KIND_CI_FAILURE, KIND_CI_PASSED, KIND_DECLARED_BLOCKED, KIND_PR_COMMENT,
    RunError, RunReport, WakeupDispatcher, evaluate_state_wakeup_gate, evaluate_wakeup_gate,
    extract_wakeup_timestamps, is_within_weekday_window,
};
use agent_supervisor_store::clock::{Clock, ManualClock};
use agent_supervisor_store::store::{
    DecisionId, DecisionStatus, RunLockAcquisition, RunMode, StateStore,
};

use crate::runtime_support::adapter::{
    RecordingDispatcher, StaticAdapter, github_adapter, record_handled_decisions,
};
use crate::runtime_support::codexbar::StubCodexbar;
use crate::runtime_support::fixtures::{PrBuilder, ci_run, comment};
use crate::runtime_support::herdr::StaticHerdr;
use crate::runtime_support::temp_root::TempRoot;
use crate::runtime_support::ts;
use crate::scheduling::{run_pass, run_pass_with_policy};

fn ci_done(
    id: &str,
    attempt: u32,
    conclusion: CiConclusion,
    at: &Timestamp,
) -> Result<CiRun, Box<dyn Error>> {
    ci_run(
        id,
        "ci",
        attempt,
        CiStatus::Completed,
        Some(conclusion),
        Some(at.clone()),
    )
}

fn pr_snapshot(
    at: &Timestamp,
    ci_runs: Vec<CiRun>,
    comments: Vec<Comment>,
) -> Result<AdapterResult, Box<dyn Error>> {
    let builder = ci_runs
        .into_iter()
        .fold(PrBuilder::open(42, 'a', at.clone()), PrBuilder::ci);
    let pr = comments
        .into_iter()
        .fold(builder, PrBuilder::comment)
        .build()?;
    github_adapter(at, vec![pr], Vec::new(), Vec::new())
}

struct RunHarness {
    _tmp: TempRoot,
    store: StateStore,
    herdr: StaticHerdr,
    codexbar: StubCodexbar,
    dispatcher: RecordingDispatcher,
    clock: ManualClock,
}

impl RunHarness {
    fn new(label: &str, start_at: &str) -> Result<Self, Box<dyn Error>> {
        Self::with_mode(label, start_at, RunMode::Live)
    }

    fn with_mode(label: &str, start_at: &str, mode: RunMode) -> Result<Self, Box<dyn Error>> {
        let tmp = TempRoot::new("debounce", label)?;
        let store = tmp.store(mode);
        Ok(Self {
            _tmp: tmp,
            store,
            herdr: StaticHerdr::ok()?,
            codexbar: StubCodexbar::codex_eligible(),
            dispatcher: RecordingDispatcher::accepting(),
            clock: ManualClock::new(ts(start_at)?),
        })
    }

    fn poll_pr(
        &self,
        ci_runs: Vec<CiRun>,
        comments: Vec<Comment>,
    ) -> Result<RunReport, Box<dyn Error>> {
        let now = self.clock.now()?;
        let snap = pr_snapshot(&now, ci_runs, comments)?;
        Ok(run_pass(
            &self.store,
            now,
            &self.herdr,
            &StaticAdapter::ok(snap),
            &self.codexbar,
            &self.dispatcher,
        )?)
    }

    fn poll_custom(
        &self,
        ci_runs: Vec<CiRun>,
        comments: Vec<Comment>,
        codexbar: &dyn CodexbarRunner,
        dispatcher: &dyn WakeupDispatcher,
        policy: &WakeupPolicy,
    ) -> Result<RunReport, RunError> {
        let Ok(now) = self.clock.now() else {
            return Err(RunError::InvalidConfig {
                reason: "manual clock failed",
            });
        };
        let Ok(snap) = pr_snapshot(&now, ci_runs, comments) else {
            return Err(RunError::InvalidConfig {
                reason: "failed to construct snapshot",
            });
        };
        run_pass_with_policy(
            &self.store,
            now,
            &self.herdr,
            &StaticAdapter::ok(snap),
            codexbar,
            dispatcher,
            policy,
        )
    }

    fn record_handled(&self, ids: &[DecisionId], at: &Timestamp) -> Result<(), Box<dyn Error>> {
        record_handled_decisions(&self.store, ids, at)
    }
}

fn assert_deferral_unlocks_at_next_allowed(
    now: &str,
    history: &[Timestamp],
    policy: &WakeupPolicy,
    expected_reason: WakeupBlockReason,
    expected_next: &str,
) -> Result<(), Box<dyn Error>> {
    let gate = evaluate_wakeup_gate(&ts(now)?, history, policy)?;
    let WakeupGate::Defer(deferral) = gate else {
        return Err(format!("expected Defer at {now}, got {gate:?}").into());
    };
    assert_eq!(deferral.reason, expected_reason);
    assert_eq!(deferral.next_allowed_at, ts(expected_next)?);

    let at_next = evaluate_wakeup_gate(&deferral.next_allowed_at, history, policy)?;
    assert!(
        matches!(at_next, WakeupGate::Allow { .. }),
        "expected Allow at next_allowed_at={}, got {at_next:?}",
        deferral.next_allowed_at
    );
    Ok(())
}

mod dispatch;
mod guards;
mod hourly_cap;
mod issue_22;
mod lifecycle;
mod timezones;
mod windows;
