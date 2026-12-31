use std::collections::BTreeSet;

use agent_supervisor_collect::bitbucket::{BitbucketConfig, digest_bitbucket};
use agent_supervisor_domain::{ActorId, RepositoryId};
use agent_supervisor_runtime::run::{WakeupBatch, WakeupOutcome};
use agent_supervisor_store::{
    planning::Execution,
    store::{MachineState, RunMode, StateStore},
};
use serde_json::{Value, json};

use super::*;
use crate::dispatch::dispatch_support::harness::{dispatcher_with, quota_route};

#[test]
fn bitbucket_review_requested_pr_opened_transition_and_origin_guard_work() -> TestResult {
    let root = temp_dir("bb-review-and-guard")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-16T11:00:00Z")?);
    state.upsert_adapter(bitbucket_review_snapshot(
        "FAILED",
        "SUCCESSFUL",
        1,
        ts("2026-12-16T11:00:00Z")?,
    )?);

    let (review_decision, review_candidate) = review_pr_fixture()?;
    state.insert_pending_decision(review_decision.clone())?;
    state.planning_mut().executions.insert(
        review_candidate.work_id.clone(),
        Execution {
            profile: None,
            decision_id: "prior-start".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: "term-1".to_owned(),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: None,
        },
    );
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-16T11:00:00Z")?,
        route: quota_route(),
        decisions: vec![review_decision],
    };

    let bad_origin = dispatcher_with(dispatch.clone(), DispatchFixtureCommands::default());
    "git@github.com:acme-corp/service.git".clone_into(&mut bad_origin.commands.origin.borrow_mut());
    let lock = acquire_lock(&store)?;
    let err = bad_origin
        .dispatch_planned(
            &lock,
            &mut state.clone(),
            &batch,
            std::slice::from_ref(&review_candidate),
            &sources.planning,
        )
        .err()
        .ok_or("expected origin mismatch error")?;
    assert!(err.to_string().contains("trusted checkout origin"), "{err}");

    let dispatcher = dispatcher_with(dispatch, DispatchFixtureCommands::default());
    dispatcher.commands.exists.set(true);
    dispatcher.commands.has_agent.set(true);
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        std::slice::from_ref(&review_candidate),
        &sources.planning,
    )?;
    assert_eq!(outcome, WakeupOutcome::Sent);
    assert_eq!(
        state
            .planning()
            .executions
            .get(&review_candidate.work_id)
            .map(|e| (e.workflow.as_str(), e.step.as_str())),
        Some(("ticket", "review_pr"))
    );
    let prompt = dispatcher.commands.last_prompt().ok_or("review prompt")?;
    assert!(prompt.contains("Work on PR") && prompt.contains(FULL_SHA));
    lock.release()?;
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn bitbucket_reads_pending_reviewers_for_the_selected_account() -> TestResult {
    let mut responses = bitbucket_responses_json("SUCCESSFUL", "SUCCESSFUL", 0);
    let replies = responses.as_object_mut().ok_or("Bitbucket replies")?;
    replies.insert("/user".to_owned(), json!({"uuid": "{reader}"}));
    let listing = format!("/repositories/{REPO}/pullrequests?state=OPEN&pagelen=50");
    let mut expanded = replies.remove(&listing).ok_or("PR listing")?;
    let pr = expanded
        .pointer_mut("/values/0")
        .and_then(Value::as_object_mut)
        .ok_or("listed PR")?;
    pr.insert(
        "reviewers".to_owned(),
        json!([{"uuid": "{reader}"}, {"uuid": "{completed}"}]),
    );
    pr.insert(
        "participants".to_owned(),
        json!([{"user": {"uuid": "{completed}"}, "state": "approved"}]),
    );
    replies.insert(
        format!("{listing}&fields=%2Bvalues.reviewers%2C%2Bvalues.participants"),
        expanded,
    );
    let repository = RepositoryId::parse(REPO)?;
    let config = BitbucketConfig::cloud_sources(vec![repository.clone()], false)?
        .with_review_repositories(BTreeSet::from([repository]));
    let result = digest_bitbucket(
        &config,
        None,
        ts("2026-12-16T11:00:00Z")?,
        &StubBktTransport(responses),
    )?;
    assert!(result.partial_errors().is_empty());
    let pr = result.pull_requests().first().ok_or("PR")?;
    assert_eq!(pr.review_viewer().map(ActorId::as_str), Some("{reader}"));
    let [reviewer] = pr.requested_reviewers().ok_or("reviewers")? else {
        return Err("expected one outstanding reviewer".into());
    };
    assert_eq!(reviewer.as_str(), "{reader}");
    Ok(())
}

#[test]
fn pull_request_review_prompt_equals_substituted_template_without_hardcoded_rules() -> TestResult {
    let root = temp_dir("pr-review-exact-prompt")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-16T11:00:00Z")?);
    state.upsert_adapter(bitbucket_review_snapshot(
        "SUCCESSFUL",
        "SUCCESSFUL",
        1,
        ts("2026-12-16T11:00:00Z")?,
    )?);
    let (review_decision, review_candidate) = review_pr_fixture()?;
    state.insert_pending_decision(review_decision.clone())?;
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-16T11:00:00Z")?,
        route: quota_route(),
        decisions: vec![review_decision],
    };
    let dispatcher = dispatcher_with(dispatch, DispatchFixtureCommands::default());
    dispatcher.commands.exists.set(true);
    dispatcher.commands.has_agent.set(true);
    let lock = acquire_lock(&store)?;
    dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        std::slice::from_ref(&review_candidate),
        &sources.planning,
    )?;
    lock.release()?;

    let prompt = dispatcher
        .commands
        .last_prompt()
        .ok_or("PR review prompt")?;
    let state_str = root.join("state");
    let state_str = state_str.to_str().ok_or("utf8 state dir")?;
    let expected = format!(
        concat!(
            "Work on PR \n```text\n42\n```\n in \n```text\n{repo}\n```\n: \n```text\nFix billing pipeline\n```\n (\n```text\n{sha}\n```\n) \n```text\nhttps://bitbucket.org/acme-corp/service/pull-requests/42\n```\n",
            "\nSupervisor execution context:\n",
            "- Decision ID:\n```text\n{decision}\n```\n",
            "- State directory:\n```text\n{state}\n```\n",
            "- Record operator question (stdin):\n```sh\n",
            "agent-supervisor events question --decision '{decision}' --state-dir '{state}'\n",
            "```\n",
        ),
        repo = REPO,
        sha = FULL_SHA,
        decision = review_candidate.id,
        state = state_str,
    );
    assert_eq!(prompt, expected);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
