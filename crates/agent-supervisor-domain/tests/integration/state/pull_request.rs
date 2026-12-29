use super::*;

#[test]
fn pull_request_rejects_merged_draft_and_duplicate_nested_ids() -> Result<(), Box<dyn Error>> {
    let ts1 = Timestamp::parse("2026-12-15T13:00:00Z")?;
    let ts2 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let completed_ci = CiRun::new(
        ExternalId::parse("run-1")?,
        NonEmptyText::parse("ci")?,
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        Some(ts1),
    )?;
    let review = Review::new(
        ExternalId::parse("r1")?,
        ActorId::parse("alice")?,
        ReviewDecision::Pending,
        None,
    )?;
    let task = PullRequestTask::new(
        ExternalId::parse("task-1")?,
        TaskState::Resolved,
        NonEmptyText::parse("fix lint")?,
        None,
    );

    let mut merged_draft = base_pr_input()?;
    merged_draft.state = PullRequestState::Merged;
    merged_draft.is_draft = true;
    assert!(matches!(
        PullRequest::new(merged_draft),
        Err(ValidationError::InvalidCombination { .. })
    ));

    let mut closed_draft = base_pr_input()?;
    closed_draft.state = PullRequestState::Closed;
    closed_draft.is_draft = true;
    assert!(PullRequest::new(closed_draft)?.is_draft());

    let mut dup_ci = base_pr_input()?;
    dup_ci.ci_runs = vec![completed_ci.clone(), completed_ci.clone()];
    assert!(matches!(
        PullRequest::new(dup_ci),
        Err(ValidationError::DuplicateIdentifier { kind: "ci_run", .. })
    ));

    let mut dup_review = base_pr_input()?;
    dup_review.reviews = vec![review.clone(), review];
    assert!(matches!(
        PullRequest::new(dup_review),
        Err(ValidationError::DuplicateIdentifier { kind: "review", .. })
    ));

    let mut dup_task = base_pr_input()?;
    dup_task.tasks = vec![task.clone(), task.clone()];
    assert!(matches!(
        PullRequest::new(dup_task),
        Err(ValidationError::DuplicateIdentifier { kind: "task", .. })
    ));

    let mut ci_retry = base_pr_input()?;
    ci_retry.ci_runs = vec![
        completed_ci,
        CiRun::new(
            ExternalId::parse("run-1")?,
            NonEmptyText::parse("ci")?,
            2,
            CiStatus::Completed,
            Some(CiConclusion::Success),
            Some(ts2),
        )?,
    ];
    ci_retry.tasks = vec![task];
    assert_eq!(PullRequest::new(ci_retry)?.event_ids().len(), 4);

    Ok(())
}

#[test]
fn pull_request_and_ticket_reject_duplicate_threads_and_comments() -> Result<(), Box<dyn Error>> {
    let ts1 = Timestamp::parse("2026-12-15T13:00:00Z")?;
    let ts2 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let c1 = Comment::new(
        ExternalId::parse("c1")?,
        ActorId::parse("alice")?,
        ts1.clone(),
        ts2.clone(),
    )?;
    let c2 = Comment::new(
        ExternalId::parse("c2")?,
        ActorId::parse("alice")?,
        ts1,
        ts2.clone(),
    )?;

    let mut dup_thread = base_pr_input()?;
    dup_thread.threads = vec![
        CommentThread::new(
            ExternalId::parse("t1")?,
            ThreadStatus::Unresolved,
            false,
            vec![c1.clone()],
        )?,
        CommentThread::new(
            ExternalId::parse("t1")?,
            ThreadStatus::Resolved,
            true,
            vec![c2],
        )?,
    ];
    assert!(matches!(
        PullRequest::new(dup_thread),
        Err(ValidationError::DuplicateIdentifier {
            kind: "comment_thread",
            ..
        })
    ));

    let mut dup_comment_across_thread = base_pr_input()?;
    dup_comment_across_thread.comments = vec![c1.clone()];
    dup_comment_across_thread.threads = vec![CommentThread::new(
        ExternalId::parse("t1")?,
        ThreadStatus::Unresolved,
        false,
        vec![c1.clone()],
    )?];
    assert!(matches!(
        PullRequest::new(dup_comment_across_thread),
        Err(ValidationError::DuplicateIdentifier {
            kind: "comment",
            ..
        })
    ));

    let duplicate_ticket_comments = Ticket::new(TicketInput {
        scheduling: agent_supervisor_domain::SchedulingMetadata::default(),
        has_open_pull_request: false,
        tracker: Tracker::Linear,
        id: ExternalId::parse("lin-1")?,
        key: TicketKey::parse("ENG-42")?,
        title: NonEmptyText::parse("ticket")?,
        state: TicketState::parse("todo")?,
        updated_at: ts2,
        coordinator: Some(CoordinatorId::parse("DOT")?),
        comments: vec![c1.clone(), c1],
    });
    assert!(matches!(
        duplicate_ticket_comments,
        Err(ValidationError::DuplicateIdentifier {
            kind: "comment",
            ..
        })
    ));

    Ok(())
}

#[test]
fn pull_request_merge_commit_sha_requires_merged_state_and_round_trips()
-> Result<(), Box<dyn Error>> {
    let merge_sha = CommitSha::parse("b".repeat(40))?;
    let mut open_with_merge = base_pr_input()?;
    open_with_merge.merge_commit_sha = Some(merge_sha.clone());
    assert!(matches!(
        PullRequest::new(open_with_merge),
        Err(ValidationError::InvalidCombination { .. })
    ));

    let mut merged = base_pr_input()?;
    merged.state = PullRequestState::Merged;
    merged.merge_commit_sha = Some(merge_sha.clone());
    let built = PullRequest::new(merged)?;
    assert_eq!(built.merge_commit_sha(), Some(&merge_sha));
    let serialized = serde_json::to_string(&built)?;
    let round_tripped: PullRequest = serde_json::from_str(&serialized)?;
    assert_eq!(round_tripped, built);
    Ok(())
}
