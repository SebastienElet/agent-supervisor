use std::error::Error;

use agent_supervisor_domain::{
    EventId, ExternalId, HerdrId, NonEmptyText, RepositoryId, SchedulingMetadata, Ticket,
    TicketInput, TicketKey, TicketState, Tracker,
};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule, wakeup::WakeupPolicy};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{
        BlockedConfig, BlockedScope, KIND_DECLARED_BLOCKED, KIND_FINISHED_WITHOUT_PR,
        RunPassOptions,
    },
};
use agent_supervisor_store::{
    planning::{CompletionConfirmation, Execution},
    store::{
        DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, MachineState,
        RunLockAcquisition, StateStore,
    },
};

use crate::runtime_support::ts;

pub(super) fn open_issue(id: &str, key: &str, title: &str) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse(id)?,
        key: TicketKey::parse(key)?,
        title: NonEmptyText::parse(title)?,
        state: TicketState::parse("open")?,
        updated_at: ts("2026-12-20T10:00:00Z")?,
        coordinator: None,
        has_open_pull_request: false,
        scheduling: SchedulingMetadata {
            author: Some("acme-user".to_owned()),
            assignees: vec!["acme-user".to_owned()],
            complete: true,
            ..SchedulingMetadata::default()
        },
        comments: Vec::new(),
    })?)
}

pub(super) fn trusted_policy() -> Result<PlanPolicy, Box<dyn Error>> {
    let mut policy = PlanPolicy::default();
    policy.repositories.insert(
        RepositoryId::parse("acme-corp/service")?,
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("acme-user".to_owned()),
            active_cap: None,
        },
    );
    Ok(policy)
}

pub(super) fn pass_options<'a>(
    policy: &'a PlanPolicy,
    wakeup_policy: &'a WakeupPolicy,
    scope: &'a BlockedScope,
) -> RunPassOptions<'a> {
    RunPassOptions {
        planning: policy,
        cleanup: None,
        self_update: None,
        policy: wakeup_policy,
        blocked_config: BlockedConfig::default(),
        blocked_scope: Some(scope),
        budget_policy: None,
    }
}

pub(super) fn seed_active_w2_work(
    store: &StateStore,
    issue_22: &Ticket,
) -> Result<(DecisionId, DecisionId), Box<dyn Error>> {
    let mut state: MachineState = store.load_state()?.ok_or("baseline state")?;
    let blocked_id = DecisionId::parse("blocked-term-0002")?;
    let finished_id = DecisionId::parse("finished_without_pr-00000000000000000000000000000001")?;
    let origin_id = DecisionId::parse("origin-issue-22")?;
    let t0 = ts("2026-12-20T10:00:00Z")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        origin_id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![issue_22.event_id()],
        NonEmptyText::parse("Bound issue 22")?,
        t0.clone(),
    )?)?;
    state.mark_decision_sent_via(&origin_id, t0.clone(), DeliveryChannel::Direct)?;
    state.planning_mut().executions.insert(
        "acme-corp/service#22".to_owned(),
        Execution {
            decision_id: origin_id.to_string(),
            workflow: "default".to_owned(),
            step: "implement".to_owned(),
            terminal_id: "term_0002".to_owned(),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 1,
            before_completion: Some(10),
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: Some(CompletionConfirmation {
                observed_at: t0.clone(),
                completion_seq: 20,
                confirmed: true,
            }),
            profile: None,
        },
    );
    state.insert_pending_decision(DecisionRecord::new_pending(
        blocked_id.clone(),
        DecisionKind::parse(KIND_DECLARED_BLOCKED)?,
        vec![EventId::Herdr {
            terminal_id: HerdrId::parse("term_0002")?,
            status: AgentStatus::Blocked,
            state_change_seq: 20,
        }],
        NonEmptyText::parse("Herdr agent blocked")?,
        t0.clone(),
    )?)?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        finished_id.clone(),
        DecisionKind::parse(KIND_FINISHED_WITHOUT_PR)?,
        vec![issue_22.event_id()],
        NonEmptyText::parse("Agent finished without PR")?,
        t0,
    )?)?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock unexpectedly busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;
    Ok((blocked_id, finished_id))
}
