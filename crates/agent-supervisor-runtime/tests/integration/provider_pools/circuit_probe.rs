use std::error::Error;

use agent_supervisor_domain::{AgentStatus, CircuitStatus, Priority, RepositoryId, Timestamp};
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::{plan::PlanPolicy, run::DisabledWakeupDispatcher};
use agent_supervisor_store::{
    planning::Execution,
    store::{RunLockAcquisition, StateStore},
};

use crate::runtime_support::{adapter::RecordingDispatcher, herdr::empty_herdr};

use super::{herdr_with_agents, make_adapter, make_agent, make_ticket, run_pool_pass};

fn attach_qwen_execution(
    store: &StateStore,
    policy: &PlanPolicy,
    work_id: &str,
    terminal_id: &str,
) -> Result<(), Box<dyn Error>> {
    let qwen_profile = policy
        .workflow_resolutions
        .get(&RepositoryId::parse("acme/qwen-repo")?)
        .and_then(|res| res.profile("ticket", "start"))
        .ok_or("qwen profile")?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    state.planning_mut().profiled_work.insert(work_id.into());
    state.planning_mut().executions.insert(
        work_id.into(),
        Execution {
            profile: Some(qwen_profile),
            decision_id: "exec-qwen-99".into(),
            workflow: "ticket".into(),
            step: "start".into(),
            terminal_id: terminal_id.into(),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 1,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: false,
            completion: None,
        },
    );
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

pub(super) fn verify_failed_probe_reopens(
    restarted: &StateStore,
    policy: &PlanPolicy,
) -> Result<(), Box<dyn Error>> {
    attach_qwen_execution(restarted, policy, "acme/qwen-repo#1", "term-probe-lost")?;
    let reopened = run_pool_pass(
        restarted,
        "2026-12-15T14:07:00Z",
        &empty_herdr()?,
        &make_adapter(
            "2026-12-15T14:07:00Z",
            vec![make_ticket(
                "acme/oss-repo",
                2,
                "2026-12-15T13:55:00Z",
                Priority::P2,
            )?],
        )?,
        policy,
        &DisabledWakeupDispatcher,
    )?;
    let open_again = restarted
        .load_state()?
        .ok_or("reopened state")?
        .planning()
        .provider_circuits
        .get("local")
        .cloned()
        .ok_or("reopened circuit")?;
    assert_eq!(open_again.status, CircuitStatus::Open);
    assert_eq!(
        open_again.cooldown_until.as_ref().map(Timestamp::as_str),
        Some("2026-12-15T14:12:00Z")
    );
    assert!(reopened.plan.ok_or("reopened plan")?.items.iter().any(|i| {
        i.candidate.work_id == "acme/oss-repo#2"
            && i.reason == Reason::ProviderOutage
            && i.next_retry_at.as_ref().map(Timestamp::as_str) == Some("2026-12-15T14:12:00Z")
    }));
    Ok(())
}

pub(super) fn verify_second_probe_recovers(
    restarted: &StateStore,
    policy: &PlanPolicy,
) -> Result<(), Box<dyn Error>> {
    let probe2 = RecordingDispatcher::accepting().without_planned_webhook();
    run_pool_pass(
        restarted,
        "2026-12-15T14:12:00Z",
        &empty_herdr()?,
        &make_adapter(
            "2026-12-15T14:12:00Z",
            vec![make_ticket(
                "acme/oss-repo",
                2,
                "2026-12-15T13:55:00Z",
                Priority::P2,
            )?],
        )?,
        policy,
        &probe2,
    )?;
    assert_eq!(probe2.sent_ids().len(), 1);

    let done_probe = herdr_with_agents(vec![make_agent(
        "term-oss-probe",
        "claude",
        AgentStatus::Done,
        "acme/oss-repo#2",
        "acme/oss-repo",
    )?])?;
    let recovered = run_pool_pass(
        restarted,
        "2026-12-15T14:13:00Z",
        &done_probe,
        &make_adapter(
            "2026-12-15T14:13:00Z",
            vec![make_ticket(
                "acme/oss-repo",
                5,
                "2026-12-15T14:12:30Z",
                Priority::P2,
            )?],
        )?,
        policy,
        &DisabledWakeupDispatcher,
    )?;
    assert!(
        !restarted
            .load_state()?
            .ok_or("recovered state")?
            .planning()
            .provider_circuits
            .contains_key("local")
    );
    assert!(
        recovered
            .plan
            .ok_or("recovered plan")?
            .items
            .iter()
            .any(|i| { i.candidate.work_id == "acme/oss-repo#5" && i.reason == Reason::Selected })
    );
    Ok(())
}
