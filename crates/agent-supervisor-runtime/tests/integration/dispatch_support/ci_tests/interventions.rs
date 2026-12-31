use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_runtime::run::dispatch::Execution;

use super::*;

fn configure_intervention_mode(
    h: &mut Harness,
    dispatcher: &WorkflowDispatcher<Commands>,
    mode: &str,
) -> TestResult {
    match mode {
        "no_local_ci_failed_agent_step" => {
            let body = fs::read_to_string(h.root.join("config.toml"))?.replace(
                "action = \"agent\"\nprompt = \"prompts/fix_ci.md\"",
                "action = \"human\"",
            );
            fs::write(h.root.join("config.toml"), body)?;
        }
        "max_visits_reached" => {
            let body = fs::read_to_string(h.root.join("config.toml"))?.replace(
                "[workflows.ticket.steps.fix_ci]",
                "[workflows.ticket.steps.fix_ci]\nmax_visits = 1",
            );
            fs::write(h.root.join("config.toml"), body)?;
        }
        "observe_only_repo" => {
            for rule in h.policy.repositories.values_mut() {
                rule.policy = RepositoryPolicy::Observe;
            }
        }
        _ => {}
    }
    h.config()?.configure_policy(&mut h.policy)?;
    match mode {
        "infrastructure_outage"
        | "local_fix_with_active_execution"
        | "pending_local_ci_failure_same_pr" => {
            "503 service unavailable".clone_into(&mut dispatcher.commands.evidence.borrow_mut());
        }
        "unknown_failure" => {
            "unknown failure".clone_into(&mut dispatcher.commands.evidence.borrow_mut());
        }
        _ => {}
    }
    if mode == "local_fix_with_active_execution" {
        "working".clone_into(&mut dispatcher.commands.status.borrow_mut());
    }
    Ok(())
}

fn apply_intervention_state(
    state: &mut MachineState,
    mode: &str,
    events: Vec<EventId>,
) -> TestResult {
    match mode {
        "pending_local_ci_failure_same_pr" => {
            state.insert_pending_decision(DecisionRecord::new_pending(
                DecisionId::parse("ci-fail-local")?,
                DecisionKind::parse("ci_failure")?,
                events,
                NonEmptyText::parse("Pending local CI fix")?,
                now()?,
            )?)?;
        }
        "retry_limit_reached" => {
            state
                .planning_mut()
                .ci_attempts
                .insert("github:acme-corp/service#7".to_owned(), 2);
        }
        "max_visits_reached" => {
            state
                .planning_mut()
                .step_visits
                .insert("pr:github:acme-corp/service#7:ticket:fix_ci".to_owned(), 1);
        }
        "local_fix_with_active_execution" => {
            state.planning_mut().executions.insert(
                "pr:github:acme-corp/service#7".to_owned(),
                Execution {
                    profile: None,
                    decision_id: "ci-fix-running".to_owned(),
                    workflow: "ticket".to_owned(),
                    step: "fix_ci".to_owned(),
                    terminal_id: "term-1".to_owned(),
                    runtime: agent_supervisor_domain::HerdrRuntime::Tui,
                    before_seq: 0,
                    before_completion: None,
                    submitted: true,
                    verified: true,
                    expects_pr: false,
                    completion: None,
                },
            );
        }
        _ => {}
    }
    Ok(())
}

#[test]
fn pending_ci_intervention_without_an_agent_question_never_wakes() -> TestResult {
    for (mode, expect_webhook) in [
        ("local_code_fix_available", false),
        ("local_fix_with_active_execution", false),
        ("pending_local_ci_failure_same_pr", false),
        ("infrastructure_outage", false),
        ("unknown_failure", false),
        ("retry_limit_reached", false),
        ("max_visits_reached", false),
        ("no_local_ci_failed_agent_step", false),
        ("observe_only_repo", false),
    ] {
        let mut h = Harness::new(true)?;
        configure_fix_ci_workflow(&h.root)?;
        let (dispatcher, notifications) = recording_dispatcher(&h)?;
        configure_intervention_mode(&mut h, &dispatcher, mode)?;
        let initial_adapter = initial_github_adapter(&h)?;
        let initial_events = h
            .batch
            .decisions
            .first()
            .ok_or("decision")?
            .event_ids()
            .to_vec();
        let source = StaticAdapter(pr_adapter_with_head(
            &initial_adapter,
            SHA,
            "10",
            "completed",
            Some("failure"),
        )?);
        run_pass_at(&h, now()?, &dispatcher.commands, &[&source], &dispatcher)?;
        insert_pending_intervention(
            &h,
            "ci-int-check",
            initial_events.clone(),
            "CI intervention check",
            |state| apply_intervention_state(state, mode, initial_events),
        )?;
        run_pass_at(
            &h,
            minute_ts(14, 2)?,
            &dispatcher.commands,
            &[&source],
            &dispatcher,
        )?;
        assert_eq!(
            !notifications.borrow().is_empty(),
            expect_webhook,
            "{mode}: unexpected webhook delivery state"
        );
    }
    Ok(())
}
