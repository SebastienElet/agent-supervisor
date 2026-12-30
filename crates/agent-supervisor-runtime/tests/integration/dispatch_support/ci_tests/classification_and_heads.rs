use super::*;

#[test]
fn classifies_external_failures_and_code_errors_without_guessing_unknowns() {
    assert_eq!(
        classify_failure("503 Service unavailable"),
        FailureClass::Infrastructure
    );
    assert_eq!(
        classify_failure("runner has lost communication"),
        FailureClass::Infrastructure
    );
    assert_eq!(
        classify_failure("test failed: assertion mismatch"),
        FailureClass::Code
    );
    assert_eq!(
        classify_failure("error[E0308]: mismatched types"),
        FailureClass::Code
    );
    assert_eq!(
        classify_failure("Process exited with code 1"),
        FailureClass::Unknown
    );
    assert_eq!(
        classify_failure("test failed: failed to download dependency"),
        FailureClass::Infrastructure
    );
}

#[test]
fn stale_failure_never_launches_and_outages_do_not_consume_fix_attempts() -> TestResult {
    for mode in ["check_head", "pr_head", "outage", "unknown"] {
        let mut h = Harness::new(true)?;
        let dispatcher = h.dispatcher()?;
        match mode {
            "check_head" => *dispatcher.commands.check_head.borrow_mut() = "b".repeat(40),
            "pr_head" => *dispatcher.commands.pr_head.borrow_mut() = "b".repeat(40),
            "outage" => {
                "503 service unavailable"
                    .clone_into(&mut dispatcher.commands.evidence.borrow_mut());
            }
            _ => *dispatcher.commands.evidence.borrow_mut() = "unknown failure".to_owned(),
        }
        let lock = h.lock()?;
        let mut diagnostics = Vec::new();
        let result = dispatcher.dispatch_planned_with_diagnostics(
            &lock,
            &mut h.state,
            &h.batch,
            std::slice::from_ref(&h.candidate),
            &h.policy,
            &mut diagnostics,
        );
        if mode == "check_head" {
            assert!(result.is_err());
        } else {
            assert_eq!(result?.0, WakeupOutcome::Skipped);
            if mode == "pr_head" {
                assert!(diagnostics.iter().any(|err| {
                    err.code().map(agent_supervisor_domain::ErrorCode::as_str)
                        == Some(agent_supervisor_domain::PR_HEAD_CHANGED_CODE)
                }));
            }
        }
        assert!(h.state.planning().ci_attempts.is_empty());
        assert_eq!(dispatcher.commands.prompt_count(), 0);
    }
    Ok(())
}

fn has_pr_head_changed_diagnostic(diagnostics: &[agent_supervisor_domain::PartialError]) -> bool {
    diagnostics.iter().any(|err| {
        err.code().map(agent_supervisor_domain::ErrorCode::as_str)
            == Some(agent_supervisor_domain::PR_HEAD_CHANGED_CODE)
    })
}

struct ReusedSessionCiCase<'a> {
    label: &'a str,
    check: &'a str,
    live_pr: &'a str,
    local_head: &'a str,
    expected_outcome: WakeupOutcome,
    expects_local_head_query: bool,
    expected_prompts: usize,
    expected_attempts: u8,
}

fn assert_reused_session_ci_case(case: &ReusedSessionCiCase<'_>) -> TestResult {
    let mut h = Harness::new(true)?;
    let dispatcher = h.dispatcher()?;
    case.check
        .clone_into(&mut dispatcher.commands.check_head.borrow_mut());
    case.live_pr
        .clone_into(&mut dispatcher.commands.pr_head.borrow_mut());
    *dispatcher.commands.local_head.borrow_mut() = Ok(case.local_head.to_owned());
    *dispatcher.commands.checkout_path.borrow_mut() =
        Some("/tmp/worktrees/service/issue-1-workflow".to_owned());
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
    assert_eq!(outcome, case.expected_outcome, "{}", case.label);
    if case.label == "remote_pr_head_changed" {
        assert!(
            has_pr_head_changed_diagnostic(&diagnostics),
            "{}",
            case.label
        );
    }
    assert_eq!(
        dispatcher.commands.prompt_count(),
        case.expected_prompts,
        "{}",
        case.label
    );
    assert_eq!(
        h.state.planning().ci_attempts.values().copied().sum::<u8>(),
        case.expected_attempts,
        "{}",
        case.label
    );
    let calls = dispatcher.commands.calls.borrow();
    if case.expects_local_head_query {
        assert!(
            calls.iter().any(|(program, args)| {
                program == "git"
                    && args
                        == &[
                            "-C",
                            "/tmp/worktrees/service/issue-1-workflow",
                            "rev-parse",
                            "--verify",
                            "HEAD^{commit}",
                        ]
            }),
            "{}: expected exact terminal checkout HEAD query",
            case.label
        );
    }
    if case.expected_outcome == WakeupOutcome::Skipped {
        assert!(h.state.planning().ci_failures.is_empty(), "{}", case.label);
        assert!(h.state.planning().step_visits.is_empty(), "{}", case.label);
        assert_no_checkout_mutation(&calls, case.label);
    }
    Ok(())
}

#[test]
fn reused_session_defers_ci_fix_when_local_head_differs_from_expected_pr_head() -> TestResult {
    let head_a = SHA;
    let head_b = "b".repeat(40);
    for case in [
        ReusedSessionCiCase {
            label: "remote_pr_head_changed",
            check: head_a,
            live_pr: head_b.as_str(),
            local_head: head_a,
            expected_outcome: WakeupOutcome::Skipped,
            expects_local_head_query: false,
            expected_prompts: 0,
            expected_attempts: 0,
        },
        ReusedSessionCiCase {
            label: "matching_reused_checkout",
            check: head_a,
            live_pr: head_a,
            local_head: head_a,
            expected_outcome: WakeupOutcome::Sent,
            expects_local_head_query: true,
            expected_prompts: 1,
            expected_attempts: 1,
        },
        ReusedSessionCiCase {
            label: "stale_reused_checkout",
            check: head_a,
            live_pr: head_a,
            local_head: head_b.as_str(),
            expected_outcome: WakeupOutcome::Skipped,
            expects_local_head_query: true,
            expected_prompts: 0,
            expected_attempts: 0,
        },
    ] {
        assert_reused_session_ci_case(&case)?;
    }
    Ok(())
}

fn assert_new_ci_session_case(
    label: &str,
    open_existing: bool,
    local_head: Result<String, String>,
    late_remote_head: Option<String>,
    expected_outcome: Option<WakeupOutcome>,
) -> TestResult {
    let mut h = Harness::new(true)?;
    let commands = if open_existing {
        Commands {
            worktrees:
                "worktree /tmp/worktrees/service/issue-1-workflow\0HEAD abc\0branch refs/heads/issue-1-workflow\0\0"
                    .to_owned(),
            creation: serde_json::json!({"result":{"type":"worktree_opened","workspace":{"workspace_id":"w1"},"root_pane":{"pane_id":"pane-1"}}}),
            ..Commands::default()
        }
    } else {
        Commands::default()
    };
    commands.exists.set(false);
    commands.has_agent.set(false);
    *commands.local_head.borrow_mut() = local_head;
    *commands.checkout_path.borrow_mut() =
        Some("/tmp/worktrees/service/issue-1-workflow".to_owned());
    if let Some(remote_head) = late_remote_head {
        commands.pr_head_responses.borrow_mut().extend([
            SHA.to_owned(),
            SHA.to_owned(),
            remote_head,
        ]);
    }
    let dispatcher = dispatcher_with(h.config()?, commands);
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
    if let Some(expected) = expected_outcome {
        assert_eq!(outcome, expected, "{label}");
    } else {
        assert_eq!(outcome, WakeupOutcome::Skipped, "{label}");
        assert!(
            diagnostics.iter().any(|err| {
                err.code().map(agent_supervisor_domain::ErrorCode::as_str)
                    == Some(agent_supervisor_domain::PR_HEAD_CHANGED_CODE)
            }),
            "{label}: expected pr_head_changed diagnostic"
        );
    }
    let expected_count = usize::from(expected_outcome == Some(WakeupOutcome::Sent));
    assert_eq!(
        dispatcher.commands.prompt_count(),
        expected_count,
        "{label}"
    );
    assert_eq!(
        usize::from(h.state.planning().ci_attempts.values().copied().sum::<u8>()),
        expected_count,
        "{label}"
    );
    assert_no_checkout_mutation(&dispatcher.commands.calls.borrow(), label);
    Ok(())
}

#[test]
fn new_ci_sessions_verify_local_head_and_preserve_remote_head_control() -> TestResult {
    let head_a = SHA;
    let head_b = "b".repeat(40);
    for (label, open_existing, local_head, late_remote_head, expected_outcome) in [
        (
            "created_matching",
            false,
            Ok(head_a.to_owned()),
            None,
            Some(WakeupOutcome::Sent),
        ),
        (
            "created_stale",
            false,
            Ok(head_b.clone()),
            None,
            Some(WakeupOutcome::Skipped),
        ),
        (
            "created_unverifiable",
            false,
            Err("git rev-parse failed".to_owned()),
            None,
            Some(WakeupOutcome::Skipped),
        ),
        (
            "created_remote_changed",
            false,
            Ok(head_a.to_owned()),
            Some(head_b.clone()),
            None,
        ),
        (
            "opened_stale",
            true,
            Ok(head_b),
            None,
            Some(WakeupOutcome::Skipped),
        ),
        (
            "opened_matching",
            true,
            Ok(head_a.to_owned()),
            None,
            Some(WakeupOutcome::Sent),
        ),
    ] {
        assert_new_ci_session_case(
            label,
            open_existing,
            local_head,
            late_remote_head,
            expected_outcome,
        )?;
    }
    Ok(())
}

#[test]
fn a_ci_worktree_is_created_from_the_verified_pr_head() -> TestResult {
    let mut h = Harness::new(true)?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    let lock = h.lock()?;
    h.dispatch_once(&lock, &dispatcher)?;
    assert!(dispatcher.commands.calls.borrow().iter().any(|(_, args)| {
        args.get(1).is_some_and(|command| command == "create")
            && args.windows(2).any(|pair| pair == ["--base", SHA])
    }));
    Ok(())
}
