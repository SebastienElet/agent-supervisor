use agent_supervisor_config::Permission;
use agent_supervisor_forge::WithdrawReviewOutcome;
use agent_supervisor_runtime::review::{Outcome, Progress, advance};

use crate::forge_support::{AgentStub, ForgeStub, Harness, TestResult, target};

#[test]
fn engine_review_yield_policy_defers_and_withdraws_on_supported_forges() -> TestResult {
    let harness = Harness::new()?;
    harness.default_config()?;

    let defer_config = harness.enable_review_yield("defer")?;
    let forge = ForgeStub::new()?;
    forge.current.borrow_mut().requested_reviewers = vec!["2001".into(), "2002".into()];
    let agent = AgentStub::default();
    let mut progress = Progress::default();
    let defer_outcome = advance(
        &defer_config,
        &target(),
        &forge,
        &agent,
        &mut progress,
        &mut |_| Ok(()),
    )?;
    assert!(matches!(defer_outcome, Outcome::Yielded(ref msg) if msg.contains("2002")));
    assert_eq!(agent.calls.get(), 0);
    assert!(!progress.started);
    assert!(forge.writes.borrow().is_empty());
    assert!(forge.withdrawals.borrow().is_empty());

    harness.default_config()?;
    let withdraw_config = harness.enable_review_yield("withdraw")?;
    let gh_forge = ForgeStub::new()?;
    gh_forge.current.borrow_mut().requested_reviewers = vec!["2001".into(), "2002".into()];
    let gh_agent = AgentStub::default();
    let gh_outcome = advance(
        &withdraw_config,
        &target(),
        &gh_forge,
        &gh_agent,
        &mut Progress::default(),
        &mut |_| Ok(()),
    )?;
    assert!(matches!(gh_outcome, Outcome::Yielded(ref msg) if msg.contains("withdrew")));
    assert_eq!(gh_agent.calls.get(), 0);
    assert_eq!(*gh_forge.withdrawals.borrow(), vec!["work-bot".to_owned()]);
    assert!(gh_forge.writes.borrow().is_empty());

    let bb_forge = ForgeStub::new()?;
    bb_forge
        .withdraw_outcome
        .set(WithdrawReviewOutcome::Unsupported);
    bb_forge.current.borrow_mut().requested_reviewers = vec!["2001".into(), "2002".into()];
    let bb_outcome = advance(
        &withdraw_config,
        &target(),
        &bb_forge,
        &AgentStub::default(),
        &mut Progress::default(),
        &mut |_| Ok(()),
    )?;
    assert!(
        matches!(bb_outcome, Outcome::Yielded(ref msg) if msg.contains("leaving assignment in place"))
    );
    assert!(bb_forge.withdrawals.borrow().is_empty());
    assert!(bb_forge.writes.borrow().is_empty());
    Ok(())
}

#[test]
fn engine_review_yield_pauses_in_flight_overlap_and_preserves_authorization_rules() -> TestResult {
    let harness = Harness::new()?;
    harness.default_config()?;
    let defer_config = harness.enable_review_yield("defer")?;

    let overlap_forge = ForgeStub::new()?;
    *overlap_forge.add_reviewer_at.borrow_mut() = Some((2, "2002".into()));
    let overlap_agent = AgentStub::default();
    let mut overlap_progress = Progress::default();
    let overlap_outcome = advance(
        &defer_config,
        &target(),
        &overlap_forge,
        &overlap_agent,
        &mut overlap_progress,
        &mut |_| Ok(()),
    )?;
    assert!(
        matches!(overlap_outcome, Outcome::Human(ref msg) if msg.contains("Reviewer overlap") && msg.contains("2002")),
        "expected in-flight overlap outcome, got {overlap_outcome:?}"
    );
    assert_eq!(overlap_agent.calls.get(), 1);
    assert!(
        overlap_forge.writes.borrow().is_empty(),
        "in-flight overlap must prevent automated publish/approve/merge writes"
    );

    let retry_outcome = advance(
        &defer_config,
        &target(),
        &overlap_forge,
        &overlap_agent,
        &mut overlap_progress,
        &mut |_| Ok(()),
    )?;
    assert!(matches!(retry_outcome, Outcome::Human(ref msg) if msg.contains("Reviewer overlap")));
    assert_eq!(overlap_agent.calls.get(), 1);
    assert!(overlap_forge.writes.borrow().is_empty());

    let sole_forge = ForgeStub::new()?;
    sole_forge.current.borrow_mut().additional_approver = true;
    let auth_outcome = advance(
        &defer_config,
        &target(),
        &sole_forge,
        &AgentStub::default(),
        &mut Progress::default(),
        &mut |_| Ok(()),
    )?;
    assert!(matches!(auth_outcome, Outcome::Human(_)));
    assert_eq!(
        sole_forge
            .writes
            .borrow()
            .iter()
            .map(|(p, _)| *p)
            .collect::<Vec<_>>(),
        vec![Permission::Publish],
        "existing review and merge authorization rules must remain enforced for sole reviewer"
    );
    Ok(())
}
