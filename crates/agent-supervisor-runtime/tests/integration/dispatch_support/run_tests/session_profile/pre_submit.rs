use super::*;

fn assert_early_pre_submit_exit_case(mode: &str) -> TestResult {
    let mut h = Harness::new(true)?;
    write_profiled_ci_and_ticket_config(&mut h, "gpt-5", mode == "scope_skip")?;
    let initial_adapter = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let baseline = Source(adapter_with_pr_and_second_ticket(
        &initial_adapter,
        "in_progress",
        None,
        false,
    )?);
    let failing = Source(adapter_with_pr_and_second_ticket(
        &initial_adapter,
        "completed",
        Some("failure"),
        false,
    )?);
    let commands = MultiAgentCommands {
        omit_null_agents_in_snapshot: true,
        ..MultiAgentCommands::default()
    };
    match mode {
        "stale_local_head" => commands.state.borrow_mut().local_head = "b".repeat(40),
        "scope_skip" => commands
            .state
            .borrow_mut()
            .check_keys
            .extend([Some("test".to_owned()), Some("advisory".to_owned())]),
        "remote_head_changed" => commands.state.borrow_mut().pr_head_responses.extend([
            SHA.to_owned(),
            SHA.to_owned(),
            "b".repeat(40),
        ]),
        _ => {}
    }
    let dispatcher = dispatcher_with(h.config()?, commands);
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&baseline],
        &dispatcher,
    )?;

    let pass1 = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&failing],
        &dispatcher,
    )?;
    assert!(pass1.sent_decisions.is_empty(), "{mode}");
    if mode == "remote_head_changed" {
        assert!(
            pass1.partial_errors.iter().any(|err| {
                err.code().map(agent_supervisor_domain::ErrorCode::as_str)
                    == Some(agent_supervisor_domain::PR_HEAD_CHANGED_CODE)
            }),
            "{mode}: expected pr_head_changed diagnostic"
        );
    }
    assert_eq!(dispatcher.commands.start_count(), 0, "{mode}");
    assert_eq!(dispatcher.commands.prompt_count(), 0, "{mode}");
    let state_after_pass1 = h.store.load_state()?.ok_or("state after pass 1")?;
    assert!(
        !state_after_pass1.planning().profiled_work.contains(WORK),
        "{mode}"
    );
    if mode == "stale_local_head" {
        assert!(
            dispatcher.commands.state.borrow().sessions.is_empty(),
            "stale_local_head must not leave an empty workspace open"
        );
        assert!(
            state_after_pass1
                .decisions()
                .iter()
                .any(|decision| decision.status() == DecisionStatus::AwaitingHuman),
            "stale_local_head must park the unaligned CI decision in awaiting_human"
        );
        return Ok(());
    }

    SHA.clone_into(&mut dispatcher.commands.state.borrow_mut().local_head);
    SHA.clone_into(&mut dispatcher.commands.state.borrow_mut().pr_head);
    let pass2 = run_pass_at(
        &h,
        minute_ts(14, 4)?,
        &dispatcher.commands,
        &[&failing],
        &dispatcher,
    )?;
    assert_eq!(pass2.sent_decisions.len(), 1, "{mode}");
    assert_eq!(dispatcher.commands.start_count(), 1, "{mode}");
    assert_eq!(dispatcher.commands.prompt_count(), 1, "{mode}");
    Ok(())
}

#[test]
fn early_skip_or_error_before_submit_does_not_leave_untracked_profiled_agent() -> TestResult {
    for mode in ["stale_local_head", "scope_skip", "remote_head_changed"] {
        assert_early_pre_submit_exit_case(mode)?;
    }
    Ok(())
}
