use agent_supervisor_planning::{CandidateKind, Reason};

use super::*;

#[test]
fn excluded_or_missing_review_destination_leaves_the_slot_to_the_ticket() -> TestResult {
    for destination in [Some("staging"), None] {
        let mut h = Harness::new(false)?;
        configure(
            &mut h,
            r#"exclude_destination_branches = ["staging"]"#,
            Some("codex"),
        )?;
        let source = source(&h, destination, "contributor", None, true)?;
        h.save_state()?;
        let report = run_review_pass(&h, &source, &h.dispatcher()?, 12)?;
        let plan = report.plan.ok_or("plan")?;
        assert!(plan.items.iter().any(|item| {
            item.candidate.kind == CandidateKind::Review && item.reason != Reason::Selected
        }));
        assert_eq!(
            plan.selected().next().map(|candidate| candidate.kind),
            Some(CandidateKind::Issue)
        );
        assert_eq!(report.sent_decisions.len(), 1);
    }
    Ok(())
}

#[test]
fn ci_scope_refuses_in_planning_without_spending_an_attempt_or_slot() -> TestResult {
    for (destination, author, key) in [
        (Some("develop"), "contributor", "test"),
        (Some("develop"), "work-bot", "advisory"),
        (Some("main"), "work-bot", "test"),
        (None, "work-bot", "test"),
    ] {
        let mut h = Harness::new(true)?;
        configure(&mut h, CI_SCOPE, None)?;
        let source = source(&h, destination, author, Some(key), false)?;
        h.save_state()?;
        let dispatcher = h.dispatcher()?;
        let report = run_review_pass(&h, &source, &dispatcher, 12)?;
        let plan = report.plan.ok_or("plan")?;
        assert!(plan.items.iter().any(|item| {
            item.candidate.kind == CandidateKind::CiFix && item.reason != Reason::Selected
        }));
        let state = h.store.load_state()?.ok_or("state")?;
        assert!(state.planning().ci_attempts.is_empty());
        assert!(state.planning().ci_failures.is_empty());
        assert_eq!(
            plan.selected().next().map(|candidate| candidate.kind),
            Some(CandidateKind::Issue)
        );
        assert_eq!(report.sent_decisions.len(), 1);
        assert!(
            !dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(program, args)| {
                    program == "gh"
                        && matches!(args.first().map(String::as_str), Some("pr" | "api"))
                        && args.get(1).is_none_or(|arg| arg != "list")
                })
        );
    }
    Ok(())
}

#[test]
fn ci_scope_checks_live_destination_author_and_stable_key_before_submission() -> TestResult {
    for (destination, author, key, sent) in [
        (Some("main"), Some("work-bot"), Some("test"), false),
        (None, Some("work-bot"), Some("test"), false),
        (Some("develop"), Some("contributor"), Some("test"), false),
        (Some("develop"), None, Some("test"), false),
        (Some("develop"), Some("work-bot"), Some("advisory"), false),
        (Some("develop"), Some("work-bot"), None, false),
        (Some("develop"), Some("WORK-BOT"), Some("test"), true),
    ] {
        let mut h = Harness::new(true)?;
        configure(&mut h, CI_SCOPE, None)?;
        let source = source(&h, Some("develop"), "work-bot", Some("test"), false)?;
        h.save_state()?;
        let dispatcher = h.dispatcher()?;
        dispatcher
            .commands
            .pr_targets
            .borrow_mut()
            .extend([(Some("develop"), Some("work-bot")), (destination, author)]);
        dispatcher
            .commands
            .check_keys
            .borrow_mut()
            .extend([Some("test"), key]);
        let report = run_review_pass(&h, &source, &dispatcher, 12)?;
        assert!(
            report
                .plan
                .ok_or("plan")?
                .selected()
                .any(|candidate| candidate.kind == CandidateKind::CiFix)
        );
        assert_eq!(!report.sent_decisions.is_empty(), sent);
        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            state.planning().ci_attempts.values().copied().sum::<u8>(),
            u8::from(sent)
        );
        assert_eq!(state.planning().ci_failures.len(), usize::from(sent));
        assert_eq!(dispatcher.commands.prompt_count() > 0, sent);
    }
    Ok(())
}
