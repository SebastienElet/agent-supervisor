use agent_supervisor_domain::{
    AdapterResult, AdapterResultInput, Forge, NonEmptyText, PartialError, PartialErrorScope,
    RepositoryId,
};
use agent_supervisor_planning::{CandidateKind, Reason};
use agent_supervisor_store::store::DecisionStatus;

use super::*;
use crate::dispatch::dispatch_support::harness::run_pass_at;

#[test]
fn excluded_or_missing_review_destination_leaves_the_slot_to_the_ticket() -> TestResult {
    for (destination, expect_degraded) in [(Some("staging"), false), (None, true)] {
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
        if expect_degraded {
            assert!(plan.items.iter().any(|item| {
                item.candidate.kind == CandidateKind::Review && item.reason == Reason::Degraded
            }));
        } else {
            assert!(
                !plan
                    .items
                    .iter()
                    .any(|item| item.candidate.kind == CandidateKind::Review),
                "policy-excluded review destination must yield no candidate: {:?}",
                plan.items
            );
            assert!(
                !plan
                    .items
                    .iter()
                    .any(|item| item.reason == Reason::Degraded),
                "policy-excluded review destination must not degrade plan: {:?}",
                plan.items
            );
        }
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
    for (destination, author, key, expect_degraded) in [
        (Some("develop"), "contributor", "test", false),
        (Some("develop"), "work-bot", "advisory", false),
        (Some("main"), "work-bot", "test", false),
        (None, "work-bot", "test", true),
    ] {
        let mut h = Harness::new(true)?;
        configure(&mut h, CI_SCOPE, None)?;
        let source = source(&h, destination, author, Some(key), false)?;
        h.save_state()?;
        let dispatcher = h.dispatcher()?;
        let report = run_review_pass(&h, &source, &dispatcher, 12)?;
        let plan = report.plan.ok_or("plan")?;
        if expect_degraded {
            assert!(plan.items.iter().any(|item| {
                item.candidate.kind == CandidateKind::CiFix && item.reason == Reason::Degraded
            }));
        } else {
            assert!(
                !plan
                    .items
                    .iter()
                    .any(|item| item.candidate.kind == CandidateKind::CiFix),
                "policy-excluded CI fix ({destination:?}, {author}, {key}) must yield no candidate: {:?}",
                plan.items
            );
            assert!(
                !plan
                    .items
                    .iter()
                    .any(|item| item.reason == Reason::Degraded),
                "policy-excluded CI fix ({destination:?}, {author}, {key}) must not degrade plan: {:?}",
                plan.items
            );
        }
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

fn pr_only_source(
    h: &Harness,
    destination: Option<&str>,
    author: &str,
    check: &str,
) -> Result<AdapterResultInput, Box<dyn std::error::Error>> {
    let mut adapter: AdapterResultInput = serde_json::from_value(serde_json::to_value(
        source(h, destination, author, Some(check), false)?.0,
    )?)?;
    adapter.tickets.clear();
    Ok(adapter)
}

#[test]
fn other_author_ci_fix_yields_no_degraded_candidate_or_pending_decision() -> TestResult {
    let mut h = Harness::new(true)?;
    configure(&mut h, "ci_fix_only_own_pull_requests = true\n", None)?;
    let source = Source(AdapterResult::new(pr_only_source(
        &h,
        Some("develop"),
        "contributor",
        "test",
    )?)?);
    h.save_state()?;
    let dispatcher = h.dispatcher()?;
    let report = run_review_pass(&h, &source, &dispatcher, 12)?;
    let plan = report.plan.ok_or("plan")?;
    assert!(
        !plan
            .items
            .iter()
            .any(|item| item.candidate.kind == CandidateKind::CiFix),
        "other-author PR must yield no CiFix candidate: {:?}",
        plan.items
    );
    assert!(
        !plan
            .items
            .iter()
            .any(|item| item.reason == Reason::Degraded),
        "other-author PR must not degrade plan: {:?}",
        plan.items
    );
    assert!(report.sent_decisions.is_empty());
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(
        state
            .decisions()
            .iter()
            .all(|decision| decision.status() != DecisionStatus::Pending),
        "other-author PR must not leave a pending decision: {:?}",
        state.decisions()
    );
    Ok(())
}

#[test]
fn excluded_ci_check_key_yields_no_candidate() -> TestResult {
    let mut h = Harness::new(true)?;
    configure(&mut h, r#"exclude_ci_check_keys = ["advisory"]"#, None)?;
    let source = Source(AdapterResult::new(pr_only_source(
        &h,
        Some("develop"),
        "work-bot",
        "advisory",
    )?)?);
    h.save_state()?;
    let dispatcher = h.dispatcher()?;
    let report = run_review_pass(&h, &source, &dispatcher, 12)?;
    let plan = report.plan.ok_or("plan")?;
    assert!(
        plan.items.is_empty(),
        "PR with only excluded check key must yield no candidate: {:?}",
        plan.items
    );
    Ok(())
}

#[test]
fn enabling_ci_scope_obsoletes_existing_pending_decision() -> TestResult {
    let mut h = Harness::new(true)?;
    configure(&mut h, "", None)?;
    let source = Source(AdapterResult::new(pr_only_source(
        &h,
        Some("develop"),
        "contributor",
        "test",
    )?)?);
    h.save_state()?;
    let pending_pass = run_pass_at(
        &h,
        Timestamp::parse("2026-12-15T14:12:00Z")?,
        &h.dispatcher()?.commands,
        &[&source],
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
    )?;
    assert!(
        pending_pass
            .plan
            .as_ref()
            .ok_or("plan")?
            .items
            .iter()
            .any(|item| item.candidate.kind == CandidateKind::CiFix)
    );
    let config_path = h.root.join("config.toml");
    let updated_config = fs::read_to_string(&config_path)?.replace(
        "\n[caps]\n",
        "\nci_fix_only_own_pull_requests = true\n[caps]\n",
    );
    fs::write(&config_path, updated_config)?;
    h.config()?.configure_policy(&mut h.policy)?;
    let after_policy = run_review_pass(&h, &source, &h.dispatcher()?, 14)?;
    let plan = after_policy.plan.ok_or("plan")?;
    assert!(
        plan.items.is_empty(),
        "obsoleted policy-excluded pending decision must leave no candidate: {:?}",
        plan.items
    );
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(
        state
            .decisions()
            .iter()
            .all(|decision| decision.status() != DecisionStatus::Pending)
    );
    Ok(())
}

#[test]
fn adapter_outage_on_own_pr_still_produces_degraded_reason() -> TestResult {
    let mut h = Harness::new(true)?;
    configure(&mut h, CI_SCOPE, None)?;
    let healthy_input = pr_only_source(&h, Some("develop"), "work-bot", "test")?;
    let healthy_source = Source(AdapterResult::new(healthy_input.clone())?);
    h.save_state()?;
    let dispatcher = h.dispatcher()?;
    let queued = run_pass_at(
        &h,
        Timestamp::parse("2026-12-15T14:12:00Z")?,
        &dispatcher.commands,
        &[&healthy_source],
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
    )?;
    assert!(
        queued
            .plan
            .as_ref()
            .ok_or("plan")?
            .items
            .iter()
            .any(|item| {
                item.candidate.kind == CandidateKind::CiFix && item.reason == Reason::Selected
            })
    );

    let mut outage_input = healthy_input;
    outage_input.collected_at = Timestamp::parse("2026-12-15T14:14:00Z")?;
    outage_input.pull_requests.clear();
    outage_input.partial_errors.push(PartialError::new(
        PartialErrorScope::Repository {
            forge: Forge::Github,
            repository: RepositoryId::parse(REPO)?,
        },
        None,
        NonEmptyText::parse("GitHub API 503 service unavailable")?,
    ));
    let outage_source = Source(AdapterResult::new(outage_input)?);
    let outage_report = run_review_pass(&h, &outage_source, &dispatcher, 14)?;
    let plan = outage_report.plan.ok_or("plan")?;
    assert!(
        plan.items.iter().any(|item| {
            item.candidate.kind == CandidateKind::CiFix && item.reason == Reason::Degraded
        }),
        "real adapter outage must still produce Reason::Degraded: {:?}",
        plan.items
    );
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
