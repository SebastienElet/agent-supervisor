use super::*;

#[test]
fn resolved_step_priority_orders_the_common_queue_and_caps_are_tightened() -> TestResult {
    let mut h = Harness::new(false)?;
    let workflow = fs::read_to_string(h.root.join("workflows.toml"))?
        .replace("priority = 60", "priority = 999");
    fs::write(
        h.root.join("workflows.toml"),
        format!("{workflow}\n[global.caps]\nactive_agents = 1\n"),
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
        candidates: vec![other, h.candidate.clone()],
        workload: vec![],
        quota_used_percent: Some(10.0),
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
        h.state.planning_mut().reservations.clear();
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

struct ProfileQuota;
impl CodexbarRunner for ProfileQuota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider == Provider::Cursor {
            return Ok(CommandOutput {
                exit_code: Some(0),
                stdout: include_str!("../../fixtures/codexbar/cursor_usage_ok.json").to_owned(),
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
                        include_str!("../../fixtures/codexbar/cursor_guard_session_ok.json")
                    }
                    GuardWindow::Weekly => {
                        include_str!("../../fixtures/codexbar/cursor_guard_weekly_ok.json")
                    }
                }
                .to_owned(),
                stderr: String::new(),
            });
        }
        Quota.run_guard(provider, window)
    }
}

#[test]
fn undeclared_resume_excludes_review_comment_and_dispatches_next_candidate() -> TestResult {
    let mut h = Harness::new(true)?;
    let path = h.root.join("workflows.toml");
    let workflow = fs::read_to_string(&path)?.replace(", \"resume\"", "");
    fs::write(&path, workflow)?;
    let config = h.config()?;
    config.configure_policy(&mut h.policy)?;
    let dispatcher = WorkflowDispatcher {
        config,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let adapter = h.state.adapter(AdapterId::Github).ok_or("adapter")?;
    run_pass_with_planning(
        &h.store,
        now()?,
        &Herdr,
        &[&Source(adapter.clone())],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let at = Timestamp::parse("2026-12-15T14:02:00Z")?;
    let mut updated = serde_json::to_value(adapter)?;
    *updated
        .pointer_mut("/pull_requests/0/reviews")
        .ok_or("reviews")? = serde_json::json!([
        {"id":"review-1","author":"reviewer","decision":"commented","submitted_at":at}
    ]);
    let report = run_pass_with_planning(
        &h.store,
        at.clone(),
        &Herdr,
        &[&Source(serde_json::from_value(updated)?)],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let state = h.store.load_state()?.ok_or("state")?;
    let comment = state
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "pr_comment")
        .ok_or("review comment decision")?;
    assert_eq!(comment.status(), DecisionStatus::Pending);
    let plan = report.plan.ok_or("plan")?;
    let excluded = plan
        .items
        .iter()
        .find(|item| item.candidate.id == comment.id().as_str())
        .ok_or("review comment candidate")?;
    assert_eq!(
        excluded.reason,
        agent_supervisor_planning::Reason::UnresolvedWorkflowStep
    );
    assert!(excluded.excluded());
    assert!(excluded.explanation.contains("resume"));
    assert_eq!(plan.items.first(), Some(excluded));
    let selected = plan.selected().next().ok_or("next eligible candidate")?;
    assert_eq!(selected.work_id, WORK);
    assert_eq!(report.sent_decisions.len(), 1);
    assert_eq!(
        report
            .sent_decisions
            .first()
            .map(agent_supervisor_store::store::DecisionId::as_str),
        Some(selected.id.as_str())
    );
    let top = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "top",
            "--snapshot",
            "--view",
            "queue",
            "--at",
            at.as_str(),
            "--state-dir",
        ])
        .arg(h.root.join("state"))
        .output()?;
    assert!(
        top.status.success(),
        "{}",
        String::from_utf8_lossy(&top.stderr)
    );
    assert!(String::from_utf8(top.stdout)?.contains(&excluded.explanation));
    Ok(())
}
