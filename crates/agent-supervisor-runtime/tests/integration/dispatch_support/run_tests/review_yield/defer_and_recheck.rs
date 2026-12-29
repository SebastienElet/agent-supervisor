use agent_supervisor_planning::{CandidateKind, Reason};
use serde_json::json;

use super::*;

#[test]
fn default_disabled_policy_launches_review_even_when_other_reviewers_are_assigned() -> TestResult {
    let (h, source, disp) = setup_review_yield(None, Some(&["work-bot", "casey"]), None)?;

    let report = run_review_pass(&h, &source, &disp, 12)?;
    assert_eq!(report.sent_decisions.len(), 1);
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(
        plan.selected().next().map(|c| c.kind),
        Some(CandidateKind::Review)
    );
    assert!(has_review_prompt(&disp));
    Ok(())
}

#[test]
fn sole_reviewer_with_grouped_aliases_proceeds_under_enabled_policy() -> TestResult {
    let assignments = json!([{"aliases": ["work-bot", "1001"], "login": "work-bot"}]);
    for mode in ["defer", "withdraw"] {
        let (h, source, disp) =
            setup_review_yield(Some(mode), Some(&["work-bot", "1001"]), Some(&assignments))?;

        let report = run_review_pass(&h, &source, &disp, 12)?;
        assert_eq!(report.sent_decisions.len(), 1);
        let plan = report.plan.ok_or("plan")?;
        assert_eq!(
            plan.selected().next().map(|c| c.kind),
            Some(CandidateKind::Review)
        );
        assert!(!has_delete_call(&disp));
    }
    Ok(())
}

#[test]
fn multiple_reviewers_yield_records_reason_and_leaves_capacity_for_other_work() -> TestResult {
    let assignments = json!([
        {"aliases": ["work-bot", "1001"], "login": "work-bot"},
        {"aliases": ["casey", "2002"], "login": "casey"}
    ]);
    let (h, source, disp) = setup_review_yield(
        Some("defer"),
        Some(&["work-bot", "casey"]),
        Some(&assignments),
    )?;

    let report = run_review_pass(&h, &source, &disp, 12)?;
    let plan = report.plan.ok_or("plan")?;
    let review_item = plan
        .items
        .iter()
        .find(|item| item.candidate.kind == CandidateKind::Review)
        .ok_or("review item")?;
    assert_eq!(review_item.reason, Reason::ReviewYielded);
    assert!(
        review_item.explanation.contains("casey"),
        "expected explanation to name other reviewer, got: {}",
        review_item.explanation
    );
    assert_eq!(
        plan.selected().next().map(|c| c.kind),
        Some(CandidateKind::Issue),
        "yielding must leave start capacity available for eligible issue work"
    );
    assert_eq!(report.sent_decisions.len(), 1);
    assert!(!has_review_prompt(&disp));
    assert!(!has_delete_call(&disp));
    Ok(())
}

#[test]
fn incomplete_reviewer_data_defers_safely_and_leaves_capacity_available() -> TestResult {
    let (h, source, disp) = setup_review_yield(Some("defer"), None, None)?;

    let report = run_review_pass(&h, &source, &disp, 12)?;
    let plan = report.plan.ok_or("plan")?;
    let review_item = plan
        .items
        .iter()
        .find(|item| item.candidate.kind == CandidateKind::Review)
        .ok_or("incomplete review item")?;
    assert_eq!(review_item.reason, Reason::ReviewersIncomplete);
    assert!(
        review_item.explanation.contains("incomplete"),
        "expected incomplete reviewer explanation, got: {}",
        review_item.explanation
    );
    assert_eq!(
        plan.selected().next().map(|c| c.kind),
        Some(CandidateKind::Issue)
    );
    assert_eq!(report.sent_decisions.len(), 1);
    assert!(!has_review_prompt(&disp));
    Ok(())
}

#[test]
fn pre_dispatch_recheck_skips_late_assignment_incomplete_or_moved_head_without_spending_slot()
-> TestResult {
    let both = [
        user_reviewer("work-bot", 1001),
        user_reviewer("casey", 2002),
    ];
    let sole = [user_reviewer("work-bot", 1001)];
    let cases = [
        (
            "defer",
            Ok(graphql_recheck(SHA, false, &both)),
            false,
            false,
        ),
        (
            "withdraw",
            Ok(graphql_recheck(SHA, false, &both)),
            true,
            true,
        ),
        ("defer", Ok(graphql_recheck(SHA, true, &sole)), false, false),
        (
            "defer",
            Err("github api unreachable".to_owned()),
            false,
            false,
        ),
        (
            "defer",
            Ok(graphql_recheck(
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                false,
                &sole,
            )),
            false,
            false,
        ),
    ];
    for (mode, response, expect_delete, expect_obsolete) in cases {
        let (h, source, disp) = setup_review_yield(Some(mode), Some(&["work-bot"]), None)?;
        disp.commands
            .reviewer_recheck_responses
            .borrow_mut()
            .push_back(response);
        *disp.commands.withdrawal_response.borrow_mut() =
            Ok(json!({"requested_reviewers": [{"login": "casey"}]}));

        let report = run_review_pass(&h, &source, &disp, 12)?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(report.counters.wakeups, 0);
        let state = h.store.load_state()?.ok_or("state")?;
        assert!(state.planning().direct_reviews.is_empty());
        assert!(state.planning().executions.is_empty());
        assert!(state.planning().wakeups.is_empty());
        assert_eq!(disp.commands.prompt_count(), 0);
        let delete_calls: Vec<_> = disp
            .commands
            .calls
            .borrow()
            .iter()
            .filter(|(_, args)| args.iter().any(|arg| arg == "DELETE"))
            .cloned()
            .collect();
        assert_eq!(delete_calls.len(), usize::from(expect_delete));
        if expect_delete {
            let args = &delete_calls.first().ok_or("delete call")?.1;
            assert!(args.iter().any(|arg| arg == "reviewers[]=work-bot"));
            assert!(!args.iter().any(|arg| arg.contains("casey")));
        }
        assert_eq!(
            state.history().iter().any(|decision| {
                decision.kind().as_str() == "review_requested"
                    && decision.status() == DecisionStatus::Obsolete
            }),
            expect_obsolete
        );
    }
    Ok(())
}
