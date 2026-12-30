use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_store::store::DecisionStatus;
use serde_json::{Value, json};

use super::*;

fn snapshot_json(workspaces: &Value, panes: &Value, agents: &Value) -> Value {
    json!({
        "result": {
            "snapshot": {
                "workspaces": workspaces,
                "panes": panes,
                "agents": agents,
            }
        }
    })
}

fn configure_unverifiable_mode(commands: &Commands, mode: &str) {
    let head_a = SHA;
    let head_b = "b".repeat(40);
    let checkout = "/tmp/worktrees/service/issue-1-workflow";
    let ok_ws = json!([{"workspace_id": "w1", "worktree": {"checkout_path": checkout}}]);
    let ok_panes = json!([{"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-1"}]);
    let ok_agents = json!([{"terminal_id": "term-1", "pane_id": "pane-1", "agent": "codex", "agent_status": "idle", "state_change_seq": 1, "completion_seq": null}]);
    let ok_snapshot = snapshot_json(&ok_ws, &ok_panes, &ok_agents);
    let queue_final_snapshot = |final_response: Result<Value, String>| {
        commands.snapshot_responses.borrow_mut().extend([
            Ok(ok_snapshot.clone()),
            Ok(ok_snapshot.clone()),
            final_response,
        ]);
    };
    match mode {
        "git_error" => {
            *commands.local_head.borrow_mut() = Err("fatal: not a git repository".to_owned());
        }
        "invalid_sha" => *commands.local_head.borrow_mut() = Ok("abc1234".to_owned()),
        "empty_sha" => *commands.local_head.borrow_mut() = Ok(String::new()),
        "snapshot_error" => queue_final_snapshot(Err("herdr snapshot timed out".to_owned())),
        "missing_checkout_path" => queue_final_snapshot(Ok(snapshot_json(
            &json!([{"workspace_id": "w1"}]),
            &ok_panes,
            &ok_agents,
        ))),
        "relative_checkout_path" => queue_final_snapshot(Ok(snapshot_json(
            &json!([{"workspace_id": "w1", "worktree": {"checkout_path": "relative/checkout"}}]),
            &ok_panes,
            &ok_agents,
        ))),
        "ambiguous_pane" => queue_final_snapshot(Ok(snapshot_json(
            &ok_ws,
            &json!([
                {"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-1"},
                {"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-1"}
            ]),
            &ok_agents,
        ))),
        "mismatched_pane_id" => queue_final_snapshot(Ok(snapshot_json(
            &ok_ws,
            &json!([{"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-2"}]),
            &json!([{"terminal_id": "term-1", "pane_id": "pane-2", "agent": "codex", "agent_status": "idle", "state_change_seq": 1, "completion_seq": null}]),
        ))),
        "terminal_became_working" => queue_final_snapshot(Ok(snapshot_json(
            &ok_ws,
            &ok_panes,
            &json!([{"terminal_id": "term-1", "pane_id": "pane-1", "agent": "codex", "agent_status": "working", "state_change_seq": 2, "completion_seq": null}]),
        ))),
        "detached_head" => {
            commands
                .branch_responses
                .borrow_mut()
                .extend(["issue-1-workflow".to_owned(), String::new()]);
        }
        "wrong_branch" => {
            commands
                .branch_responses
                .borrow_mut()
                .extend(["issue-1-workflow".to_owned(), "main".to_owned()]);
        }
        "wrong_origin" => {
            commands.origin_responses.borrow_mut().extend([
                "git@github.com:acme-corp/service.git".to_owned(),
                "git@github.com:acme-corp/service.git".to_owned(),
                "git@github.com:acme-corp/other.git".to_owned(),
            ]);
        }
        _ => {
            commands.pr_head_responses.borrow_mut().extend([
                head_a.to_owned(),
                head_a.to_owned(),
                head_b,
            ]);
        }
    }
}

#[test]
fn unverifiable_terminal_checkout_or_late_remote_change_defers_or_rejects_reused_ci_fix()
-> TestResult {
    for mode in [
        "git_error",
        "invalid_sha",
        "empty_sha",
        "snapshot_error",
        "missing_checkout_path",
        "relative_checkout_path",
        "ambiguous_pane",
        "mismatched_pane_id",
        "terminal_became_working",
        "detached_head",
        "wrong_branch",
        "wrong_origin",
        "late_remote_head_changed",
    ] {
        let mut h = Harness::new(true)?;
        let dispatcher = h.dispatcher()?;
        *dispatcher.commands.checkout_path.borrow_mut() =
            Some("/tmp/worktrees/service/issue-1-workflow".to_owned());
        configure_unverifiable_mode(&dispatcher.commands, mode);
        let lock = h.lock()?;
        let mut diagnostics = Vec::new();
        let (outcome, _) = dispatcher.dispatch_planned_with_diagnostics(
            &lock,
            &mut h.state,
            &h.batch,
            std::slice::from_ref(&h.candidate),
            &h.policy,
            &mut diagnostics,
        )?;
        assert_eq!(outcome, WakeupOutcome::Skipped, "{mode}");
        if mode == "late_remote_head_changed" {
            assert!(
                diagnostics.iter().any(|err| {
                    err.code().map(agent_supervisor_domain::ErrorCode::as_str)
                        == Some(agent_supervisor_domain::PR_HEAD_CHANGED_CODE)
                }),
                "{mode}: expected pr_head_changed diagnostic"
            );
        }
        assert!(h.state.planning().ci_attempts.is_empty(), "{mode}");
        assert!(h.state.planning().ci_failures.is_empty(), "{mode}");
        assert_eq!(dispatcher.commands.prompt_count(), 0, "{mode}");
    }
    Ok(())
}

#[test]
fn already_open_session_with_mismatched_local_head_parks_without_consuming_ci_attempt() -> TestResult
{
    let mut h = Harness::new(true)?;
    configure_fix_ci_workflow(&h.root)?;
    h.config()?.configure_policy(&mut h.policy)?;
    let dispatcher = h.dispatcher()?;
    *dispatcher.commands.checkout_path.borrow_mut() =
        Some("/tmp/worktrees/service/issue-1-workflow".to_owned());
    *dispatcher.commands.local_head.borrow_mut() = Ok("b".repeat(40));
    let initial_adapter = initial_github_adapter(&h)?;
    run_in_progress_baseline(&h, &initial_adapter, &dispatcher)?;
    let (parked, failing) = run_ci_failure_pass(&h, &initial_adapter, &dispatcher, 2)?;
    let parked = parked?;
    assert_eq!(parked.counters.wakeups, 0);
    assert!(parked.sent_decisions.is_empty() && parked.pending_decisions.is_empty());
    assert_eq!(dispatcher.commands.prompt_count(), 0);
    let state_after_park = h.store.load_state()?.ok_or("state")?;
    assert!(state_after_park.planning().ci_attempts.is_empty());
    assert!(state_after_park.planning().ci_failures.is_empty());
    let decision = state_after_park
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "ci_failure")
        .ok_or("parked ci_failure decision")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    let reason = decision
        .transitions()
        .last()
        .and_then(|transition| transition.reason())
        .map(NonEmptyText::as_str)
        .ok_or("park reason")?;
    assert!(reason.contains("unaligned PR checkout"), "{reason}");

    let next_pass = run_pass_at(
        &h,
        minute_ts(14, 4)?,
        &dispatcher.commands,
        &[&failing],
        &dispatcher,
    )?;
    assert!(next_pass.sent_decisions.is_empty() && next_pass.pending_decisions.is_empty());
    assert_eq!(dispatcher.commands.prompt_count(), 0);
    Ok(())
}
