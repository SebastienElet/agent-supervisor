use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_runtime::run::RunStatus;

use super::*;
use crate::dispatch::run_tests::worktree_prep_support::RealGitHerdr;

struct ParkedCollisionHarness {
    harness: Harness,
    main_repo: PathBuf,
    colliding: PathBuf,
    dispatcher: WorkflowDispatcher<RealGitHerdr>,
    source: Source,
}

fn setup_parked_collision_harness() -> Result<ParkedCollisionHarness, Box<dyn std::error::Error>> {
    let h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
    let worktrees_dir = h.root.join("worktrees");
    let colliding = worktrees_dir.join("issue-1-workflow");
    fs::create_dir_all(&worktrees_dir)?;
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "fix/fixture-42-follow-up",
            &colliding.to_string_lossy(),
        ],
    )?;
    let head = run_git(&main_repo, &["rev-parse", "HEAD"])?;
    let commands = RealGitHerdr::new(worktrees_dir, "issue-1-workflow", &head);
    let dispatcher = dispatcher_with(
        dispatch_config_with_checkout(&h, main_repo.clone())?,
        commands,
    );
    let source = h.github_source()?;

    let baseline = run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);

    let parked_pass = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert!(parked_pass.sent_decisions.is_empty());
    assert_eq!(parked_pass.counters.wakeups, 0);

    let persisted = h.store.load_state()?.ok_or("persisted state")?;
    let decision = persisted
        .decisions()
        .iter()
        .find(|d| d.status() == DecisionStatus::AwaitingHuman)
        .ok_or("expected ticket decision parked in awaiting_human")?;
    let reason = decision
        .transitions()
        .last()
        .and_then(|t| t.reason())
        .map(NonEmptyText::as_str)
        .ok_or("expected collision reason")?;
    assert!(
        reason.starts_with("colliding worktree checkout "),
        "{reason}"
    );
    assert!(reason.contains("fix/fixture-42-follow-up"), "{reason}");
    assert!(reason.contains("issue-1-workflow"), "{reason}");
    assert!(!persisted.planning().executions.contains_key(WORK));

    Ok(ParkedCollisionHarness {
        harness: h,
        main_repo,
        colliding,
        dispatcher,
        source,
    })
}

#[test]
fn parked_collision_checkout_removed_clears_parking_and_dispatches_on_next_pass() -> TestResult {
    let ParkedCollisionHarness {
        harness: h,
        main_repo,
        colliding,
        dispatcher,
        source,
    } = setup_parked_collision_harness()?;

    run_git(
        &main_repo,
        &[
            "worktree",
            "remove",
            "--force",
            &colliding.to_string_lossy(),
        ],
    )?;
    run_git(&main_repo, &["worktree", "prune"])?;
    assert!(!colliding.exists());

    let next_pass = run_pass_at(
        &h,
        minute_ts(14, 4)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(next_pass.sent_decisions.len(), 1);
    assert_eq!(next_pass.counters.wakeups, 1);

    let persisted = h.store.load_state()?.ok_or("persisted state")?;
    assert!(
        persisted
            .decisions()
            .iter()
            .all(|d| d.status() != DecisionStatus::AwaitingHuman),
        "collision parking should be cleared after checkout removal"
    );
    assert!(persisted.planning().worktree_collisions.is_empty());
    let observations = agent_supervisor_runtime::observations::Observations::load(h.store.paths())?;
    let rows = agent_supervisor_runtime::projection::decision_rows(
        &persisted,
        &h.store,
        &minute_ts(14, 4)?,
        &observations,
    )
    .map_err(|err| format!("decision_rows failed: {err}"))?;
    assert!(
        rows.iter().all(|row| row.status != "awaiting_human"),
        "status projection should no longer show a HUMAN row: {rows:?}"
    );
    let sent_id = next_pass
        .sent_decisions
        .first()
        .ok_or("expected sent decision")?;
    let sent_decision = persisted.find_decision(sent_id).ok_or("sent decision")?;
    assert_eq!(sent_decision.status(), DecisionStatus::Sent);
    assert!(
        persisted
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|exec| exec.verified)
    );
    Ok(())
}

#[test]
fn parked_collision_still_present_stays_parked_without_resending_wakeup() -> TestResult {
    let ParkedCollisionHarness {
        harness: h,
        colliding,
        dispatcher,
        source,
        ..
    } = setup_parked_collision_harness()?;
    assert!(colliding.is_dir());

    let persisted_before = h.store.load_state()?.ok_or("persisted state")?;
    let decision_before = persisted_before
        .decisions()
        .iter()
        .find(|d| d.status() == DecisionStatus::AwaitingHuman)
        .ok_or("parked decision")?;
    let decision_id = decision_before.id().clone();
    let transitions_before = decision_before.transitions().len();
    let create_calls_before = dispatcher
        .commands
        .count_calls("herdr", &["worktree", "create"]);
    let open_calls_before = dispatcher
        .commands
        .count_calls("herdr", &["worktree", "open"]);
    let prompt_calls_before = dispatcher
        .commands
        .count_calls("herdr", &["agent", "prompt"]);

    for minute in [4, 6] {
        let pass = run_pass_at(
            &h,
            minute_ts(14, minute)?,
            &dispatcher.commands,
            &[&source],
            &dispatcher,
        )?;
        assert!(pass.sent_decisions.is_empty());
        assert_eq!(pass.counters.wakeups, 0);
    }

    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["worktree", "create"]),
        create_calls_before
    );
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["worktree", "open"]),
        open_calls_before
    );
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["agent", "prompt"]),
        prompt_calls_before
    );

    let persisted_after = h.store.load_state()?.ok_or("persisted state")?;
    let decision_after = persisted_after
        .find_decision(&decision_id)
        .ok_or("parked decision")?;
    assert_eq!(decision_after.status(), DecisionStatus::AwaitingHuman);
    assert_eq!(decision_after.transitions().len(), transitions_before);
    assert!(!persisted_after.planning().executions.contains_key(WORK));
    Ok(())
}

#[test]
fn parked_collision_checkout_switched_to_expected_branch_clears_parking_and_dispatches()
-> TestResult {
    let ParkedCollisionHarness {
        harness: h,
        colliding,
        dispatcher,
        source,
        ..
    } = setup_parked_collision_harness()?;

    run_git(&colliding, &["checkout", "-B", "issue-1-workflow"])?;

    let next_pass = run_pass_at(
        &h,
        minute_ts(14, 4)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(next_pass.sent_decisions.len(), 1);
    assert_eq!(next_pass.counters.wakeups, 1);

    let persisted = h.store.load_state()?.ok_or("persisted state")?;
    assert!(
        persisted
            .decisions()
            .iter()
            .all(|d| d.status() != DecisionStatus::AwaitingHuman)
    );
    assert!(
        persisted
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|exec| exec.verified)
    );
    Ok(())
}

#[test]
fn legacy_parked_collision_rechecks_without_structured_metadata_and_fails_closed_on_blocking_file()
-> TestResult {
    let h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
    let worktrees_dir = h.root.join("worktrees");
    fs::create_dir_all(&worktrees_dir)?;
    let blocking_file = worktrees_dir.join("issue-1-workflow");
    fs::write(&blocking_file, "blocking file\n")?;
    let head = run_git(&main_repo, &["rev-parse", "HEAD"])?;
    let commands = RealGitHerdr::new(worktrees_dir, "issue-1-workflow", &head);
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, main_repo)?, commands);
    let source = h.github_source()?;

    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;

    let lock = h.lock()?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let decision_id = state
        .decisions()
        .first()
        .ok_or("pending decision")?
        .id()
        .clone();
    state.await_decision_human(
        &decision_id,
        minute_ts(14, 1)?,
        NonEmptyText::parse(format!(
            "colliding worktree checkout '{}' is not an accessible checkout directory for acme-corp/service ('issue-1-workflow'); resolve or remove it before relaunch",
            blocking_file.display()
        ))?,
    )?;
    lock.save_state(&state)?;
    lock.release()?;

    let still_blocked = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert!(still_blocked.sent_decisions.is_empty());
    let persisted = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        persisted
            .find_decision(&decision_id)
            .ok_or("decision")?
            .status(),
        DecisionStatus::AwaitingHuman
    );

    fs::remove_file(&blocking_file)?;
    let recovered = run_pass_at(
        &h,
        minute_ts(14, 4)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(recovered.sent_decisions, vec![decision_id.clone()]);
    assert_eq!(recovered.counters.wakeups, 1);
    let persisted = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        persisted
            .find_decision(&decision_id)
            .ok_or("decision")?
            .status(),
        DecisionStatus::Sent
    );
    Ok(())
}

#[test]
fn parked_collision_switched_to_expected_branch_in_wrong_repo_stays_parked() -> TestResult {
    let ParkedCollisionHarness {
        harness: h,
        main_repo,
        colliding,
        dispatcher,
        source,
    } = setup_parked_collision_harness()?;

    run_git(
        &main_repo,
        &[
            "worktree",
            "remove",
            "--force",
            &colliding.to_string_lossy(),
        ],
    )?;
    run_git(&main_repo, &["worktree", "prune"])?;
    init_repo(&colliding, Some("git@github.com:other-org/other-repo.git"))?;
    run_git(&colliding, &["checkout", "-b", "issue-1-workflow"])?;

    let pass = run_pass_at(
        &h,
        minute_ts(14, 4)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert!(pass.sent_decisions.is_empty());
    assert_eq!(pass.counters.wakeups, 0);
    let persisted = h.store.load_state()?.ok_or("persisted state")?;
    assert!(
        persisted
            .decisions()
            .iter()
            .any(|d| d.status() == DecisionStatus::AwaitingHuman)
    );
    Ok(())
}
