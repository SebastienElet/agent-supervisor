use agent_supervisor_domain::{NonEmptyText, RepositoryId};
use agent_supervisor_planning::{Reason, RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::{
    command::{CommandOutput, RunnerError},
    route::{CodexbarRunner, GuardWindow, Provider},
};
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{DisabledWakeupDispatcher, RunPolicies, run_pass_with_planning},
};
use agent_supervisor_store::{
    planning::{CompletionConfirmation, Execution},
    store::{DecisionId, DecisionKind, DecisionRecord, MachineState, RunMode},
};

use super::*;

struct StaticQuota;

impl CodexbarRunner for StaticQuota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("fixture unavailable".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../../../tests/fixtures/codexbar/codex_usage_ok.json")
                .to_owned(),
            stderr: String::new(),
        })
    }

    fn run_guard(
        &self,
        _provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../../../tests/fixtures/codexbar/codex_guard_ok.json")
                .to_owned(),
            stderr: String::new(),
        })
    }
}

fn herdr_with_idle_agent(completion_seq: u64) -> Result<StaticHerdr, Box<dyn Error>> {
    Ok(StaticHerdr {
        snapshot: serde_json::from_value(json!({
            "schema_version": 1,
            "herdr_version": "0.9.5",
            "protocol": 22,
            "counters": {"workspaces":1,"tabs":1,"panes":1,"agents":1,"idle":1,"working":0,"blocked":0,"done":0,"unknown":0},
            "agents": [{
                "terminal_id": "term-1",
                "workspace_id": "w1",
                "tab_id": "tab-1",
                "pane_id": "pane-1",
                "agent": "codex",
                "status": "idle",
                "focused": false,
                "revision": 1,
                "state_change_seq": 3,
                "completion_seq": completion_seq,
                "issue_key": "acme-corp/service#1",
                "repository": REPO
            }],
            "active_issue_sessions": []
        }))?,
    })
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises unconfirmed hold, confirmed release, and newer completion_seq re-hold via run_pass"
)]
fn issue_327_live_workload_retains_repo_slot_until_confirmed_and_reholds_on_newer_seq() -> TestResult
{
    let dir = TempDir::new("issue-327-workload")?;
    let store = dir.store();
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:01:00Z")?;
    let t2 = ts("2026-12-28T10:06:00Z")?;
    let t3 = ts("2026-12-28T10:07:00Z")?;

    let adapter = github_issues_adapter(REPO, &[1, 2], t0.clone())?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    state.upsert_adapter(adapter.clone());
    let ticket1 = adapter.tickets().first().ok_or("ticket1")?;
    let dec1 = DecisionRecord::new_pending(
        DecisionId::parse("dec-issue-1")?,
        DecisionKind::parse("issue_start")?,
        vec![ticket1.event_id()],
        NonEmptyText::parse("Issue 1 start")?,
        t0.clone(),
    )?;
    state.insert_pending_decision(dec1)?;
    state.planning_mut().executions.insert(
        format!("{REPO}#1"),
        Execution {
            profile: None,
            decision_id: "dec-issue-1".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: "term-1".to_owned(),
            before_seq: 1,
            before_completion: Some(1),
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: Some(CompletionConfirmation {
                observed_at: t0,
                completion_seq: 2,
                confirmed: false,
            }),
        },
    );
    let lock = acquire_lock(&store)?;
    lock.save_state(&state)?;
    lock.release()?;

    let mut policy = PlanPolicy {
        repositories: BTreeMap::from([(
            RepositoryId::parse(REPO)?,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("work-bot".to_owned()),
                active_cap: Some(1),
            },
        )]),
        ..PlanPolicy::default()
    };
    policy.caps.active_per_repo = 1;
    policy.caps.active_agents = 2;
    policy.caps.new_starts_per_pass = 1;
    let policies = RunPolicies {
        planning: policy,
        ..RunPolicies::default()
    };
    let github = StaticGithub { result: adapter };

    let unconfirmed = run_pass_with_planning(
        &store,
        t1,
        &herdr_with_idle_agent(2)?,
        &[&github],
        &StaticQuota,
        &DisabledWakeupDispatcher,
        &policies,
    )?;
    let plan1 = unconfirmed.plan.ok_or("plan1")?;
    assert_eq!(plan1.capacity.active.used, 1);
    assert_eq!(
        plan1
            .items
            .iter()
            .find(|item| item.candidate.work_id == format!("{REPO}#2"))
            .ok_or("issue 2")?
            .reason,
        Reason::RepositoryCapacity
    );

    let lock = acquire_lock(&store)?;
    let mut loaded = lock.load_state()?.ok_or("state")?;
    if let Some(exec) = loaded
        .planning_mut()
        .executions
        .get_mut(&format!("{REPO}#1"))
        && let Some(comp) = exec.completion.as_mut()
    {
        comp.confirmed = true;
    }
    lock.save_state(&loaded)?;
    lock.release()?;

    let confirmed = run_pass_with_planning(
        &store,
        t2,
        &herdr_with_idle_agent(2)?,
        &[&github],
        &StaticQuota,
        &DisabledWakeupDispatcher,
        &policies,
    )?;
    let plan2 = confirmed.plan.ok_or("plan2")?;
    assert_eq!(plan2.capacity.active.used, 0);
    assert_eq!(
        plan2
            .items
            .iter()
            .find(|item| item.candidate.work_id == format!("{REPO}#2"))
            .ok_or("issue 2")?
            .reason,
        Reason::Selected
    );

    let newer_turn = run_pass_with_planning(
        &store,
        t3,
        &herdr_with_idle_agent(3)?,
        &[&github],
        &StaticQuota,
        &DisabledWakeupDispatcher,
        &policies,
    )?;
    let plan3 = newer_turn.plan.ok_or("plan3")?;
    assert_eq!(plan3.capacity.active.used, 1);
    assert_eq!(
        plan3
            .items
            .iter()
            .find(|item| item.candidate.work_id == format!("{REPO}#2"))
            .ok_or("issue 2")?
            .reason,
        Reason::RepositoryCapacity
    );
    Ok(())
}
