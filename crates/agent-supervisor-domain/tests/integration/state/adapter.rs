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
