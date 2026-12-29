use super::*;

#[test]
fn ci_run_and_review_enforce_status_and_timestamp_invariants() -> Result<(), Box<dyn Error>> {
    let ts1 = Timestamp::parse("2026-12-15T13:00:00Z")?;
    let pr_key = PullRequestKey::new(
        Forge::Github,
        RepositoryId::parse("SebastienElet/agent-supervisor")?,
        PullRequestNumber::new(3)?,
    );

    assert!(matches!(
        CiRun::new(
            ExternalId::parse("1")?,
            NonEmptyText::parse("ci")?,
            0,
            CiStatus::Queued,
            None,
            None,
        ),
        Err(ValidationError::InvalidField {
            field: "attempt",
            ..
        })
    ));
    assert!(matches!(
        CiRun::new(
            ExternalId::parse("1")?,
            NonEmptyText::parse("ci")?,
            1,
            CiStatus::Completed,
            None,
            Some(ts1.clone()),
        ),
        Err(ValidationError::InvalidCombination { .. })
    ));
    assert!(matches!(
        CiRun::new(
            ExternalId::parse("1")?,
            NonEmptyText::parse("ci")?,
            1,
            CiStatus::InProgress,
            Some(CiConclusion::Success),
            None,
        ),
        Err(ValidationError::InvalidCombination { .. })
    ));
    let queued = CiRun::new(
        ExternalId::parse("1")?,
        NonEmptyText::parse("ci")?,
        1,
        CiStatus::Queued,
        None,
        None,
    )?;
    assert_eq!(queued.event_id(&pr_key), None);

    assert!(matches!(
        Review::new(
            ExternalId::parse("r1")?,
            ActorId::parse("alice")?,
            ReviewDecision::Approved,
            None,
        ),
        Err(ValidationError::InvalidCombination { .. })
    ));
    assert!(matches!(
        Review::new(
            ExternalId::parse("r2")?,
            ActorId::parse("alice")?,
            ReviewDecision::Pending,
            Some(ts1),
        ),
        Err(ValidationError::InvalidCombination { .. })
    ));
    let pending = Review::new(
        ExternalId::parse("r2")?,
        ActorId::parse("alice")?,
        ReviewDecision::Pending,
        None,
    )?;
    assert_eq!(
        pending.event_id(&pr_key).to_string(),
        "github:SebastienElet/agent-supervisor#3:review=r2:pending"
    );

    Ok(())
}

#[test]
fn comment_and_thread_enforce_ordering_and_non_empty_unique_comments() -> Result<(), Box<dyn Error>>
{
    let ts1 = Timestamp::parse("2026-12-15T13:00:00Z")?;
    let ts1_millis = Timestamp::parse("2026-12-15T13:00:00.000Z")?;
    let ts1_plus_1ms = Timestamp::parse("2026-12-15T13:00:00.001Z")?;
    let ts2 = Timestamp::parse("2026-12-15T14:00:00Z")?;

    assert!(matches!(
        Comment::new(
            ExternalId::parse("c1")?,
            ActorId::parse("alice")?,
            ts1_plus_1ms,
            ts1.clone(),
        ),
        Err(ValidationError::InvalidCombination { .. })
    ));
    let same_instant_comment = Comment::new(
        ExternalId::parse("c0")?,
        ActorId::parse("alice")?,
        ts1_millis,
        ts1.clone(),
    )?;
    assert_eq!(same_instant_comment.id().as_str(), "c0");

    let valid_comment = Comment::new(ExternalId::parse("c1")?, ActorId::parse("alice")?, ts1, ts2)?;
    assert!(matches!(
        CommentThread::new(
            ExternalId::parse("t1")?,
            ThreadStatus::Unresolved,
            false,
            vec![],
        ),
        Err(ValidationError::InvalidCombination { .. })
    ));
    assert!(matches!(
        CommentThread::new(
            ExternalId::parse("t1")?,
            ThreadStatus::Unresolved,
            false,
            vec![valid_comment.clone(), valid_comment],
        ),
        Err(ValidationError::DuplicateIdentifier {
            kind: "comment",
            ..
        })
    ));

    Ok(())
}
