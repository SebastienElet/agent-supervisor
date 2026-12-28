use super::*;

#[test]
fn identifiers_accept_canonical_values_and_reject_invalid_without_repair()
-> Result<(), Box<dyn Error>> {
    assert_eq!(
        RepositoryId::parse("SebastienElet/agent-supervisor")?.as_str(),
        "SebastienElet/agent-supervisor"
    );
    assert_eq!(RepositoryId::parse("org/.github")?.as_str(), "org/.github");
    assert_eq!(
        RepositoryId::parse("group/subgroup/service")?.as_str(),
        "group/subgroup/service"
    );
    for invalid_repo in [
        "",
        "single-segment",
        " SebastienElet/agent-supervisor",
        "SebastienElet/agent-supervisor ",
        "owner//repo",
        "/owner/repo",
        "owner/repo/",
        "owner/../repo",
        "owner/./repo",
        "owner/repo:extra",
        "owner/repo#3",
        "owner/repo=1",
        "https://github.com/owner/repo",
    ] {
        assert!(matches!(
            RepositoryId::parse(invalid_repo),
            Err(ValidationError::InvalidField {
                field: "repository",
                ..
            })
        ));
    }

    assert_eq!(CommitSha::parse(SHA1)?.as_str(), SHA1);
    assert_eq!(CommitSha::parse(SHA256)?.as_str(), SHA256);
    for invalid_sha in [
        "",
        "4ab8c7c",
        "4AB8C7C0123456789ABCDEF0123456789ABCDEF0",
        "4ab8c7c0123456789abcdef0123456789abcdefg",
        " 4ab8c7c0123456789abcdef0123456789abcdef0",
        "4ab8c7c0123456789abcdef0123456789abcdef0 ",
    ] {
        assert!(matches!(
            CommitSha::parse(invalid_sha),
            Err(ValidationError::InvalidField {
                field: "head_sha",
                ..
            })
        ));
    }

    assert!(matches!(
        PullRequestNumber::new(0),
        Err(ValidationError::InvalidField {
            field: "number",
            ..
        })
    ));
    assert_eq!(PullRequestNumber::new(3)?.get(), 3);

    for valid_id in [
        "123456789",
        "PRR_kwDOA123",
        "{8a1b2c3d-4e5f-6789-abcd-ef0123456789}",
        "ci/build-linux",
    ] {
        assert_eq!(ExternalId::parse(valid_id)?.as_str(), valid_id);
    }
    for invalid_id in [
        "", " 123", "123 ", "a:b", "a#b", "a=b", "a b", "a\nb", "a\0b",
    ] {
        assert!(matches!(
            ExternalId::parse(invalid_id),
            Err(ValidationError::InvalidField { field: "id", .. })
        ));
    }

    for valid_state in ["open", "closed", "in_progress", "in-review", "triage_2"] {
        assert_eq!(TicketState::parse(valid_state)?.as_str(), valid_state);
    }
    for invalid_state in [
        "",
        "Open",
        "in progress",
        " open",
        "open:updated=2026-12-15T14:00:00Z",
        "-open",
        "1open",
    ] {
        assert!(matches!(
            TicketState::parse(invalid_state),
            Err(ValidationError::InvalidField { field: "state", .. })
        ));
    }

    Ok(())
}

#[test]
fn timestamps_and_text_validate_calendar_and_whitespace_strictly() -> Result<(), Box<dyn Error>> {
    for valid_ts in [
        "2026-12-15T14:00:00Z",
        "2024-02-29T23:59:59.123456789Z",
        "2000-02-29T00:00:00.000Z",
    ] {
        assert_eq!(Timestamp::parse(valid_ts)?.as_str(), valid_ts);
    }
    for invalid_ts in [
        "",
        "2026-12-15 14:00:00Z",
        "2026-12-15t14:00:00Z",
        "2026-12-15T14:00:00z",
        "2026-12-15T14:00:00+00:00",
        "2026-12-15T14:00:00+01:00",
        "2026-12-15T14:00:00.Z",
        "2026-12-15T14:00:00.1234567890Z",
        "2025-02-29T14:00:00Z",
        "1900-02-29T14:00:00Z",
        "2026-04-31T14:00:00Z",
        "2026-00-15T14:00:00Z",
        "2026-13-15T14:00:00Z",
        "2026-12-00T14:00:00Z",
        "2026-12-15T24:00:00Z",
        "2026-12-15T14:60:00Z",
        "2026-12-15T14:00:60Z",
        " 2026-12-15T14:00:00Z",
        "2026-12-15T14:00:00Z:extra",
    ] {
        assert!(matches!(
            Timestamp::parse(invalid_ts),
            Err(ValidationError::InvalidField {
                field: "timestamp",
                ..
            })
        ));
    }

    assert!(NonEmptyText::parse("").is_err());
    assert!(NonEmptyText::parse("   ").is_err());
    assert!(NonEmptyText::parse(" padded").is_err());
    assert!(NonEmptyText::parse("padded ").is_err());
    assert!(NonEmptyText::parse("line1\nline2").is_err());
    assert_eq!(NonEmptyText::parse("valid title")?.as_str(), "valid title");

    assert!(ActorId::parse("").is_err());
    assert!(ActorId::parse(" user").is_err());
    assert_eq!(
        ActorId::parse("dependabot[bot]")?.as_str(),
        "dependabot[bot]"
    );

    assert!(TicketKey::parse("").is_err());
    assert!(TicketKey::parse("ENG 42").is_err());
    assert_eq!(TicketKey::parse("ENG-482")?.as_str(), "ENG-482");
    assert_eq!(
        TicketKey::parse("SebastienElet/agent-supervisor#3")?.as_str(),
        "SebastienElet/agent-supervisor#3"
    );

    assert!(CoordinatorId::parse("").is_err());
    assert!(CoordinatorId::parse(" DOT").is_err());
    assert_eq!(CoordinatorId::parse("DOT")?.as_str(), "DOT");

    assert!(ErrorCode::parse("GraphQL").is_err());
    assert_eq!(
        ErrorCode::parse("graphql_partial")?.as_str(),
        "graphql_partial"
    );

    Ok(())
}

#[test]
fn event_ids_format_and_round_trip_exact_issue_patterns() -> Result<(), Box<dyn Error>> {
    let pr = PullRequestKey::new(
        Forge::Github,
        RepositoryId::parse("SebastienElet/agent-supervisor")?,
        PullRequestNumber::new(3)?,
    );
    let bitbucket_pr = PullRequestKey::new(
        Forge::Bitbucket,
        RepositoryId::parse("acme-corp/service")?,
        PullRequestNumber::new(17)?,
    );
    let attempt = NonZeroU32::new(2).ok_or("attempt must be non-zero")?;

    let cases = [
        (
            EventId::PullRequestHead {
                pr: pr.clone(),
                head_sha: CommitSha::parse(SHA1)?,
            },
            format!("github:SebastienElet/agent-supervisor#3:head={SHA1}"),
        ),
        (
            EventId::CiRun {
                pr: pr.clone(),
                ci_id: ExternalId::parse("1001")?,
                attempt,
                conclusion: CiConclusion::Failure,
            },
            "github:SebastienElet/agent-supervisor#3:ci=1001:attempt=2:failure".to_owned(),
        ),
        (
            EventId::Review {
                pr: pr.clone(),
                review_id: ExternalId::parse("PRR_42")?,
                decision: ReviewDecision::ChangesRequested,
            },
            "github:SebastienElet/agent-supervisor#3:review=PRR_42:changes_requested".to_owned(),
        ),
        (
            EventId::Comment {
                pr,
                comment_id: ExternalId::parse("IC_10")?,
            },
            "github:SebastienElet/agent-supervisor#3:comment=IC_10".to_owned(),
        ),
        (
            EventId::Task {
                pr: bitbucket_pr,
                task_id: ExternalId::parse("9876543210")?,
                state: TaskState::Open,
            },
            "bitbucket:acme-corp/service#17:task=9876543210:open".to_owned(),
        ),
        (
            EventId::Ticket {
                tracker: Tracker::Linear,
                ticket_id: ExternalId::parse("a1b2c3d4")?,
                state: TicketState::parse("in_progress")?,
                updated_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
            },
            "linear:a1b2c3d4:state=in_progress:updated=2026-12-15T14:00:00Z".to_owned(),
        ),
        (
            EventId::Ticket {
                tracker: Tracker::GithubIssues,
                ticket_id: ExternalId::parse("I_kwDO3")?,
                state: TicketState::parse("open")?,
                updated_at: Timestamp::parse("2026-12-15T14:00:00.500Z")?,
            },
            "github_issues:I_kwDO3:state=open:updated=2026-12-15T14:00:00.500Z".to_owned(),
        ),
        (
            EventId::Herdr {
                terminal_id: HerdrId::parse("term_0004")?,
                status: AgentStatus::Working,
                state_change_seq: 310,
            },
            "herdr:status=working:seq=310:terminal=term_0004".to_owned(),
        ),
        (
            EventId::Herdr {
                terminal_id: HerdrId::parse("w1:p1")?,
                status: AgentStatus::Blocked,
                state_change_seq: 0,
            },
            "herdr:status=blocked:seq=0:terminal=w1:p1".to_owned(),
        ),
    ];

    for (event_id, expected) in cases {
        assert_eq!(event_id.to_string(), expected);
        let parsed: EventId = expected.parse()?;
        assert_eq!(parsed, event_id);
        let json = serde_json::to_string(&event_id)?;
        assert_eq!(json, serde_json::to_string(&expected)?);
        let from_json: EventId = serde_json::from_str(&json)?;
        assert_eq!(from_json, event_id);
    }

    Ok(())
}

#[test]
fn event_ids_reject_malformed_or_non_canonical_strings() {
    for invalid_event in [
        "",
        "unknown:owner/repo#3:head=4ab8c7c0123456789abcdef0123456789abcdef0",
        "github:owner/repo#0:head=4ab8c7c0123456789abcdef0123456789abcdef0",
        "github:owner/repo#03:head=4ab8c7c0123456789abcdef0123456789abcdef0",
        "github:owner/repo#+3:head=4ab8c7c0123456789abcdef0123456789abcdef0",
        "github:owner/repo#3:head=4ab8c7c",
        "github:owner/repo#3:head=4ab8c7c0123456789abcdef0123456789abcdef0:extra",
        "github:owner/repo#3:ci=1001:attempt=0:success",
        "github:owner/repo#3:ci=1001:attempt=01:success",
        "github:owner/repo#3:ci=1001:attempt=1:SUCCESS",
        "github:owner/repo#3:ci=1001:attempt=1:success:extra",
        "github:owner/repo#3:ci=1001:success",
        "github:owner/repo#3:review=PRR_42:APPROVED",
        "github:owner/repo#3:review=PRR_42",
        "github:owner/repo#3:review=PRR_42:approved:extra",
        "github:owner/repo#3:comment=",
        "github:owner/repo#3:comment=IC_10:extra",
        "github:owner/repo#3:task=1:closed",
        "github:owner/repo#3:task=1:open:extra",
        "linear:a1b2c3d4:state=InProgress:updated=2026-12-15T14:00:00Z",
        "linear:a1b2c3d4:state=open:updated=2026-12-15T14:00:00+00:00",
        "linear:a1b2c3d4:state=open:updated=2026-12-15T14:00:00Z:extra",
        "linear:a1b2c3d4:updated=2026-12-15T14:00:00Z",
        "herdr:status=running:seq=1:terminal=term_1",
        "herdr:status=working:seq=01:terminal=term_1",
        "herdr:status=working:seq=:terminal=term_1",
        "herdr:status=working:seq=1:terminal=",
        "herdr:status=working:seq=1:terminal=term 1",
        "herdr:seq=1:terminal=term_1",
        "herdr:status=working:terminal=term_1",
    ] {
        assert!(
            invalid_event.parse::<EventId>().is_err(),
            "expected invalid event id `{invalid_event}` to be rejected"
        );
    }
}
