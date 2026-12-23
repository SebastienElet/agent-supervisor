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
                stdout: include_str!("../../../../../tests/fixtures/codexbar/cursor_usage_ok.json")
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
                            "../../../../../tests/fixtures/codexbar/cursor_guard_session_ok.json"
                        )
                    }
                    GuardWindow::Weekly => {
                        include_str!(
                            "../../../../../tests/fixtures/codexbar/cursor_guard_weekly_ok.json"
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
