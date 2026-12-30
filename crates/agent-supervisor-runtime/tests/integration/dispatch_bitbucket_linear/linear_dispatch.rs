use agent_supervisor_domain::AdapterId;
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::{
    RunPolicies, run_pass_with_planning,
    sources::{RunSources, SourceOverrides},
};
use agent_supervisor_store::store::{RunMode, StateStore};

use super::*;
use crate::dispatch::dispatch_support::harness::dispatcher_with;

#[test]
fn linear_ticket_starts_and_resumes_through_direct_dispatch_for_bitbucket_and_github_targets()
-> TestResult {
    for (forge, origin) in [
        ("bitbucket", "git@bitbucket.org:acme-corp/service.git"),
        ("github", "git@github.com:acme-corp/service.git"),
    ] {
        let root = temp_dir(&format!("linear-{forge}"))?;
        let config_path = write_bitbucket_linear_config(&root, forge)?;
        let sources = load_sources(&config_path)?;
        let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
        assert_eq!(dispatch.linear_workspace.as_deref(), Some("work-linear"));

        let store = StateStore::new(root.join("state"), RunMode::Live);
        let dispatcher = dispatcher_with(dispatch, DispatchFixtureCommands::default());
        origin.clone_into(&mut dispatcher.commands.origin.borrow_mut());
        let policies = RunPolicies {
            planning: sources.planning,
            ..RunPolicies::default()
        };

        let baseline = linear_pass(&store, "2026-12-16T11:00:00Z", 0, &dispatcher, &policies)?;
        assert_eq!(baseline.pending_decisions.len(), 1);
        let baseline_plan = baseline.plan.ok_or("baseline plan")?;
        assert_eq!(baseline_plan.items.len(), 1);
        assert_eq!(
            baseline_plan.items.first().map(|item| item.reason),
            Some(Reason::Selected)
        );

        let started = linear_pass(&store, "2026-12-16T11:02:00Z", 0, &dispatcher, &policies)?;
        assert_eq!(started.sent_decisions.len(), 1);
        {
            let calls = dispatcher.commands.calls.borrow();
            assert!(!calls.iter().any(|(program, _)| program == "gh"));
            assert!(calls.iter().any(|(program, args)| {
                program == "linear"
                    && args
                        .windows(2)
                        .any(|pair| pair == ["--workspace", "work-linear"])
            }));
            assert!(calls.iter().any(|(program, args)| {
                program == "herdr"
                    && args.get(1).is_some_and(|sub| sub == "create")
                    && args.iter().any(|arg| arg == "ACME-42-workflow")
            }));
        }
        let start_prompt = dispatcher.commands.last_prompt().ok_or("start prompt")?;
        assert!(
            start_prompt.contains("Start ")
                && start_prompt.contains("ACME-42")
                && start_prompt.contains("Implement direct workflow dispatch for ACME-42")
        );
        let started_state = store.load_state()?.ok_or("state after linear start")?;
        assert_eq!(
            started_state
                .planning()
                .executions
                .get("ACME-42")
                .map(|e| (e.workflow.as_str(), e.step.as_str())),
            Some(("ticket", "start"))
        );

        dispatcher.commands.calls.borrow_mut().clear();
        "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
        let resumed = linear_pass(&store, "2026-12-16T11:15:00Z", 1, &dispatcher, &policies)?;
        assert_eq!(resumed.sent_decisions.len(), 1);
        let resumed_state = store.load_state()?.ok_or("state after linear resume")?;
        assert_eq!(
            resumed_state
                .planning()
                .executions
                .get("ACME-42")
                .map(|e| (e.workflow.as_str(), e.step.as_str())),
            Some(("ticket", "resume_ticket"))
        );
        let resume_prompt = dispatcher.commands.last_prompt().ok_or("resume prompt")?;
        assert!(resume_prompt.contains("Start ") && resume_prompt.contains("ACME-42"));
        let _ = fs::remove_dir_all(&root);
    }
    Ok(())
}

#[test]
fn linear_graphql_errors_fail_closed_before_herdr_launch() -> TestResult {
    let root = temp_dir("linear-error")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = dispatcher_with(dispatch, DispatchFixtureCommands::default());
    dispatcher.commands.linear_error.set(true);
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };

    linear_pass(&store, "2026-12-16T11:00:00Z", 0, &dispatcher, &policies)?;
    let report = linear_pass(&store, "2026-12-16T11:02:00Z", 0, &dispatcher, &policies)?;
    assert!(report.sent_decisions.is_empty());
    assert!(!report.partial_errors.is_empty());
    assert!(
        !dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, _)| program == "herdr")
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn cli_overrides_propagate_to_dispatch_and_unmanaged_linear_tickets_never_launch() -> TestResult {
    let root = temp_dir("overrides-and-guards")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = RunSources::load(&SourceOverrides {
        config: Some(config_path),
        bitbucket_bkt_context: Some("cli-bkt".to_owned()),
        linear_workspace: Some("cli-linear".to_owned()),
        ..SourceOverrides::default()
    })?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    assert_eq!(dispatch.bkt_context.as_deref(), Some("cli-bkt"));
    assert_eq!(dispatch.linear_workspace.as_deref(), Some("cli-linear"));

    let mut untargeted = sources.planning;
    untargeted.linear_targets.clear();
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = dispatcher_with(dispatch, DispatchFixtureCommands::default());
    let linear = StaticAdapter {
        id: AdapterId::Linear,
        result: linear_snapshot(0, ts("2026-12-16T11:00:00Z")?)?,
    };
    let policies = RunPolicies {
        planning: untargeted,
        ..RunPolicies::default()
    };
    for minute in [0, 2] {
        let report = run_pass_with_planning(
            &store,
            ts(&format!("2026-12-16T11:{minute:02}:00Z"))?,
            &EmptyHerdr,
            &[&linear],
            &Quota,
            &dispatcher,
            &policies,
        )?;
        assert!(report.sent_decisions.is_empty());
        let plan = report.plan.ok_or("plan")?;
        assert_eq!(
            plan.items.first().map(|item| item.reason),
            Some(Reason::NeedsTriage)
        );
    }
    assert!(dispatcher.commands.calls.borrow().is_empty());
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn linear_ticket_prompt_equals_substituted_template_plus_execution_context_without_hardcoded_rules()
-> TestResult {
    let root = temp_dir("linear-exact-prompt")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let state_dir = root.join("state");
    let store = StateStore::new(&state_dir, RunMode::Live);
    let dispatcher = dispatcher_with(dispatch, DispatchFixtureCommands::default());
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };

    linear_pass(&store, "2026-12-16T11:00:00Z", 0, &dispatcher, &policies)?;
    let started = linear_pass(&store, "2026-12-16T11:02:00Z", 0, &dispatcher, &policies)?;
    assert_eq!(started.sent_decisions.len(), 1);
    let start_id = started.sent_decisions.first().ok_or("start decision id")?;
    let start_prompt = dispatcher
        .commands
        .last_prompt()
        .ok_or("Linear start prompt")?;

    dispatcher.commands.calls.borrow_mut().clear();
    "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
    let resumed = linear_pass(&store, "2026-12-16T11:15:00Z", 1, &dispatcher, &policies)?;
    assert_eq!(resumed.sent_decisions.len(), 1);
    let resume_id = resumed.sent_decisions.first().ok_or("resume decision id")?;
    assert_ne!(start_id, resume_id);
    let resume_prompt = dispatcher
        .commands
        .last_prompt()
        .ok_or("Linear resume prompt")?;

    let state_str = state_dir.to_str().ok_or("utf8 state dir")?;
    let expected_for = |decision_id: &DecisionId| {
        format!(
            concat!(
                "Start \n```text\nACME-42\n```\n in \n```text\nacme-corp/service\n```\n",
                ": \n```text\nShip Bitbucket and Linear dispatch\n```\n",
                " | \n```text\nImplement direct workflow dispatch for ACME-42\n```\n",
                " | \n```text\nhttps://linear.app/acme/issue/ACME-42\n```\n",
                "\nSupervisor execution context:\n",
                "- Decision ID:\n```text\n{decision}\n```\n",
                "- State directory:\n```text\n{state}\n```\n",
                "- Record operator question (stdin):\n```sh\n",
                "agent-supervisor events question --decision '{decision}' --state-dir '{state}'\n",
                "```\n",
                "- Reserve Linear status update:\n```sh\n",
                "agent-supervisor events reserve-linear-update --decision '{decision}' --state-dir '{state}'\n",
                "```\n",
            ),
            decision = decision_id.as_str(),
            state = state_str,
        )
    };
    assert_eq!(start_prompt, expected_for(start_id));
    assert_eq!(resume_prompt, expected_for(resume_id));

    let _ = fs::remove_dir_all(&root);
    Ok(())
}
