use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, DegradedScopes,
    ErrorCode, Forge, NonEmptyText, POLL_INTERVAL_CODE, PartialError, PartialErrorScope,
    RepositoryId, SCHEMA_VERSION,
    lifecycle::{
        Observation, ObservationCoverage, ObservationDimension, ObservedCheckout, SuspendReason,
        UnknownReason, WorkItemCommand,
    },
};
use agent_supervisor_runtime::lifecycle::{
    BatchItemInput, CheckoutInspection, ExecutedItemOutcome, GithubObservationContext,
    absorb_observations, execute_github_lifecycle_batch, project_github_observations,
};
use agent_supervisor_store::store::{MachineState, RunMode};

use crate::runtime_support::herdr::empty_herdr;

use super::{
    REPO, RecordingPort, TestResult, acquire_lock, github_issues_adapter, live_store, pass_config,
    temp_root, trusted_policy, ts, work_item,
};

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises degraded, fresh, retained-complete, and stale-beyond-budget observations"
)]
fn tri_state_unknown_and_degraded_observations_produce_zero_external_effects() -> TestResult {
    let dir = temp_root("unknown-observations")?;
    let store = live_store(&dir);
    let lock = acquire_lock(&store)?;
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t_stale = ts("2026-12-28T12:00:00Z")?;
    let policy = trusted_policy(REPO)?;
    let config = pass_config(2, 2)?;
    let id = work_item(REPO, "20", 1)?;

    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let entry = state
        .lifecycles_mut()
        .entry_or_create(id.clone(), t0.clone());

    let degraded_adapter = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: t0.clone(),
        tickets: Vec::new(),
        pull_requests: Vec::new(),
        partial_errors: vec![PartialError::new(
            PartialErrorScope::Repository {
                forge: Forge::Github,
                repository: RepositoryId::parse(REPO)?,
            },
            Some(ErrorCode::parse("github_timeout")?),
            NonEmptyText::parse("github api timeout")?,
        )],
        api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)?,
    })?;
    let degraded = DegradedScopes::from_adapter_result(&degraded_adapter);
    let herdr_empty = empty_herdr()?;

    let ctx_degraded = GithubObservationContext {
        github_adapter: Some(&degraded_adapter),
        degraded: Some(&degraded),
        include_issues: true,
        scoped_repositories: None,
        herdr: &herdr_empty,
        active_worktrees: &[],
        policy: &policy,
        now: &t0,
        stale_budget_secs: 600,
    };
    let degraded_obs = project_github_observations(
        entry,
        &ctx_degraded,
        CheckoutInspection::Unavailable {
            detail: "git unavailable".to_owned(),
        },
    );
    assert!(degraded_obs.ticket.is_unknown());
    assert!(degraded_obs.pull_request.is_unknown());
    assert!(degraded_obs.checkout.is_unknown());

    let port = RecordingPort::default();
    let report = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[BatchItemInput::new(id.clone(), Ok(degraded_obs))],
        &port,
        &config,
        &t0,
    )?;
    assert_eq!(port.launch_calls.borrow().len(), 0);
    assert!(matches!(
        report.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            command: WorkItemCommand::Suspend {
                reason: SuspendReason::UnknownObservation {
                    dimension: ObservationDimension::Ticket,
                    ..
                }
            },
            external_effect_attempted: false,
            ..
        })
    ));

    let clean_adapter = github_issues_adapter(REPO, &[20], t0.clone())?;
    let clean_degraded = DegradedScopes::from_adapter_result(&clean_adapter);
    let ctx_fresh = GithubObservationContext {
        github_adapter: Some(&clean_adapter),
        degraded: Some(&clean_degraded),
        include_issues: true,
        scoped_repositories: None,
        herdr: &herdr_empty,
        active_worktrees: &[],
        policy: &policy,
        now: &t0,
        stale_budget_secs: 600,
    };
    let fresh_obs = project_github_observations(
        state.lifecycles().get(&id).ok_or("entry")?,
        &ctx_fresh,
        CheckoutInspection::Complete(ObservedCheckout::Absent),
    );
    assert!(fresh_obs.ticket.is_fresh());
    if let Some(entry_mut) = state.lifecycles_mut().get_mut(&id) {
        absorb_observations(entry_mut, &fresh_obs, &t0);
    }

    let poll_skipped = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: t0.clone(),
        tickets: Vec::new(),
        pull_requests: Vec::new(),
        partial_errors: vec![PartialError::new(
            PartialErrorScope::Adapter,
            Some(ErrorCode::parse(POLL_INTERVAL_CODE)?),
            NonEmptyText::parse("poll interval not elapsed")?,
        )],
        api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)?,
    })?;
    let ctx_retained = GithubObservationContext {
        github_adapter: Some(&poll_skipped),
        degraded: None,
        include_issues: true,
        scoped_repositories: None,
        herdr: &herdr_empty,
        active_worktrees: &[],
        policy: &policy,
        now: &t0,
        stale_budget_secs: 600,
    };
    let retained_obs = project_github_observations(
        state.lifecycles().get(&id).ok_or("entry")?,
        &ctx_retained,
        CheckoutInspection::Complete(ObservedCheckout::Absent),
    );
    assert!(matches!(
        retained_obs.ticket,
        Observation::Retained {
            coverage: ObservationCoverage::Complete,
            ..
        }
    ));

    let ctx_stale = GithubObservationContext {
        now: &t_stale,
        ..ctx_retained
    };
    let stale_obs = project_github_observations(
        state.lifecycles().get(&id).ok_or("entry")?,
        &ctx_stale,
        CheckoutInspection::Complete(ObservedCheckout::Absent),
    );
    assert!(matches!(
        stale_obs.ticket,
        Observation::Unknown {
            reason: UnknownReason::StaleBeyondBudget { .. }
        }
    ));

    let report_stale = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[BatchItemInput::new(id, Ok(stale_obs))],
        &port,
        &config,
        &t_stale,
    )?;
    lock.release()?;
    assert_eq!(port.launch_calls.borrow().len(), 0);
    assert!(matches!(
        report_stale.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            command: WorkItemCommand::Suspend { .. },
            external_effect_attempted: false,
            ..
        })
    ));
    Ok(())
}
