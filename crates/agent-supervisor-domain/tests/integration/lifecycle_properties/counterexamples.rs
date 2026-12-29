use std::error::Error;

use agent_supervisor_domain::{
    AgentStatus, Forge, HerdrId, PullRequestNumber,
    lifecycle::{
        BatchBudget, BatchWorkItem, EscalationQuestion, EscalationReason, IntentionKind,
        Observation, ObservedCheckout, ObservedPullRequest, ObservedSession, PublishedPullRequest,
        PullRequestLifecycle, ReconcileContext, SessionLifecycle, WorkItemCommand, WorkItemEpoch,
        WorkItemLifecycle, WorkItemOutcome, reconcile, reconcile_batch,
    },
};

use super::{
    fixtures::{make_intention, open_pr, sha, text, ts, work_item},
    generators::ready_obs,
};

#[test]
#[ignore = "real defect in lifecycle::reconcile: Pending intention bypasses guards and BatchBudget"]
fn counterexample_pending_intention_bypasses_guards_and_budget() -> Result<(), Box<dyn Error>> {
    let id_a = work_item(Forge::Github, "acme/svc", "1", 1)?;
    let id_b = work_item(Forge::Github, "acme/svc", "2", 1)?;
    let mut item_a = WorkItemLifecycle::new(id_a.clone());
    let mut item_b = WorkItemLifecycle::new(id_b.clone());
    let (_, intent_a) = make_intention(&id_a, IntentionKind::StartSession, 1, 1, 0)?;
    let (_, intent_b) = make_intention(&id_b, IntentionKind::StartSession, 1, 1, 0)?;
    item_a.register_intention(intent_a)?;
    item_b.register_intention(intent_b)?;

    let ctx = ReconcileContext {
        now: ts(10)?,
        has_capacity: true,
        completion_confirm_secs: 300,
    };
    let mut violations = Vec::new();

    let mut obs_unknown = ready_obs(10)?;
    obs_unknown.session = Observation::fresh(
        ObservedSession::Live {
            terminal_id: HerdrId::parse("term-1")?,
            session_id: None,
            status: AgentStatus::Unknown,
            completion_seq: None,
        },
        ts(10)?,
    );
    if !reconcile(&item_a, &obs_unknown, &ctx).is_suspended() {
        violations.push("Pending dispatched despite AgentStatus::Unknown");
    }

    let mut obs_pr = ready_obs(10)?;
    obs_pr.pull_request = Observation::fresh(
        ObservedPullRequest::Present(open_pr(
            Forge::Github,
            "acme/svc",
            7,
            WorkItemEpoch::new(1)?,
            false,
            'a',
        )?),
        ts(10)?,
    );
    if reconcile(&item_a, &obs_pr, &ctx).has_external_effect() {
        violations.push("Pending StartSession dispatched despite published PR");
    }

    let mut obs_dirty = ready_obs(10)?;
    obs_dirty.checkout = Observation::fresh(
        ObservedCheckout::DirtyUnpublishedWork {
            branch: text("issue-1")?,
        },
        ts(10)?,
    );
    if reconcile(&item_a, &obs_dirty, &ctx).has_external_effect() {
        violations.push("Pending dispatched despite DirtyUnpublishedWork checkout");
    }

    let mut escalated = item_a.clone();
    escalated.escalate_to_human(
        EscalationReason::PolicyRequired {
            detail: text("approval needed")?,
        },
        EscalationQuestion::Custom(text("Approve?")?),
        ts(5)?,
    );
    if reconcile(&escalated, &ready_obs(10)?, &ctx).has_external_effect() {
        violations.push("Pending dispatched despite AwaitingHuman escalation");
    }

    let ready = ready_obs(10)?;
    let outcomes = reconcile_batch(
        &[
            BatchWorkItem {
                lifecycle: &item_a,
                observations: Ok(&ready),
            },
            BatchWorkItem {
                lifecycle: &item_b,
                observations: Ok(&ready),
            },
        ],
        &BatchBudget {
            active_limit: 1,
            new_starts_per_pass: 1,
            now: ts(10)?,
            completion_confirm_secs: 300,
        },
    );
    let starts = outcomes
        .iter()
        .filter(|outcome| {
            matches!(
                outcome,
                WorkItemOutcome::Reconciled { command, .. } if command.consumes_start_budget()
            )
        })
        .count();
    if starts > 1 {
        violations.push("Pending StartSession batch exceeded BatchBudget");
    }

    assert!(violations.is_empty(), "reconcile defects: {violations:?}");
    Ok(())
}

#[test]
#[ignore = "real defect in lifecycle::reconcile: CompletionConfirmed ignores mismatched live terminal/seq"]
fn counterexample_completion_confirmed_cleans_up_on_mismatched_live_session()
-> Result<(), Box<dyn Error>> {
    let id = work_item(Forge::Github, "acme/svc", "308", 1)?;
    let mut item = WorkItemLifecycle::new(id.clone());
    let pr = PublishedPullRequest::for_work_item(&id, PullRequestNumber::new(11)?, sha('a')?, None);
    item.set_pull_request(PullRequestLifecycle::Open {
        pr,
        is_draft: false,
    })?;
    item.set_session(SessionLifecycle::CompletionConfirmed {
        terminal_id: HerdrId::parse("term-1")?,
        completion_seq: 4,
        confirmed_at: ts(10)?,
    });
    let ctx = ReconcileContext {
        now: ts(20)?,
        has_capacity: true,
        completion_confirm_secs: 300,
    };
    let mut violations = Vec::new();

    let mut obs_other_working = ready_obs(20)?;
    obs_other_working.session = Observation::fresh(
        ObservedSession::Live {
            terminal_id: HerdrId::parse("term-2")?,
            session_id: None,
            status: AgentStatus::Working,
            completion_seq: None,
        },
        ts(20)?,
    );
    if matches!(
        reconcile(&item, &obs_other_working, &ctx),
        WorkItemCommand::CleanupWorkspace { .. }
    ) {
        violations.push("CleanupWorkspace emitted while different terminal is Working");
    }

    let mut obs_missing_seq = ready_obs(20)?;
    obs_missing_seq.session = Observation::fresh(
        ObservedSession::Live {
            terminal_id: HerdrId::parse("term-1")?,
            session_id: None,
            status: AgentStatus::Idle,
            completion_seq: None,
        },
        ts(20)?,
    );
    if matches!(
        reconcile(&item, &obs_missing_seq, &ctx),
        WorkItemCommand::CleanupWorkspace { .. }
    ) {
        violations.push("CleanupWorkspace emitted when live completion_seq is None");
    }

    assert!(violations.is_empty(), "reconcile defects: {violations:?}");
    Ok(())
}
