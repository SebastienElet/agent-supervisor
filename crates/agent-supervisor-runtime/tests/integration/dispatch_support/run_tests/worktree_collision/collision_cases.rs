use agent_supervisor_domain::NonEmptyText;

use super::*;

fn dispatch_collision(
    h: &mut Harness,
    main_repo: PathBuf,
    create_error: String,
) -> Result<
    (
        WakeupOutcome,
        WorkflowDispatcher<RealGitHerdrCommands>,
        String,
    ),
    Box<dyn std::error::Error>,
> {
    let dispatcher = dispatcher_with(
        dispatch_config_with_checkout(h, main_repo)?,
        RealGitHerdrCommands::new(create_error),
    );
    let lock = h.lock()?;
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        std::slice::from_ref(&h.candidate),
        &h.policy,
    )?;
    let reason = lock
        .load_state()?
        .and_then(|persisted| {
            persisted
                .decisions()
                .iter()
                .find(|decision| decision.id().as_str() == h.candidate.id)
                .and_then(|decision| decision.transitions().last())
                .and_then(|transition| transition.reason())
                .map(NonEmptyText::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    lock.release()?;
    Ok((outcome, dispatcher, reason))
}

#[test]
fn colliding_checkout_on_different_branch_is_not_reopened_and_parks_ticket() -> TestResult {
    let mut h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
    let colliding = h.root.join("issue-1-workflow");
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
    fs::write(colliding.join("local-note.txt"), "keep untouched\n")?;
    let before_head = run_git(&colliding, &["rev-parse", "HEAD"])?;

    let (outcome, dispatcher, reason) = dispatch_collision(
        &mut h,
        main_repo,
        format!(
            "worktree_create_failed: fatal: '{}' already exists",
            colliding.display()
        ),
    )?;

    assert_eq!(outcome, WakeupOutcome::Skipped);
    assert_eq!(dispatcher.commands.herdr_worktree_open_calls(), 0);
    assert!(dispatcher.commands.opened_path.borrow().is_none());
    assert!(dispatcher.commands.calls.borrow().iter().all(|(_, args)| {
        args.get(1)
            .is_none_or(|sub| sub != "start" && sub != "prompt")
    }));
    assert_eq!(
        run_git(&colliding, &["branch", "--show-current"])?,
        "fix/fixture-42-follow-up"
    );
    assert_eq!(run_git(&colliding, &["rev-parse", "HEAD"])?, before_head);
    assert_eq!(
        fs::read_to_string(colliding.join("local-note.txt"))?,
        "keep untouched\n"
    );
    assert!(
        reason.contains(&colliding.to_string_lossy().into_owned()),
        "{reason}"
    );
    assert!(reason.contains("fix/fixture-42-follow-up"), "{reason}");
    assert!(reason.contains("issue-1-workflow"), "{reason}");
    let persisted = h.store.load_state()?.ok_or("persisted state")?;
    let decision = persisted
        .decisions()
        .iter()
        .find(|decision| decision.id().as_str() == h.candidate.id)
        .ok_or("parked decision")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    assert!(!persisted.planning().executions.contains_key(WORK));
    Ok(())
}

#[derive(Clone, Copy)]
enum CollisionMismatchCase {
    WrongRepo,
    DetachedHead,
    MissingOrigin,
    RegularFile,
}

impl CollisionMismatchCase {
    const fn label(self) -> &'static str {
        match self {
            Self::WrongRepo => "wrong_repo",
            Self::DetachedHead => "detached_head",
            Self::MissingOrigin => "missing_origin",
            Self::RegularFile => "regular_file",
        }
    }
}

#[test]
fn colliding_checkout_rejects_wrong_repo_detached_head_unverifiable_origin_and_non_directory()
-> TestResult {
    for case in [
        CollisionMismatchCase::WrongRepo,
        CollisionMismatchCase::DetachedHead,
        CollisionMismatchCase::MissingOrigin,
        CollisionMismatchCase::RegularFile,
    ] {
        let mode = case.label();
        let mut h = Harness::new(false)?;
        let main_repo = h.root.join("repo");
        init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
        let colliding = h.root.join(format!("collision-{mode}"));
        let expected_reason_fragment = match case {
            CollisionMismatchCase::WrongRepo => {
                init_repo(&colliding, Some("git@github.com:other-org/other-repo.git"))?;
                run_git(&colliding, &["checkout", "-b", "issue-1-workflow"])?;
                "does not belong to acme-corp/service"
            }
            CollisionMismatchCase::DetachedHead => {
                run_git(
                    &main_repo,
                    &[
                        "worktree",
                        "add",
                        "--detach",
                        &colliding.to_string_lossy(),
                        "HEAD",
                    ],
                )?;
                "detached HEAD"
            }
            CollisionMismatchCase::MissingOrigin => {
                init_repo(&colliding, None)?;
                run_git(&colliding, &["checkout", "-b", "issue-1-workflow"])?;
                "repository could not be verified"
            }
            CollisionMismatchCase::RegularFile => {
                fs::write(&colliding, "blocking file\n")?;
                "not an accessible checkout directory"
            }
        };

        let (outcome, dispatcher, reason) = dispatch_collision(
            &mut h,
            main_repo,
            format!(
                "worktree_create_failed: fatal: '{}' already exists",
                colliding.display()
            ),
        )?;
        assert_eq!(outcome, WakeupOutcome::Skipped, "mode={mode}");
        assert_eq!(
            dispatcher.commands.herdr_worktree_open_calls(),
            0,
            "mode={mode}"
        );
        let persisted = h.store.load_state()?.ok_or("persisted state")?;
        let decision = persisted
            .decisions()
            .iter()
            .find(|decision| decision.id().as_str() == h.candidate.id)
            .ok_or("parked decision")?;
        assert_eq!(
            decision.status(),
            DecisionStatus::AwaitingHuman,
            "mode={mode}"
        );
        assert!(
            reason.contains(expected_reason_fragment),
            "mode={mode}: {reason}"
        );
    }
    Ok(())
}

#[test]
fn colliding_checkout_on_expected_branch_and_repo_is_reused_and_prompted() -> TestResult {
    for error_template in [
        "worktree_create_failed: fatal: '{path}' already exists",
        "worktree_create_failed: fatal: 'issue-1-workflow' is already used by worktree at '{path}'",
    ] {
        let mut h = Harness::new(false)?;
        let main_repo = h.root.join("repo");
        init_repo(&main_repo, Some("git@github.com:acme-corp/service.git"))?;
        let matching = h.root.join("issue-1-workflow");
        init_repo(&matching, Some("git@github.com:acme-corp/service.git"))?;
        run_git(&matching, &["checkout", "-b", "issue-1-workflow"])?;

        let (outcome, dispatcher, _) = dispatch_collision(
            &mut h,
            main_repo,
            error_template.replace("{path}", &matching.to_string_lossy()),
        )?;
        assert_eq!(outcome, WakeupOutcome::Sent);
        assert_eq!(dispatcher.commands.herdr_worktree_open_calls(), 1);
        assert_eq!(
            dispatcher.commands.opened_path.borrow().as_deref(),
            Some(matching.as_path())
        );
        assert!(
            h.state
                .planning()
                .executions
                .get(WORK)
                .is_some_and(|execution| execution.verified)
        );
    }
    Ok(())
}
