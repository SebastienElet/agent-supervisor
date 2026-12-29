use agent_supervisor_config::WorkflowForge;
use agent_supervisor_domain::{AdapterId, RepositoryId};
use agent_supervisor_runtime::run::{
    CiInterventionAction, HerdrSource, RunPolicies, run_pass_with_planning,
};
use agent_supervisor_store::store::{DecisionStatus, RunMode, StateStore};

use super::*;
use crate::dispatch::dispatch_support::harness::dispatcher_with;

fn assert_bitbucket_ci_fix_calls(calls: &[(String, Vec<String>)]) {
    assert!(!calls.iter().any(|(program, _)| program == "gh"));
    assert!(calls.iter().any(|(program, args)| {
        program == "bkt"
            && args
                .windows(2)
                .any(|pair| pair == ["--context", "work-bkt"])
            && args.iter().any(|arg| arg.contains("/pullrequests/42"))
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "bkt" && args.iter().any(|arg| arg.ends_with("/log"))
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "herdr"
            && args.get(1).is_some_and(|sub| sub == "prompt")
            && args.iter().any(|arg| arg.contains("Work on PR"))
            && args.iter().any(|arg| arg.contains(FULL_SHA))
    }));
}

#[test]
fn bitbucket_repository_resolves_workflow_and_dispatches_ci_failed_resume_and_ci_passed()
-> TestResult {
    let root = temp_dir("bb-full")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    assert_eq!(
        dispatch.entry(&RepositoryId::parse(REPO)?).map(|e| e.forge),
        Some(WorkflowForge::Bitbucket)
    );
    assert_eq!(dispatch.bkt_context.as_deref(), Some("work-bkt"));

    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = dispatcher_with(dispatch, DispatchFixtureCommands::default());
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };

    bitbucket_pass(
        &store,
        "2026-12-16T11:00:00Z",
        "SUCCESSFUL",
        "SUCCESSFUL",
        1,
        &dispatcher,
        &policies,
    )?;
    let failed_report = bitbucket_pass(
        &store,
        "2026-12-16T11:12:00Z",
        "FAILED",
        "SUCCESSFUL",
        1,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(failed_report.sent_decisions.len(), 1);
    assert_bitbucket_ci_fix_calls(&dispatcher.commands.calls.borrow());

    bitbucket_pass(
        &store,
        "2026-12-16T11:25:00Z",
        "SUCCESSFUL",
        "SUCCESSFUL",
        1,
        &dispatcher,
        &policies,
    )?;
    let state = store.load_state()?.ok_or("state after ci_passed")?;
    assert!(
        state
            .decisions()
            .iter()
            .all(|decision| decision.kind().as_str() != "ci_passed")
    );
    assert!(state.history().iter().any(|decision| {
        decision.kind().as_str() == "ci_passed" && decision.status() == DecisionStatus::Obsolete
    }));

    dispatcher.commands.calls.borrow_mut().clear();
    "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
    let resume_report = bitbucket_pass(
        &store,
        "2026-12-16T11:40:00Z",
        "SUCCESSFUL",
        "SUCCESSFUL",
        2,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(resume_report.sent_decisions.len(), 1);
    let resumed_state = store.load_state()?.ok_or("state after resume_pr")?;
    assert_eq!(
        resumed_state
            .planning()
            .executions
            .get("pr:bitbucket:acme-corp/service#42")
            .map(|e| (e.workflow.as_str(), e.step.as_str())),
        Some(("ticket", "resume_pr"))
    );
    let prompt = dispatcher.commands.last_prompt().ok_or("resume prompt")?;
    assert!(prompt.contains("Work on PR") && prompt.contains(FULL_SHA));
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn bitbucket_infrastructure_ci_failure_requests_intervention_via_bkt_without_code_fix() -> TestResult
{
    let root = temp_dir("bb-ci-infra")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = dispatcher_with(dispatch, DispatchFixtureCommands::default());
    "503 service unavailable: runner lost"
        .clone_into(&mut dispatcher.commands.status_description.borrow_mut());
    let policies = RunPolicies {
        planning: sources.planning.clone(),
        ..RunPolicies::default()
    };

    let baseline_bb = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_snapshot("SUCCESSFUL", "SUCCESSFUL", 1, ts("2026-12-16T11:00:00Z")?)?,
    };
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &EmptyHerdr,
        &[&baseline_bb],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    let infra_failed_bb = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_snapshot("SUCCESSFUL", "FAILED", 1, ts("2026-12-16T11:12:00Z")?)?,
    };
    let report = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:12:00Z")?,
        &EmptyHerdr,
        &[&infra_failed_bb],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert!(report.sent_decisions.is_empty());
    let mut state = store.load_state()?.ok_or("state")?;
    state.set_live_adapters(std::slice::from_ref(&infra_failed_bb.result));
    let intervention = state
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "ci_intervention")
        .ok_or("expected ci_intervention decision")?
        .clone();
    assert!(
        !dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, _)| program == "gh")
    );
    assert!(dispatcher.commands.last_prompt().is_none());

    dispatcher.commands.calls.borrow_mut().clear();
    let action = dispatcher.evaluate_ci_intervention(
        &intervention,
        &state,
        &EmptyHerdr.read_snapshot()?,
        &sources.planning,
        std::slice::from_ref(&intervention),
    )?;
    assert_eq!(action, CiInterventionAction::Deliver);
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, _)| program == "bkt")
    );
    assert!(
        !dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, _)| program == "gh")
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
