use std::error::Error;

use crate::{AgentStatus, HerdrId, NonEmptyText};

use super::{
    Observation, ObservationCoverage, ObservationDimension, ObservedPullRequest, ObservedSession,
    SuspendReason, UnknownReason, WorkItemCommand, WorkItemLifecycle, reconcile,
    test_support::{pending_start_intention, ready_observations, reconcile_ctx, ts, work_item},
};

#[test]
fn invariant_3_unknown_and_partial_retained_observations_suspend_all_external_effects()
-> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-28T10:00:00Z")?;
    let id = work_item("acme/service", "issue-99", 1)?;
    let lifecycle = WorkItemLifecycle::new(id.clone());
    let ctx = reconcile_ctx(now.clone());

    let reason = UnknownReason::SourceUnavailable {
        detail: NonEmptyText::parse("github api 503")?,
    };
    for dimension in [
        ObservationDimension::Ticket,
        ObservationDimension::PullRequest,
        ObservationDimension::Session,
        ObservationDimension::Checkout,
    ] {
        let mut obs = ready_observations(&now)?;
        match dimension {
            ObservationDimension::Ticket => obs.ticket = Observation::unknown(reason.clone()),
            ObservationDimension::PullRequest => {
                obs.pull_request = Observation::unknown(reason.clone());
            }
            ObservationDimension::Session => obs.session = Observation::unknown(reason.clone()),
            ObservationDimension::Checkout => obs.checkout = Observation::unknown(reason.clone()),
        }
        let cmd = reconcile(&lifecycle, &obs, &ctx);
        assert_eq!(
            cmd,
            WorkItemCommand::Suspend {
                reason: SuspendReason::UnknownObservation {
                    dimension,
                    reason: reason.clone(),
                },
            }
        );
        assert!(cmd.is_suspended());
        assert!(!cmd.has_external_effect());
    }

    let mut partial_obs = ready_observations(&now)?;
    partial_obs.pull_request = Observation::retained(
        ObservedPullRequest::None,
        ts("2026-12-28T09:50:00Z")?,
        ObservationCoverage::Partial {
            scope: NonEmptyText::parse("graphql_issues_partial")?,
        },
    );
    let partial_cmd = reconcile(&lifecycle, &partial_obs, &ctx);
    assert!(partial_cmd.is_suspended());
    assert!(!partial_cmd.has_external_effect());

    let mut complete_retained = ready_observations(&now)?;
    complete_retained.pull_request = Observation::retained(
        ObservedPullRequest::None,
        ts("2026-12-28T09:58:00Z")?,
        ObservationCoverage::Complete,
    );
    assert_eq!(
        reconcile(&lifecycle, &complete_retained, &ctx),
        WorkItemCommand::StartSession
    );

    let mut pending_lifecycle = WorkItemLifecycle::new(id.clone());
    let (_, _, intention) = pending_start_intention(
        &id,
        "sup-a",
        1,
        "2026-12-28T10:00:00Z",
        "2026-12-28T10:05:00Z",
        now.clone(),
    )?;
    pending_lifecycle.register_intention(intention)?;
    let mut unknown_session = ready_observations(&now)?;
    unknown_session.session = Observation::unknown(UnknownReason::Unobserved);
    let pending_cmd = reconcile(&pending_lifecycle, &unknown_session, &ctx);
    assert!(pending_cmd.is_suspended());
    assert!(!pending_cmd.has_external_effect());

    let mut unknown_agent_status = ready_observations(&now)?;
    unknown_agent_status.session = Observation::fresh(
        ObservedSession::Live {
            terminal_id: HerdrId::parse("term-1")?,
            session_id: None,
            status: AgentStatus::Unknown,
            completion_seq: None,
        },
        now,
    );
    let status_cmd = reconcile(&lifecycle, &unknown_agent_status, &ctx);
    assert!(status_cmd.is_suspended());
    assert!(!status_cmd.has_external_effect());
    Ok(())
}
