use std::error::Error;

use crate::{
    ActorId, Forge, HerdrId, NonEmptyText, PullRequestKey, PullRequestNumber, RepositoryId,
    TicketState,
};

use super::{
    EpochPullRequest, EscalationQuestion, EscalationReason, EscalationResolution, HumanEscalation,
    LifecycleError, Observation, ObservedPullRequest, ObservedPullRequestState, ObservedTicket,
    ObsolescenceProof, PublishedPullRequest, PullRequestLifecycle, ReconcileContext,
    SessionLifecycle, WorkItemCommand, WorkItemEpoch, WorkItemLifecycle, reconcile,
    test_support::{ready_observations, sha, ts, work_item},
};

#[test]
fn invariant_4_published_pull_request_never_causes_relaunch() -> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-28T10:00:00Z")?;
    let id = work_item("acme/service", "issue-77", 1)?;
    let pr = PublishedPullRequest::for_work_item(&id, PullRequestNumber::new(15)?, sha('c')?, None);
    let obs = ready_observations(&now)?;
    let ctx = ReconcileContext {
        now: now.clone(),
        has_capacity: true,
        completion_confirm_secs: 300,
    };

    for pr_state in [
        PullRequestLifecycle::Open {
            pr: pr.clone(),
            is_draft: false,
        },
        PullRequestLifecycle::Open {
            pr: pr.clone(),
            is_draft: true,
        },
        PullRequestLifecycle::MergedInEpoch {
            pr: pr.clone(),
            merged_at: now.clone(),
        },
        PullRequestLifecycle::ClosedInEpoch {
            pr,
            closed_at: now.clone(),
        },
    ] {
        for session_state in [
            SessionLifecycle::None,
            SessionLifecycle::Lost {
                terminal_id: Some(HerdrId::parse("term-lost")?),
                lost_at: now.clone(),
                reason: NonEmptyText::parse("pane exited")?,
            },
        ] {
            let mut lifecycle = WorkItemLifecycle::new(id.clone());
            lifecycle.set_pull_request(pr_state.clone())?;
            lifecycle.set_session(session_state);
            assert!(!lifecycle.can_start_or_resume());
            let cmd = reconcile(&lifecycle, &obs, &ctx);
            assert!(!cmd.has_external_effect());
            assert_ne!(cmd, WorkItemCommand::StartSession);
            assert_ne!(cmd, WorkItemCommand::ResumeSession);
        }
    }
    Ok(())
}

#[test]
fn invariant_5_human_escalation_persists_until_explicit_resolution_or_proven_obsolescence()
-> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-28T10:00:00Z")?;
    let id = work_item("acme/service", "issue-55", 1)?;
    let mut lifecycle = WorkItemLifecycle::new(id);
    let reason = EscalationReason::PolicyRequired {
        detail: NonEmptyText::parse("needs human approval for schema migration")?,
    };
    let question = EscalationQuestion::Custom(NonEmptyText::parse(
        "Approve dropping legacy index before launch?",
    )?);
    lifecycle.escalate_to_human(reason.clone(), question.clone(), now.clone());

    assert!(!lifecycle.can_start_or_resume());
    assert!(!lifecycle.consumes_start_budget());

    let obs = ready_observations(&now)?;
    let ctx = ReconcileContext {
        now: now.clone(),
        has_capacity: true,
        completion_confirm_secs: 300,
    };
    assert_eq!(
        reconcile(&lifecycle, &obs, &ctx),
        WorkItemCommand::AwaitHuman { reason, question }
    );

    let mut closed_ticket_obs = ready_observations(&now)?;
    closed_ticket_obs.ticket = Observation::fresh(
        ObservedTicket {
            state: TicketState::parse("closed")?,
            assigned_to_supervisor: true,
        },
        now.clone(),
    );
    assert_eq!(
        reconcile(&lifecycle, &closed_ticket_obs, &ctx),
        WorkItemCommand::ResolveObsoleteEscalation {
            proof: ObsolescenceProof::TicketClosedInTracker {
                state: TicketState::parse("closed")?,
            },
        }
    );

    let pr_key = PullRequestKey::new(
        Forge::Github,
        RepositoryId::parse("acme/service")?,
        PullRequestNumber::new(88)?,
    );
    let mut merged_pr_obs = ready_observations(&now)?;
    merged_pr_obs.pull_request = Observation::fresh(
        ObservedPullRequest::Present(EpochPullRequest::new(
            pr_key.clone(),
            WorkItemEpoch::new(1)?,
            ObservedPullRequestState::Merged {
                head_sha: sha('d')?,
                merged_at: now.clone(),
            },
            None,
        )),
        now.clone(),
    );
    assert_eq!(
        reconcile(&lifecycle, &merged_pr_obs, &ctx),
        WorkItemCommand::ResolveObsoleteEscalation {
            proof: ObsolescenceProof::PullRequestMergedInEpoch { pr: pr_key },
        }
    );

    let invalid_proof = EscalationResolution::ProvenObsolete {
        proof: ObsolescenceProof::WorkItemEpochSuperseded {
            new_epoch: WorkItemEpoch::new(1)?,
        },
        verified_at: now.clone(),
    };
    assert_eq!(
        lifecycle.resolve_human_escalation(&invalid_proof),
        Err(LifecycleError::EpochMismatch {
            expected: WorkItemEpoch::new(1)?,
            observed: WorkItemEpoch::new(1)?,
        })
    );
    assert!(lifecycle.human_escalation().is_awaiting_human());

    let answer = EscalationResolution::ExplicitHumanAnswer {
        actor: ActorId::parse("sebastien")?,
        resolved_at: now,
        note: Some(NonEmptyText::parse("approved")?),
    };
    lifecycle.resolve_human_escalation(&answer)?;
    assert_eq!(lifecycle.human_escalation(), &HumanEscalation::None);
    assert_eq!(
        reconcile(&lifecycle, &obs, &ctx),
        WorkItemCommand::StartSession
    );
    Ok(())
}
