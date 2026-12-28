use super::*;

#[test]
fn resolved_step_priority_orders_the_common_queue_and_caps_are_tightened() -> TestResult {
    let mut h = Harness::new(false)?;
    let workflow =
        fs::read_to_string(h.root.join("config.toml"))?.replace("priority = 60", "priority = 999");
    fs::write(
        h.root.join("config.toml"),
        format!("{workflow}\n[caps]\nactive_agents = 1\n"),
    )?;
    h.config()?.configure_policy(&mut h.policy)?;
    assert_eq!(h.policy.caps.active_agents, 1);
    h.candidate.id = "z-service".to_owned();
    let mut other = h.candidate.clone();
    other.id = "a-web".to_owned();
    other.work_id = "acme-corp/web#2".to_owned();
    other.repository = Some(agent_supervisor_domain::RepositoryId::parse(
        "acme-corp/web",
    )?);
    h.policy.repositories.insert(
        other.repository.clone().ok_or("repo")?,
        h.policy.repositories.values().next().ok_or("rule")?.clone(),
    );
    let snapshot = agent_supervisor_runtime::plan::PlanSnapshot {
        profile_routes: std::collections::BTreeMap::new(),
        unresolved_workflow_events: std::collections::BTreeMap::new(),
        non_launching_steps: std::collections::BTreeMap::new(),
        review_yield_details: std::collections::BTreeMap::new(),
        candidates: vec![other, h.candidate.clone()],
        workload: vec![],
        quota_used_percent: Some(10.0),
        default_provider_pool: None,
    };
    let result = agent_supervisor_runtime::plan::plan(
        &snapshot,
        &h.policy,
        &agent_supervisor_store::planning::PlanState::default(),
        &now()?,
    )?;
    assert_eq!(
        result
            .selected()
            .next()
            .map(|candidate| candidate.id.as_str()),
        Some("z-service")
    );
    assert_eq!(
        result
            .selected()
            .next()
            .and_then(|candidate| candidate.step_score),
        Some(999)
    );
    Ok(())
}

#[test]
fn preview_resolves_the_selected_profile_and_checks_its_own_pool() -> TestResult {
    for (pool, expected) in [
        ("local", agent_supervisor_planning::Reason::QuotaUnknown),
        ("cursor", agent_supervisor_planning::Reason::Selected),
    ] {
        let mut h = Harness::new(false)?;
        configure_profile(&mut h, "qwen3-coder", pool)?;
        let lock = h.lock()?;
        lock.save_state(&h.state)?;
        lock.release()?;
        let source = Source(h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone());
        let policies = RunPolicies {
            planning: h.policy.clone(),
            ..RunPolicies::default()
        };
        let report = agent_supervisor_runtime::run::preview_pass(
            &h.store,
            now()?,
            &Herdr,
            &[&source],
            &ProfileQuota,
            &policies,
        )?;
        assert!(report.preview);
        assert_eq!(
            report.route.as_ref().map(|route| route.agent),
            Some(agent_supervisor_process::route::Agent::Codex)
        );
        let plan = report.plan.ok_or("plan")?;
        let item = plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == WORK)
            .ok_or("candidate")?;
        assert_eq!(item.reason, expected);
        let profile = item.profile.as_ref().ok_or("resolved profile")?;
        assert_eq!(profile.definition.provider_pool, pool);
        assert_eq!(profile.origin, "global.workflow");
        assert_eq!(
            h.store
                .load_state()?
                .ok_or("state")?
                .planning()
                .executions
                .len(),
            0
        );
    }
    Ok(())
}

const NON_LAUNCH_WORK: &str = "acme-corp/alpha#2";

struct NonLaunchingSetup {
    h: Harness,
    source: Source,
    dispatcher: WorkflowDispatcher<Commands>,
    policies: RunPolicies,
}

fn two_repo_non_launching_setup(
    action: &str,
) -> Result<NonLaunchingSetup, Box<dyn std::error::Error>> {
    let mut h = Harness::new(false)?;
    let non_launch_repo = agent_supervisor_domain::RepositoryId::parse("acme-corp/alpha")?;
    fs::write(
        h.root.join("config.toml"),
        format!(
            r#"version = 1
skills = ["implement", "tdd"]
[defaults]
workflows = ["ticket"]
[workflows.ticket.steps.start]
on = ["ticket_ready", "ci_failed", "resume"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement", "tdd"]
variables = ["repo", "ticket.id", "ticket.description", "pr.head"]
next = {{pr_opened = "non_launch"}}
[workflows.ticket.steps.non_launch]
on = ["ci_passed"]
priority = 0
action = "{action}"
[contexts.work]
bots = ["work-bot"]
[contexts.work.repositories."{}"]
forge = "github"
[contexts.work.repositories."{}"]
forge = "github"
[contexts.work.repositories."acme-corp/alpha".steps.ticket.start]
on = ["ci_failed"]
[contexts.work.repositories."acme-corp/alpha".steps.ticket.non_launch]
on = ["ticket_ready"]
priority = 999
"#,
            non_launch_repo.as_str(),
            crate::dispatch::dispatch_support::REPO
        ),
    )?;
    let mut config = h.config()?;
    config.repositories.insert(
        non_launch_repo.clone(),
        agent_supervisor_runtime::run::dispatch::DispatchRepository {
            context: "work".to_owned(),
            forge: agent_supervisor_config::WorkflowForge::Github,
            bot: Some("work-bot".to_owned()),
            user: Some("work-bot".to_owned()),
            checkout: std::path::PathBuf::from("/tmp/acme-corp/alpha"),
        },
    );
    h.policy.repositories.insert(
        non_launch_repo,
        agent_supervisor_planning::RepositoryRule {
            policy: agent_supervisor_planning::RepositoryPolicy::Trusted,
            user: Some("work-bot".to_owned()),
            active_cap: None,
        },
    );
    config.configure_policy(&mut h.policy)?;
    let mut adapter_value =
        serde_json::to_value(h.state.adapter(AdapterId::Github).ok_or("adapter")?)?;
    let mut second_ticket = adapter_value.pointer("/tickets/0").ok_or("ticket")?.clone();
    *second_ticket.get_mut("id").ok_or("id")? = serde_json::json!("non-launch-item");
    *second_ticket.get_mut("key").ok_or("key")? = serde_json::json!(NON_LAUNCH_WORK);
    adapter_value
        .pointer_mut("/tickets")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("tickets")?
        .push(second_ticket);
    let source = Source(serde_json::from_value(adapter_value)?);
    let dispatcher = WorkflowDispatcher {
        config,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    Ok(NonLaunchingSetup {
        h,
        source,
        dispatcher,
        policies,
    })
}

fn assert_non_launching_preview(
    h: &Harness,
    source: &Source,
    dispatcher: &WorkflowDispatcher<Commands>,
    policies: &RunPolicies,
    expected_reason: agent_supervisor_planning::Reason,
    expected_fragment: &str,
) -> TestResult {
    let preview = agent_supervisor_runtime::run::preview_pass(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[source],
        &Quota,
        policies,
    )?;
    assert!(preview.preview);
    let plan = preview.plan.ok_or("preview plan")?;
    let first = plan.items.first().ok_or("preview first")?;
    let second = plan.items.get(1).ok_or("preview second")?;
    assert_eq!(first.candidate.work_id, NON_LAUNCH_WORK);
    assert_eq!(first.reason, expected_reason);
    assert_eq!(first.explanation, expected_fragment);
    assert!(!first.excluded());
    assert_eq!(first.provider_pool, None);
    assert_eq!(second.candidate.work_id, WORK);
    assert_eq!(second.reason, agent_supervisor_planning::Reason::Selected);
    assert_eq!(second.explanation, "READY");
    assert!(dispatcher.commands.calls.borrow().is_empty());
    assert!(
        !h.store
            .load_state()?
            .ok_or("state after preview")?
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "workflow_human")
    );
    Ok(())
}

fn run_minute(
    setup: &NonLaunchingSetup,
    minute: u8,
) -> Result<agent_supervisor_runtime::run::RunReport, RunError> {
    run_pass_with_planning(
        &setup.h.store,
        Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z")).map_err(RunError::Validation)?,
        &setup.dispatcher.commands,
        &[&setup.source],
        &Quota,
        &setup.dispatcher,
        &setup.policies,
    )
}

#[test]
fn high_priority_wait_and_human_steps_preview_and_dispatch_second_repository() -> TestResult {
    for (action, expected_reason, expected_fragment) in [
        (
            "wait",
            agent_supervisor_planning::Reason::WorkflowWait,
            "WAIT workflow step ticket.non_launch (wait)",
        ),
        (
            "human",
            agent_supervisor_planning::Reason::WorkflowHuman,
            "HUMAN workflow step ticket.non_launch (human)",
        ),
    ] {
        let setup = two_repo_non_launching_setup(action)?;
        let baseline = run_minute(&setup, 0)?.plan.ok_or("baseline plan")?;
        assert_eq!(
            baseline.items.first().map(|item| item.reason),
            Some(expected_reason)
        );
        assert_eq!(
            baseline.items.get(1).map(|item| item.reason),
            Some(agent_supervisor_planning::Reason::Selected)
        );

        assert_non_launching_preview(
            &setup.h,
            &setup.source,
            &setup.dispatcher,
            &setup.policies,
            expected_reason,
            expected_fragment,
        )?;

        let first_dispatch = run_minute(&setup, 2)?;
        let dispatch_plan = first_dispatch.plan.ok_or("dispatch plan")?;
        assert_eq!(
            dispatch_plan.items.first().map(|item| item.reason),
            Some(expected_reason)
        );
        assert_eq!(
            dispatch_plan.items.get(1).map(|item| item.reason),
            Some(agent_supervisor_planning::Reason::Selected)
        );
        assert_eq!(first_dispatch.sent_decisions.len(), 1);
        let state = setup.h.store.load_state()?.ok_or("state after first")?;
        assert!(
            state
                .planning()
                .executions
                .get(WORK)
                .is_some_and(|exec| exec.verified)
        );
        assert!(!state.planning().executions.contains_key(NON_LAUNCH_WORK));
        let expected_human_alerts = usize::from(action == "human");
        assert_eq!(
            state
                .decisions()
                .iter()
                .filter(|decision| decision.kind().as_str() == "workflow_human")
                .count(),
            expected_human_alerts
        );

        for minute in [4, 14, 32] {
            let later = run_minute(&setup, minute)?;
            assert!(later.sent_decisions.is_empty());
            let item = later
                .plan
                .ok_or("later plan")?
                .items
                .into_iter()
                .find(|item| item.candidate.work_id == NON_LAUNCH_WORK)
                .ok_or("non-launch item on later pass")?;
            assert_eq!(item.reason, expected_reason);
        }
        assert_eq!(
            setup
                .dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
                .count(),
            1
        );
        assert_eq!(
            setup
                .h
                .store
                .load_state()?
                .ok_or("final state")?
                .decisions()
                .iter()
                .filter(|decision| decision.kind().as_str() == "workflow_human")
                .count(),
            expected_human_alerts
        );
    }
    Ok(())
}

struct ProfileQuota;
impl CodexbarRunner for ProfileQuota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider == Provider::Cursor {
            return Ok(CommandOutput {
                exit_code: Some(0),
                stdout: include_str!(
                    "../../../../../../tests/fixtures/codexbar/cursor_usage_ok.json"
                )
                .to_owned(),
                stderr: String::new(),
            });
        }
        Quota.run_usage(provider)
    }
    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        if provider == Provider::Cursor {
            return Ok(CommandOutput {
                exit_code: Some(0),
                stdout: match window {
                    GuardWindow::Session => {
                        include_str!(
                            "../../../../../../tests/fixtures/codexbar/cursor_guard_session_ok.json"
                        )
                    }
                    GuardWindow::Weekly => {
                        include_str!(
                            "../../../../../../tests/fixtures/codexbar/cursor_guard_weekly_ok.json"
                        )
                    }
                }
                .to_owned(),
                stderr: String::new(),
            });
        }
        Quota.run_guard(provider, window)
    }
}
