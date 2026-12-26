use super::*;

#[test]
fn adapter_result_round_trips_json_and_derives_exact_event_ids() -> Result<(), Box<dyn Error>> {
    let payload = sample_github_adapter_result_json();
    let result: AdapterResult = serde_json::from_value(payload)?;
    assert_eq!(result.schema_version(), SCHEMA_VERSION);
    assert_eq!(result.adapter(), AdapterId::Github);
    assert_eq!(result.api_consumption().unit(), ConsumptionUnit::Points);
    assert_eq!(result.api_consumption().consumed(), 28);
    assert!(!result.is_partial());

    let event_ids: Vec<String> = result
        .event_ids()
        .into_iter()
        .map(|id| id.to_string())
        .collect();
    assert_eq!(
        event_ids,
        vec![
            format!("github:SebastienElet/agent-supervisor#3:head={SHA1}"),
            "github:SebastienElet/agent-supervisor#3:ci=1001:attempt=2:failure".to_owned(),
            "github:SebastienElet/agent-supervisor#3:review=PRR_42:changes_requested".to_owned(),
            "github:SebastienElet/agent-supervisor#3:comment=IC_10".to_owned(),
            "github:SebastienElet/agent-supervisor#3:comment=PRRC_11".to_owned(),
            "github:SebastienElet/agent-supervisor#3:task=task-1:open".to_owned(),
            "github_issues:I_kwDO3:state=open:updated=2026-12-15T14:00:00Z".to_owned(),
            "github_issues:I_kwDO3:comment=IC_99".to_owned(),
        ]
    );

    let encoded = serde_json::to_string(&result)?;
    let decoded: AdapterResult = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, result);

    Ok(())
}

#[test]
fn adapter_result_supports_partial_errors_and_multi_adapter_consumption()
-> Result<(), Box<dyn Error>> {
    let mut partial_payload = sample_github_adapter_result_json();
    partial_payload
        .as_object_mut()
        .ok_or("expected JSON object")?
        .insert(
            "partial_errors".to_owned(),
            json!([
                {
                    "scope": {
                        "kind": "pull_request",
                        "forge": "github",
                        "repository": "SebastienElet/agent-supervisor",
                        "number": 4
                    },
                    "code": "graphql_partial",
                    "message": "reviews connection returned null in GraphQL response"
                }
            ]),
        );
    let partial: AdapterResult = serde_json::from_value(partial_payload)?;
    assert!(partial.is_partial());
    assert_eq!(partial.partial_errors().len(), 1);

    let skipped_pass = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Bitbucket,
        collected_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Requests,
            0,
            Some(1000),
            Some(1000),
            Some(Timestamp::parse("2026-12-15T15:00:00Z")?),
        )?,
        pull_requests: vec![],
        tickets: vec![],
        partial_errors: vec![PartialError::new(
            PartialErrorScope::Adapter,
            Some(ErrorCode::parse("rate_limit_low")?),
            NonEmptyText::parse("skipped pass because remaining quota is below 20%")?,
        )],
    })?;
    assert!(skipped_pass.is_partial());
    assert!(skipped_pass.event_ids().is_empty());

    let linear_result = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Linear,
        collected_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Requests,
            1,
            Some(2499),
            Some(2500),
            None,
        )?,
        pull_requests: vec![],
        tickets: vec![Ticket::new(TicketInput {
            scheduling: agent_supervisor_domain::SchedulingMetadata::default(),
            has_open_pull_request: false,
            tracker: Tracker::Linear,
            id: ExternalId::parse("a1b2c3d4-e5f6-7890-abcd-ef1234567890")?,
            key: TicketKey::parse("ENG-482")?,
            title: NonEmptyText::parse("Review isolation options")?,
            state: TicketState::parse("in_progress")?,
            updated_at: Timestamp::parse("2026-12-15T13:58:00Z")?,
            coordinator: Some(CoordinatorId::parse("DOT")?),
            comments: vec![],
        })?],
        partial_errors: vec![],
    })?;
    assert_eq!(
        linear_result.event_ids(),
        vec![
            "linear:a1b2c3d4-e5f6-7890-abcd-ef1234567890:state=in_progress:updated=2026-12-15T13:58:00Z"
                .parse::<EventId>()?
        ]
    );

    Ok(())
}

#[test]
fn adapter_result_rejects_invalid_json_structure_and_fields() -> Result<(), Box<dyn Error>> {
    assert!(matches!(
        ApiConsumption::new(ConsumptionUnit::Points, 10, Some(5001), Some(5000), None),
        Err(ValidationError::InvalidCombination { .. })
    ));
    assert!(matches!(
        ApiConsumption::new(ConsumptionUnit::Points, 0, Some(0), Some(0), None),
        Err(ValidationError::InvalidField { field: "limit", .. })
    ));

    let mut wrong_version = sample_github_adapter_result_json();
    wrong_version
        .as_object_mut()
        .ok_or("object")?
        .insert("schema_version".to_owned(), json!(2));
    assert_json_rejected(wrong_version, "unsupported schema_version 2")?;

    let mut unknown_top_field = sample_github_adapter_result_json();
    unknown_top_field
        .as_object_mut()
        .ok_or("object")?
        .insert("unexpected".to_owned(), json!(true));
    assert_json_rejected(unknown_top_field, "unknown field `unexpected`")?;

    let mut unknown_nested_field = sample_github_adapter_result_json();
    unknown_nested_field
        .get_mut("api_consumption")
        .and_then(Value::as_object_mut)
        .ok_or("api_consumption object")?
        .insert("extra".to_owned(), json!(1));
    assert_json_rejected(unknown_nested_field, "unknown field `extra`")?;

    let mut missing_reviews = sample_github_adapter_result_json();
    missing_reviews
        .get_mut("pull_requests")
        .and_then(Value::as_array_mut)
        .and_then(|prs| prs.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or("pr object")?
        .remove("reviews");
    assert_json_rejected(missing_reviews, "missing field `reviews`")?;

    let mut missing_partial_errors = sample_github_adapter_result_json();
    missing_partial_errors
        .as_object_mut()
        .ok_or("object")?
        .remove("partial_errors");
    assert_json_rejected(missing_partial_errors, "missing field `partial_errors`")?;

    let mut missing_thread_outdated = sample_github_adapter_result_json();
    missing_thread_outdated
        .get_mut("pull_requests")
        .and_then(Value::as_array_mut)
        .and_then(|prs| prs.first_mut())
        .and_then(|pr| pr.get_mut("threads"))
        .and_then(Value::as_array_mut)
        .and_then(|threads| threads.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or("thread object")?
        .remove("is_outdated");
    assert_json_rejected(missing_thread_outdated, "missing field `is_outdated`")?;

    let mut zero_attempt = sample_github_adapter_result_json();
    zero_attempt
        .get_mut("pull_requests")
        .and_then(Value::as_array_mut)
        .and_then(|prs| prs.first_mut())
        .and_then(|pr| pr.get_mut("ci_runs"))
        .and_then(Value::as_array_mut)
        .and_then(|runs| runs.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or("ci run object")?
        .insert("attempt".to_owned(), json!(0));
    assert_json_rejected(zero_attempt, "nonzero")?;

    let mut uppercase_sha = sample_github_adapter_result_json();
    uppercase_sha
        .get_mut("pull_requests")
        .and_then(Value::as_array_mut)
        .and_then(|prs| prs.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or("pr object")?
        .insert(
            "head_sha".to_owned(),
            json!("4AB8C7C0123456789ABCDEF0123456789ABCDEF0"),
        );
    assert_json_rejected(uppercase_sha, "invalid field `head_sha`")?;

    Ok(())
}

#[test]
fn adapter_result_rejects_source_mismatches() -> Result<(), Box<dyn Error>> {
    let mut wrong_forge_for_adapter = sample_github_adapter_result_json();
    wrong_forge_for_adapter
        .get_mut("pull_requests")
        .and_then(Value::as_array_mut)
        .and_then(|prs| prs.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or("pr object")?
        .insert("forge".to_owned(), json!("bitbucket"));
    assert_json_rejected(
        wrong_forge_for_adapter,
        "adapter `github` cannot emit items or errors for `bitbucket`",
    )?;

    let mut linear_with_pr = sample_github_adapter_result_json();
    linear_with_pr
        .as_object_mut()
        .ok_or("object")?
        .insert("adapter".to_owned(), json!("linear"));
    assert_json_rejected(
        linear_with_pr,
        "adapter `linear` cannot emit items or errors for `github`",
    )?;

    let mut bitbucket_with_ticket = sample_github_adapter_result_json();
    let bb_obj = bitbucket_with_ticket.as_object_mut().ok_or("object")?;
    bb_obj.insert("adapter".to_owned(), json!("bitbucket"));
    bb_obj.insert("pull_requests".to_owned(), json!([]));
    assert_json_rejected(
        bitbucket_with_ticket,
        "adapter `bitbucket` cannot emit items or errors for `github_issues`",
    )?;

    let mut wrong_partial_error_source = sample_github_adapter_result_json();
    wrong_partial_error_source
        .as_object_mut()
        .ok_or("object")?
        .insert(
            "partial_errors".to_owned(),
            json!([
                {
                    "scope": {
                        "kind": "ticket",
                        "tracker": "linear",
                        "id": "lin-1"
                    },
                    "code": "graphql_partial",
                    "message": "mismatched tracker error"
                }
            ]),
        );
    assert_json_rejected(
        wrong_partial_error_source,
        "adapter `github` cannot emit items or errors for `linear`",
    )?;

    let mut herdr_workspace_partial_error = sample_github_adapter_result_json();
    herdr_workspace_partial_error
        .as_object_mut()
        .ok_or("object")?
        .insert(
            "partial_errors".to_owned(),
            json!([
                {
                    "scope": {
                        "kind": "herdr_workspace",
                        "workspace_id": "w2"
                    },
                    "code": "herdr_git_command_timeout",
                    "message": "herdr workspace `w2` timed out"
                }
            ]),
        );
    assert_json_rejected(
        herdr_workspace_partial_error,
        "adapter `github` cannot emit items or errors for `herdr`",
    )?;

    Ok(())
}

#[test]
fn adapter_result_rejects_duplicates_and_partial_error_conflicts() -> Result<(), Box<dyn Error>> {
    let mut duplicate_pr = sample_github_adapter_result_json();
    duplicate_pr.as_object_mut().ok_or("object")?.insert(
        "pull_requests".to_owned(),
        json!([sample_github_pr_json(3), sample_github_pr_json(3)]),
    );
    assert_json_rejected(duplicate_pr, "duplicate pull_request identifier")?;

    let mut duplicate_ticket = sample_github_adapter_result_json();
    let existing_ticket = duplicate_ticket
        .get("tickets")
        .and_then(Value::as_array)
        .and_then(|t| t.first())
        .cloned()
        .ok_or("ticket")?;
    duplicate_ticket.as_object_mut().ok_or("object")?.insert(
        "tickets".to_owned(),
        json!([existing_ticket.clone(), existing_ticket]),
    );
    assert_json_rejected(duplicate_ticket, "duplicate ticket identifier")?;

    let mut conflicting_pr_partial_error = sample_github_adapter_result_json();
    conflicting_pr_partial_error
        .as_object_mut()
        .ok_or("object")?
        .insert(
            "partial_errors".to_owned(),
            json!([
                {
                    "scope": {
                        "kind": "pull_request",
                        "forge": "github",
                        "repository": "SebastienElet/agent-supervisor",
                        "number": 3
                    },
                    "code": "graphql_partial",
                    "message": "PR 3 had partial GraphQL errors"
                }
            ]),
        );
    assert_json_rejected(
        conflicting_pr_partial_error,
        "cannot be present while also listed in partial_errors",
    )?;

    let mut conflicting_repo_partial_error = sample_github_adapter_result_json();
    conflicting_repo_partial_error
        .as_object_mut()
        .ok_or("object")?
        .insert(
            "partial_errors".to_owned(),
            json!([
                {
                    "scope": {
                        "kind": "repository",
                        "forge": "github",
                        "repository": "SebastienElet/agent-supervisor"
                    },
                    "code": "graphql_partial",
                    "message": "repository query failed partially"
                }
            ]),
        );
    assert_json_rejected(
        conflicting_repo_partial_error,
        "cannot be present while also listed in partial_errors",
    )?;

    let mut conflicting_ticket_partial_error = sample_github_adapter_result_json();
    conflicting_ticket_partial_error
        .as_object_mut()
        .ok_or("object")?
        .insert(
            "partial_errors".to_owned(),
            json!([
                {
                    "scope": {
                        "kind": "ticket",
                        "tracker": "github_issues",
                        "id": "I_kwDO3"
                    },
                    "code": "graphql_partial",
                    "message": "ticket failed partially"
                }
            ]),
        );
    assert_json_rejected(
        conflicting_ticket_partial_error,
        "cannot be present while also listed in partial_errors",
    )?;

    Ok(())
}
