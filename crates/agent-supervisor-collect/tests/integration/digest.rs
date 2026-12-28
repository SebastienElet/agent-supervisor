use crate::github;
use std::{
    cell::RefCell,
    error::Error,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agent_supervisor_collect::github::{
    DEFAULT_MIN_REMAINING_PERCENT, DigestConfig, DigestError, DigestSnapshot,
    GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_PARTIAL_CODE, GRAPHQL_TRUNCATED_CODE, GhCliTransport,
    GithubRepo, GraphqlRequest, GraphqlTransport, RATE_LIMIT_LOW_CODE, RawGraphqlResponse,
    build_graphql_request, digest_github, is_rate_limit_skipped, parse_graphql_response,
    parse_http_response, reconcile_snapshot, timestamp_from_unix_secs,
};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, ApiConsumption, CiConclusion, CiStatus, ConsumptionUnit, Forge,
    PartialErrorScope, PullRequestNumber, RepositoryId, ReviewDecision, SCHEMA_VERSION,
    ThreadStatus, Timestamp, Tracker,
};

const COMPLETE_FIXTURE: &str =
    include_str!("../../../../tests/fixtures/github_graphql_complete.json");
const PARTIAL_ERRORS_FIXTURE: &str =
    include_str!("../../../../tests/fixtures/github_graphql_partial_errors.json");
const PARTIAL_NO_ERRORS_FIXTURE: &str =
    include_str!("../../../../tests/fixtures/github_graphql_partial_no_errors.json");

struct RecordingTransport {
    response: RawGraphqlResponse,
    calls: RefCell<Vec<GraphqlRequest>>,
}

impl RecordingTransport {
    const fn ok_json(body: String) -> Self {
        Self {
            response: RawGraphqlResponse {
                status_code: 200,
                body,
            },
            calls: RefCell::new(Vec::new()),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.borrow().len()
    }
}

impl GraphqlTransport for RecordingTransport {
    fn execute(&self, request: &GraphqlRequest) -> Result<RawGraphqlResponse, DigestError> {
        self.calls.borrow_mut().push(request.clone());
        github::response(
            &self.response.body,
            request
                .variables
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
        )
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-{prefix}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn two_repos() -> Result<Vec<GithubRepo>, Box<dyn Error>> {
    Ok(vec![
        GithubRepo::parse("acme/service")?,
        GithubRepo::parse("acme/docs")?,
    ])
}

#[test]
fn rejects_invalid_repository_selections_and_quota_thresholds() -> Result<(), Box<dyn Error>> {
    assert!(matches!(
        GithubRepo::parse("group/subgroup/repo"),
        Err(DigestError::InvalidRepository { .. })
    ));
    assert!(matches!(
        DigestConfig::new(vec![]),
        Err(DigestError::InvalidConfig { .. })
    ));
    assert!(matches!(
        DigestConfig::new(vec![
            GithubRepo::parse("acme/service")?,
            GithubRepo::parse("acme/service")?,
        ]),
        Err(DigestError::InvalidConfig { .. })
    ));
    assert!(matches!(
        DigestConfig::new(two_repos()?)?.with_min_remaining_percent(101),
        Err(DigestError::InvalidConfig { .. })
    ));

    Ok(())
}

#[test]
fn complete_recorded_response_normalizes_prs_ci_reviews_threads_issues_and_rate_limit()
-> Result<(), Box<dyn Error>> {
    let config = DigestConfig::new(two_repos()?)?;
    let transport = RecordingTransport::ok_json(COMPLETE_FIXTURE.to_owned());
    let collected_at = Timestamp::parse("2026-12-15T14:00:05Z")?;

    let result = digest_github(&config, None, collected_at.clone(), &transport)?;

    assert_eq!(transport.call_count(), 2);
    assert_eq!(result.schema_version(), SCHEMA_VERSION);
    assert_eq!(result.adapter(), AdapterId::Github);
    assert_eq!(result.collected_at(), &collected_at);
    assert!(!result.is_partial());
    assert!(!is_rate_limit_skipped(&result));

    assert_eq!(result.api_consumption().unit(), ConsumptionUnit::Points);
    assert_eq!(result.api_consumption().consumed(), 56);
    assert_eq!(result.api_consumption().remaining(), Some(4972));
    assert_eq!(
        result
            .api_consumption()
            .limit()
            .map(std::num::NonZeroU64::get),
        Some(5000)
    );
    assert_eq!(
        result.api_consumption().reset_at().map(Timestamp::as_str),
        Some("2026-12-15T15:00:00Z")
    );

    assert_complete_prs(&result)?;
    assert_complete_tickets_and_events(&result)?;

    let encoded = serde_json::to_string(&result)?;
    let round_tripped: AdapterResult = serde_json::from_str(&encoded)?;
    assert_eq!(round_tripped, result);

    Ok(())
}

fn assert_complete_prs(result: &AdapterResult) -> Result<(), Box<dyn Error>> {
    assert_eq!(result.pull_requests().len(), 3);
    let pr41 = result.pull_requests().first().ok_or("missing PR #41")?;
    assert_eq!(
        pr41.destination_branch()
            .map(agent_supervisor_domain::NonEmptyText::as_str),
        Some("develop")
    );
    assert_eq!(pr41.forge(), Forge::Github);
    assert_eq!(pr41.repository().as_str(), "acme/service");
    assert_eq!(pr41.number().get(), 41);
    assert_eq!(
        pr41.head_sha().as_str(),
        "1111111111111111111111111111111111111111"
    );
    assert_eq!(pr41.ci_runs().len(), 3);
    let ci_run = pr41.ci_runs().first().ok_or("missing ci run")?;
    assert_eq!(ci_run.id().as_str(), "152691931732");
    assert_eq!(ci_run.attempt().get(), 2);
    assert_eq!(ci_run.status(), CiStatus::Completed);
    assert_eq!(ci_run.conclusion(), Some(CiConclusion::Success));
    let lint_run = pr41.ci_runs().get(1).ok_or("missing lint run")?;
    assert_eq!(lint_run.status(), CiStatus::InProgress);
    assert_eq!(lint_run.conclusion(), None);
    let status_ctx = pr41.ci_runs().get(2).ok_or("missing status context")?;
    assert_eq!(status_ctx.id().as_str(), "SC_kwDO_service_ext_1");
    assert_eq!(status_ctx.attempt().get(), 1);
    assert_eq!(status_ctx.conclusion(), Some(CiConclusion::Failure));

    assert_eq!(pr41.reviews().len(), 2);
    assert_eq!(
        pr41.reviews().first().ok_or("missing review")?.decision(),
        ReviewDecision::ChangesRequested
    );
    assert_eq!(
        pr41.reviews()
            .get(1)
            .ok_or("missing pending review")?
            .decision(),
        ReviewDecision::Pending
    );
    assert_eq!(pr41.comments().len(), 1);
    assert_eq!(pr41.threads().len(), 1);
    let thread = pr41.threads().first().ok_or("missing thread")?;
    assert_eq!(thread.id().as_str(), "PRRT_kwDO_41_7");
    assert_eq!(thread.status(), ThreadStatus::Unresolved);
    assert_eq!(thread.comments().len(), 2);

    let pr42 = result.pull_requests().get(1).ok_or("missing PR #42")?;
    assert!(pr42.is_draft());
    assert_eq!(pr42.author().as_str(), "ghost");
    let boot_run = pr42.ci_runs().first().ok_or("missing bootstrap check")?;
    assert_eq!(boot_run.id().as_str(), "CR_kwDO_service_boot_1");
    assert_eq!(boot_run.attempt().get(), 1);
    assert_eq!(boot_run.conclusion(), Some(CiConclusion::Failure));
    Ok(())
}

fn assert_complete_tickets_and_events(result: &AdapterResult) -> Result<(), Box<dyn Error>> {
    assert_eq!(result.tickets().len(), 3);
    let issue101 = result.tickets().first().ok_or("missing issue #101")?;
    assert_eq!(issue101.tracker(), Tracker::GithubIssues);
    assert_eq!(issue101.id().as_str(), "I_kwDO_service_101");
    assert_eq!(issue101.key().as_str(), "acme/service#101");
    assert_eq!(issue101.state().as_str(), "open");
    assert_eq!(issue101.comments().len(), 1);

    let event_ids: Vec<String> = result
        .event_ids()
        .into_iter()
        .map(|e| e.to_string())
        .collect();
    assert!(event_ids.contains(
        &"github:acme/service#41:head=1111111111111111111111111111111111111111".to_owned()
    ));
    assert!(
        event_ids.contains(&"github:acme/service#41:ci=152691931732:attempt=2:success".to_owned())
    );
    assert!(
        event_ids
            .contains(&"github:acme/service#41:review=PRR_kwDO_41_1:changes_requested".to_owned())
    );
    assert!(event_ids.contains(&"github:acme/service#41:comment=PRRC_kwDO_41_12".to_owned()));
    assert!(event_ids.contains(
        &"github_issues:I_kwDO_service_101:state=open:updated=2026-12-15T13:40:00Z".to_owned()
    ));
    Ok(())
}

#[test]
fn partial_http_200_errors_omit_touched_prs_and_preserve_previous_state()
-> Result<(), Box<dyn Error>> {
    let config = DigestConfig::new(two_repos()?)?;
    let t1 = Timestamp::parse("2026-12-15T14:00:05Z")?;
    let t2 = Timestamp::parse("2026-12-15T14:02:05Z")?;

    let complete = digest_github(
        &config,
        None,
        t1,
        &RecordingTransport::ok_json(COMPLETE_FIXTURE.to_owned()),
    )?;
    let initial = reconcile_snapshot(&DigestSnapshot::empty(), &complete);
    assert_eq!(initial.snapshot.pull_requests.len(), 3);
    assert_eq!(initial.snapshot.tickets.len(), 3);

    let partial = digest_github(
        &config,
        Some(complete.api_consumption()),
        t2,
        &RecordingTransport::ok_json(PARTIAL_ERRORS_FIXTURE.to_owned()),
    )?;

    assert_partial_errors_adapter_result(&partial)?;
    assert_partial_errors_reconciled(&initial.snapshot, &partial)?;
    Ok(())
}

fn assert_partial_errors_adapter_result(partial: &AdapterResult) -> Result<(), Box<dyn Error>> {
    assert!(partial.is_partial());
    assert_eq!(partial.api_consumption().consumed(), 56);
    assert_eq!(partial.api_consumption().remaining(), Some(4944));

    assert_eq!(partial.pull_requests().len(), 1);
    assert_eq!(
        partial
            .pull_requests()
            .first()
            .ok_or("missing untouched PR")?
            .number()
            .get(),
        41
    );
    assert_eq!(partial.tickets().len(), 1);
    assert_eq!(
        partial
            .tickets()
            .first()
            .ok_or("missing untouched ticket")?
            .id()
            .as_str(),
        "I_kwDO_service_101"
    );

    let partial_events: Vec<String> = partial
        .event_ids()
        .into_iter()
        .map(|e| e.to_string())
        .collect();
    assert!(!partial_events.iter().any(|e| e.contains("acme/service#42")));
    assert!(!partial_events.iter().any(|e| e.contains("acme/docs#7")));
    assert!(
        !partial_events
            .iter()
            .any(|e| e.contains("I_kwDO_service_102"))
    );

    let pr42_scope = PartialErrorScope::PullRequest {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme/service")?,
        number: PullRequestNumber::new(42)?,
    };
    let docs_scope = PartialErrorScope::Repository {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme/docs")?,
    };
    assert!(partial.partial_errors().iter().any(|e| {
        e.scope() == &pr42_scope
            && e.code().map(agent_supervisor_domain::ErrorCode::as_str)
                == Some(GRAPHQL_PARTIAL_CODE)
    }));
    assert!(
        partial
            .partial_errors()
            .iter()
            .any(|e| e.scope() == &docs_scope)
    );
    Ok(())
}

fn assert_partial_errors_reconciled(
    previous: &DigestSnapshot,
    partial: &AdapterResult,
) -> Result<(), Box<dyn Error>> {
    let reconciled = reconcile_snapshot(previous, partial);
    assert!(!reconciled.skipped);

    let new_events: Vec<String> = reconciled
        .new_events
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        new_events,
        vec![
            "github:acme/service#41:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            "github:acme/service#41:review=PRR_kwDO_41_3:approved".to_owned(),
            "github_issues:I_kwDO_service_101:state=open:updated=2026-12-15T14:01:00Z".to_owned(),
        ]
    );

    assert_eq!(reconciled.snapshot.pull_requests.len(), 3);
    let kept_pr42 = reconciled
        .snapshot
        .pull_requests
        .iter()
        .find(|pr| pr.repository().as_str() == "acme/service" && pr.number().get() == 42)
        .ok_or("previous PR #42 must be preserved")?;
    assert_eq!(
        kept_pr42.head_sha().as_str(),
        "2222222222222222222222222222222222222222"
    );
    let kept_pr7 = reconciled
        .snapshot
        .pull_requests
        .iter()
        .find(|pr| pr.repository().as_str() == "acme/docs" && pr.number().get() == 7)
        .ok_or("previous PR #7 must be preserved")?;
    assert_eq!(
        kept_pr7.head_sha().as_str(),
        "3333333333333333333333333333333333333333"
    );

    assert_eq!(reconciled.snapshot.tickets.len(), 3);
    assert!(
        reconciled
            .snapshot
            .tickets
            .iter()
            .any(|t| t.id().as_str() == "I_kwDO_service_102"
                && t.updated_at().as_str() == "2026-12-15T12:00:00Z")
    );
    assert!(
        reconciled
            .snapshot
            .tickets
            .iter()
            .any(|t| t.id().as_str() == "I_kwDO_docs_3"
                && t.updated_at().as_str() == "2026-12-15T10:00:00Z")
    );
    Ok(())
}

mod errors;

use crate::support;

mod links;

fn write_fake_gh(dir: &Path, script_body: &str) -> Result<PathBuf, Box<dyn Error>> {
    let gh_path = dir.join("gh");
    support::write_executable(&gh_path, &format!("#!/bin/sh\n{script_body}\n"))?;
    Ok(gh_path)
}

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

    let slow_gh = write_fake_gh(tmp.path(), "cat > /dev/null\nexec sleep 10\n")?;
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
    use serde_json::json;

    let repos = vec![GithubRepo::parse("acme/service")?];
    let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let mut fixture: serde_json::Value = serde_json::from_str(COMPLETE_FIXTURE)?;
    fixture
        .get_mut("data")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("data")?
        .retain(|key, _| key == "r0" || key == "rateLimit");

    let parse_with = |review_requests: serde_json::Value| -> Result<agent_supervisor_domain::PullRequest, Box<dyn Error>> {
        let mut copy = fixture.clone();
        copy.pointer_mut("/data/r0/pullRequests/nodes/0")
            .and_then(serde_json::Value::as_object_mut)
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
            .map(agent_supervisor_domain::ActorId::as_str),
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
