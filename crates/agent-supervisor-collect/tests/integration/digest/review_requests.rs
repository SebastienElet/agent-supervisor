use std::{error::Error, time::Duration};

use agent_supervisor_collect::github::{
    DigestError, GhCliTransport, GithubRepo, GraphqlTransport, RawGraphqlResponse,
    build_graphql_request, parse_graphql_response,
};
use agent_supervisor_domain::{ActorId, PullRequest, Timestamp};
use serde_json::{Value, json};

use crate::collect_support::TempDir;

use super::COMPLETE_FIXTURE;

#[test]
fn gh_cli_transport_enforces_timeout_and_reports_missing_binary() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("digest-timeout")?;
    let req = build_graphql_request(&[GithubRepo::parse("acme/service")?], false)?;

    let missing_transport =
        GhCliTransport::with_binary(tmp.path().join("no-such-gh"), Duration::from_secs(1));
    assert!(matches!(
        missing_transport.execute(&req),
        Err(DigestError::SpawnFailed { .. })
    ));

    let slow_gh = tmp.script("gh", "cat > /dev/null\nexec sleep 10")?;
    let timeout_transport = GhCliTransport::with_binary(slow_gh, Duration::from_millis(100));
    let started = std::time::Instant::now();
    assert!(matches!(
        timeout_transport.execute(&req),
        Err(DigestError::Timeout { .. })
    ));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "timeout must return promptly without blocking on child pipes"
    );

    Ok(())
}

#[test]
fn github_review_requests_group_user_aliases_keep_teams_and_mark_truncated_or_null_incomplete()
-> Result<(), Box<dyn Error>> {
    let repos = vec![GithubRepo::parse("acme/service")?];
    let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let mut fixture: Value = serde_json::from_str(COMPLETE_FIXTURE)?;
    fixture
        .get_mut("data")
        .and_then(Value::as_object_mut)
        .ok_or("data")?
        .retain(|key, _| key == "r0" || key == "rateLimit");

    let parse_with = |review_requests: Value| -> Result<PullRequest, Box<dyn Error>> {
        let mut copy = fixture.clone();
        copy.pointer_mut("/data/r0/pullRequests/nodes/0")
            .and_then(Value::as_object_mut)
            .ok_or("pull request node")?
            .insert("reviewRequests".to_owned(), review_requests);
        let result = parse_graphql_response(
            &repos,
            &RawGraphqlResponse {
                status_code: 200,
                body: copy.to_string(),
            },
            now.clone(),
        )?;
        Ok(result.pull_requests().first().ok_or("pr")?.clone())
    };

    let sole = parse_with(json!({
        "pageInfo": { "hasNextPage": false },
        "nodes": [
            { "requestedReviewer": { "__typename": "User", "login": "work-bot", "databaseId": 1001 } }
        ]
    }))?;
    let sole_assignments = sole.reviewer_assignments().ok_or("sole assignments")?;
    assert_eq!(sole_assignments.len(), 1);
    assert_eq!(
        sole_assignments.first().map(|a| a.aliases.len()),
        Some(2),
        "login and databaseId must stay grouped in one reviewer assignment"
    );

    let with_team = parse_with(json!({
        "pageInfo": { "hasNextPage": false },
        "nodes": [
            { "requestedReviewer": { "__typename": "User", "login": "work-bot", "databaseId": 1001 } },
            { "requestedReviewer": { "__typename": "Team", "slug": "security" } }
        ]
    }))?;
    let team_assignments = with_team.reviewer_assignments().ok_or("team assignments")?;
    assert_eq!(team_assignments.len(), 2);
    assert_eq!(
        team_assignments
            .get(1)
            .and_then(|a| a.aliases.first())
            .map(ActorId::as_str),
        Some("team:security")
    );

    let truncated = parse_with(json!({
        "pageInfo": { "hasNextPage": true },
        "nodes": [
            { "requestedReviewer": { "__typename": "User", "login": "work-bot", "databaseId": 1001 } }
        ]
    }))?;
    assert!(truncated.reviewer_assignments().is_none());
    assert!(truncated.requested_reviewers().is_none());

    let null_reviewer = parse_with(json!({
        "pageInfo": { "hasNextPage": false },
        "nodes": [
            { "requestedReviewer": { "__typename": "User", "login": "work-bot", "databaseId": 1001 } },
            { "requestedReviewer": null }
        ]
    }))?;
    assert!(null_reviewer.reviewer_assignments().is_none());
    assert!(null_reviewer.requested_reviewers().is_none());
    Ok(())
}
