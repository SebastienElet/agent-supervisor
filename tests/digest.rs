use std::{
    cell::RefCell,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agent_supervisor::{
    digest::{
        DEFAULT_MIN_REMAINING_PERCENT, DigestConfig, DigestError, DigestSnapshot,
        GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_PARTIAL_CODE, GRAPHQL_TRUNCATED_CODE, GhCliTransport,
        GithubRepo, GraphqlRequest, GraphqlTransport, RATE_LIMIT_LOW_CODE, RawGraphqlResponse,
        build_graphql_request, digest_github, is_rate_limit_skipped, parse_graphql_response,
        parse_http_response, reconcile_snapshot, timestamp_from_unix_secs,
    },
    state::{
        AdapterId, AdapterResult, ApiConsumption, CiConclusion, CiStatus, ConsumptionUnit, Forge,
        PartialErrorScope, PullRequestNumber, RepositoryId, ReviewDecision, SCHEMA_VERSION,
        ThreadStatus, Timestamp, Tracker,
    },
};

const COMPLETE_FIXTURE: &str = include_str!("fixtures/github_graphql_complete.json");
const PARTIAL_ERRORS_FIXTURE: &str = include_str!("fixtures/github_graphql_partial_errors.json");
const PARTIAL_NO_ERRORS_FIXTURE: &str =
    include_str!("fixtures/github_graphql_partial_no_errors.json");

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
        Ok(self.response.clone())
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
fn single_graphql_query_includes_pr_details_ci_attempt_rate_limit_and_issues()
-> Result<(), Box<dyn Error>> {
    let repos = two_repos()?;
    let request = build_graphql_request(&repos, true)?;

    assert_eq!(
        request.variables.get("owner0").and_then(|v| v.as_str()),
        Some("acme")
    );
    assert_eq!(
        request.variables.get("name0").and_then(|v| v.as_str()),
        Some("service")
    );
    assert_eq!(
        request.variables.get("owner1").and_then(|v| v.as_str()),
        Some("acme")
    );
    assert_eq!(
        request.variables.get("name1").and_then(|v| v.as_str()),
        Some("docs")
    );

    for required_fragment in [
        "rateLimit",
        "cost",
        "remaining",
        "limit",
        "resetAt",
        "r0: repository(owner: $owner0, name: $name0)",
        "r1: repository(owner: $owner1, name: $name1)",
        "headRefOid",
        "statusCheckRollup",
        "databaseId",
        "runAttempt",
        "reviews(",
        "comments(",
        "reviewThreads(",
        "issues(",
    ] {
        assert!(
            request.query.contains(required_fragment),
            "expected GraphQL query to contain `{required_fragment}`"
        );
    }

    let without_issues = build_graphql_request(&repos, false)?;
    assert!(!without_issues.query.contains("issues("));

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

    assert_eq!(transport.call_count(), 1);
    assert_eq!(result.schema_version(), SCHEMA_VERSION);
    assert_eq!(result.adapter(), AdapterId::Github);
    assert_eq!(result.collected_at(), &collected_at);
    assert!(!result.is_partial());
    assert!(!is_rate_limit_skipped(&result));

    assert_eq!(result.api_consumption().unit(), ConsumptionUnit::Points);
    assert_eq!(result.api_consumption().consumed(), 28);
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
    assert_eq!(partial.api_consumption().consumed(), 28);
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
            && e.code().map(agent_supervisor::state::ErrorCode::as_str)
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

#[test]
fn partial_data_without_errors_array_omits_truncated_mismatched_and_null_prs()
-> Result<(), Box<dyn Error>> {
    let repos = vec![GithubRepo::parse("acme/service")?];
    let t1 = Timestamp::parse("2026-12-15T14:00:05Z")?;
    let t2 = Timestamp::parse("2026-12-15T14:04:05Z")?;

    let complete = parse_graphql_response(
        &two_repos()?,
        &RawGraphqlResponse {
            status_code: 200,
            body: COMPLETE_FIXTURE.to_owned(),
        },
        t1,
    )?;
    let previous = reconcile_snapshot(&DigestSnapshot::empty(), &complete).snapshot;

    let partial = parse_graphql_response(
        &repos,
        &RawGraphqlResponse {
            status_code: 200,
            body: PARTIAL_NO_ERRORS_FIXTURE.to_owned(),
        },
        t2,
    )?;

    assert!(partial.is_partial());
    assert_eq!(partial.pull_requests().len(), 1);
    assert_eq!(
        partial
            .pull_requests()
            .first()
            .ok_or("missing PR #41")?
            .number()
            .get(),
        41
    );

    let pr42_scope = PartialErrorScope::PullRequest {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme/service")?,
        number: PullRequestNumber::new(42)?,
    };
    let pr43_scope = PartialErrorScope::PullRequest {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme/service")?,
        number: PullRequestNumber::new(43)?,
    };
    assert!(partial.partial_errors().iter().any(|e| {
        e.scope() == &pr42_scope
            && e.code().map(agent_supervisor::state::ErrorCode::as_str)
                == Some(GRAPHQL_TRUNCATED_CODE)
    }));
    assert!(partial.partial_errors().iter().any(|e| {
        e.scope() == &pr43_scope
            && e.code().map(agent_supervisor::state::ErrorCode::as_str)
                == Some(GRAPHQL_PARTIAL_CODE)
    }));
    assert!(
        partial
            .partial_errors()
            .iter()
            .any(|e| e.scope() == &PartialErrorScope::Adapter)
    );

    let reconciled = reconcile_snapshot(&previous, &partial);
    assert!(reconciled.new_events.is_empty());
    assert!(
        reconciled
            .snapshot
            .pull_requests
            .iter()
            .any(|pr| pr.repository().as_str() == "acme/service" && pr.number().get() == 42)
    );

    Ok(())
}

#[test]
fn unlocalized_graphql_error_fails_closed_for_all_prs() -> Result<(), Box<dyn Error>> {
    let repos = vec![GithubRepo::parse("acme/service")?];
    let body = serde_json::json!({
        "data": {
            "rateLimit": {
                "cost": 10,
                "remaining": 4900,
                "limit": 5000,
                "resetAt": "2026-12-15T15:00:00Z"
            },
            "r0": {
                "nameWithOwner": "acme/service",
                "pullRequests": {
                    "pageInfo": { "hasNextPage": false },
                    "nodes": [
                        {
                            "number": 41,
                            "title": "feat: valid pr",
                            "state": "OPEN",
                            "isDraft": false,
                            "headRefOid": "1111111111111111111111111111111111111111",
                            "updatedAt": "2026-12-15T14:00:00Z",
                            "author": { "login": "alice" },
                            "commits": { "nodes": [] },
                            "reviews": { "pageInfo": { "hasNextPage": false }, "nodes": [] },
                            "comments": { "pageInfo": { "hasNextPage": false }, "nodes": [] },
                            "reviewThreads": { "pageInfo": { "hasNextPage": false }, "nodes": [] }
                        }
                    ]
                },
                "issues": { "pageInfo": { "hasNextPage": false }, "nodes": [] }
            }
        },
        "errors": [
            { "message": "Backend timeout without path" }
        ]
    })
    .to_string();

    let result = parse_graphql_response(
        &repos,
        &RawGraphqlResponse {
            status_code: 200,
            body,
        },
        Timestamp::parse("2026-12-15T14:00:05Z")?,
    )?;

    assert!(result.pull_requests().is_empty());
    assert!(result.tickets().is_empty());
    assert!(result.event_ids().is_empty());
    assert!(
        result
            .partial_errors()
            .iter()
            .any(|e| e.scope() == &PartialErrorScope::Adapter)
    );

    Ok(())
}

#[test]
fn rate_limit_below_20_percent_skips_pass_until_reset_at() -> Result<(), Box<dyn Error>> {
    let config = DigestConfig::new(two_repos()?)?;
    assert_eq!(config.min_remaining_percent, DEFAULT_MIN_REMAINING_PERCENT);
    let reset_at = Timestamp::parse("2026-12-15T15:00:00Z")?;
    let before_reset = Timestamp::parse("2026-12-15T14:50:00Z")?;
    let at_reset = Timestamp::parse("2026-12-15T15:00:00Z")?;

    let initial_complete = digest_github(
        &config,
        None,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &RecordingTransport::ok_json(COMPLETE_FIXTURE.to_owned()),
    )?;
    let previous = reconcile_snapshot(&DigestSnapshot::empty(), &initial_complete).snapshot;

    let exactly_20_percent = ApiConsumption::new(
        ConsumptionUnit::Points,
        28,
        Some(1000),
        Some(5000),
        Some(reset_at.clone()),
    )?;
    let boundary_transport = RecordingTransport::ok_json(COMPLETE_FIXTURE.to_owned());
    let boundary_result = digest_github(
        &config,
        Some(&exactly_20_percent),
        before_reset.clone(),
        &boundary_transport,
    )?;
    assert_eq!(boundary_transport.call_count(), 1);
    assert!(!is_rate_limit_skipped(&boundary_result));

    let below_20_percent = ApiConsumption::new(
        ConsumptionUnit::Points,
        28,
        Some(999),
        Some(5000),
        Some(reset_at),
    )?;
    let skipped_transport = RecordingTransport::ok_json(COMPLETE_FIXTURE.to_owned());
    let skipped = digest_github(
        &config,
        Some(&below_20_percent),
        before_reset,
        &skipped_transport,
    )?;
    assert_eq!(skipped_transport.call_count(), 0);
    assert!(is_rate_limit_skipped(&skipped));
    assert_eq!(skipped.api_consumption().consumed(), 0);
    assert_eq!(skipped.api_consumption().remaining(), Some(999));
    assert!(skipped.pull_requests().is_empty());
    assert!(skipped.tickets().is_empty());
    assert!(skipped.partial_errors().iter().any(|e| {
        e.scope() == &PartialErrorScope::Adapter
            && e.code().map(agent_supervisor::state::ErrorCode::as_str) == Some(RATE_LIMIT_LOW_CODE)
    }));

    let reconciled_skip = reconcile_snapshot(&previous, &skipped);
    assert!(reconciled_skip.skipped);
    assert!(reconciled_skip.new_events.is_empty());
    assert_eq!(
        reconciled_skip.snapshot.pull_requests,
        previous.pull_requests
    );
    assert_eq!(reconciled_skip.snapshot.tickets, previous.tickets);

    let after_reset_transport = RecordingTransport::ok_json(COMPLETE_FIXTURE.to_owned());
    let after_reset = digest_github(
        &config,
        Some(&below_20_percent),
        at_reset,
        &after_reset_transport,
    )?;
    assert_eq!(after_reset_transport.call_count(), 1);
    assert!(!is_rate_limit_skipped(&after_reset));

    Ok(())
}

#[test]
fn transport_and_protocol_failures_fail_closed() -> Result<(), Box<dyn Error>> {
    let repos = vec![GithubRepo::parse("acme/service")?];
    let now = Timestamp::parse("2026-12-15T14:00:05Z")?;

    assert!(matches!(
        parse_graphql_response(
            &repos,
            &RawGraphqlResponse {
                status_code: 502,
                body: "Bad Gateway".to_owned(),
            },
            now.clone(),
        ),
        Err(DigestError::HttpStatus { status: 502, .. })
    ));

    assert!(matches!(
        parse_graphql_response(
            &repos,
            &RawGraphqlResponse {
                status_code: 200,
                body: "{not json".to_owned(),
            },
            now.clone(),
        ),
        Err(DigestError::InvalidJson { .. })
    ));

    assert!(matches!(
        parse_graphql_response(
            &repos,
            &RawGraphqlResponse {
                status_code: 200,
                body: r#"{"errors":[{"message":"Bad credentials"}]}"#.to_owned(),
            },
            now.clone(),
        ),
        Err(DigestError::GraphqlFailure { .. })
    ));

    assert!(matches!(
        parse_graphql_response(
            &repos,
            &RawGraphqlResponse {
                status_code: 200,
                body: r#"{"data":{"rateLimit":null,"r0":null}}"#.to_owned(),
            },
            now,
        ),
        Err(DigestError::MissingRateLimit)
    ));

    let http_200 = "HTTP/2.0 200 OK\nContent-Type: application/json\r\n\r\n{\"data\":{}}";
    let parsed = parse_http_response(http_200)?;
    assert_eq!(parsed.status_code, 200);
    assert_eq!(parsed.body, "{\"data\":{}}");

    let http_100_then_200 =
        "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{}";
    let parsed_100 = parse_http_response(http_100_then_200)?;
    assert_eq!(parsed_100.status_code, 200);
    assert_eq!(parsed_100.body, "{}");

    assert!(matches!(
        parse_http_response("not an http response"),
        Err(DigestError::MalformedHttpResponse { .. })
    ));

    Ok(())
}

#[test]
fn clock_formats_unix_timestamps_accurately_including_leap_years() -> Result<(), Box<dyn Error>> {
    assert_eq!(
        timestamp_from_unix_secs(0)?.as_str(),
        "1970-01-01T00:00:00Z"
    );
    assert_eq!(
        timestamp_from_unix_secs(1_709_251_199)?.as_str(),
        "2024-02-29T23:59:59Z"
    );
    assert_eq!(
        timestamp_from_unix_secs(1_797_343_200)?.as_str(),
        "2026-12-15T14:00:00Z"
    );
    assert_eq!(
        timestamp_from_unix_secs(4_107_542_400)?.as_str(),
        "2100-03-01T00:00:00Z"
    );
    Ok(())
}

mod support;

fn write_fake_gh(dir: &Path, script_body: &str) -> Result<PathBuf, Box<dyn Error>> {
    let gh_path = dir.join("gh");
    support::write_executable(&gh_path, &format!("#!/bin/sh\n{script_body}\n"))?;
    Ok(gh_path)
}

fn path_with_bin(bin_dir: &Path) -> String {
    format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

#[test]
fn cli_digest_json_and_summary_execute_single_gh_call() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("digest-cli-ok")?;
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir)?;
    let fixture_path = tmp.path().join("response.json");
    let count_file = tmp.path().join("gh_calls.log");
    let args_file = tmp.path().join("gh_args.log");
    let stdin_file = tmp.path().join("gh_stdin.json");
    let path_env = path_with_bin(&bin_dir);

    fs::write(&fixture_path, COMPLETE_FIXTURE)?;
    write_fake_gh(
        &bin_dir,
        &format!(
            "echo call >> '{}'\nprintf '%s' \"$*\" > '{}'\ncat > '{}'\nprintf 'HTTP/2.0 200 OK\\nContent-Type: application/json\\r\\n\\r\\n'\ncat '{}'\n",
            count_file.display(),
            args_file.display(),
            stdin_file.display(),
            fixture_path.display()
        ),
    )?;

    let ok_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "digest",
            "--json",
            "--repo",
            "acme/service",
            "--repo",
            "acme/docs",
        ])
        .env("PATH", &path_env)
        .output()?;

    assert!(
        ok_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok_output.stderr)
    );
    assert!(ok_output.stderr.is_empty());
    let parsed: AdapterResult = serde_json::from_slice(&ok_output.stdout)?;
    assert_eq!(parsed.pull_requests().len(), 3);
    assert_eq!(parsed.tickets().len(), 3);
    assert_eq!(parsed.api_consumption().consumed(), 28);
    assert_eq!(parsed.api_consumption().remaining(), Some(4972));
    assert_eq!(fs::read_to_string(&count_file)?.lines().count(), 1);
    assert_eq!(
        fs::read_to_string(&args_file)?,
        "api graphql --include --input -"
    );
    let sent_payload: serde_json::Value = serde_json::from_str(&fs::read_to_string(&stdin_file)?)?;
    assert!(sent_payload.get("query").and_then(|v| v.as_str()).is_some());

    let human_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["digest", "--repo", "acme/service", "--repo", "acme/docs"])
        .env("PATH", &path_env)
        .output()?;
    assert!(human_output.status.success());
    assert!(human_output.stderr.is_empty());
    let summary = String::from_utf8(human_output.stdout)?;
    assert!(summary.contains("3 PR(s)"));
    assert!(summary.contains("cost=28"));
    assert!(summary.contains("remaining=4972/5000"));

    Ok(())
}

#[test]
fn cli_digest_json_handles_partial_http_200_when_gh_exits_1() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("digest-cli-partial")?;
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir)?;
    let fixture_path = tmp.path().join("response.json");
    let path_env = path_with_bin(&bin_dir);

    fs::write(&fixture_path, PARTIAL_ERRORS_FIXTURE)?;
    write_fake_gh(
        &bin_dir,
        &format!(
            "cat > /dev/null\nprintf 'HTTP/2.0 200 OK\\nContent-Type: application/json\\r\\n\\r\\n'\ncat '{}'\nprintf 'gh: Could not resolve\\n' >&2\nexit 1\n",
            fixture_path.display()
        ),
    )?;

    let partial_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "digest",
            "--json",
            "--repo",
            "acme/service",
            "--repo",
            "acme/docs",
        ])
        .env("PATH", &path_env)
        .output()?;

    assert!(
        partial_output.status.success(),
        "HTTP 200 partial GraphQL response must succeed even when gh exits 1; stderr: {}",
        String::from_utf8_lossy(&partial_output.stderr)
    );
    assert!(partial_output.stderr.is_empty());
    let partial_parsed: AdapterResult = serde_json::from_slice(&partial_output.stdout)?;
    assert!(partial_parsed.is_partial());
    assert_eq!(partial_parsed.pull_requests().len(), 1);
    assert_eq!(partial_parsed.api_consumption().remaining(), Some(4944));

    Ok(())
}

#[test]
fn cli_digest_json_skips_low_rate_limit_and_rejects_http_and_previous_state_errors()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("digest-cli-guards")?;
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir)?;
    let path_env = path_with_bin(&bin_dir);

    let future_reset_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .checked_add(Duration::from_secs(3600))
        .ok_or("time overflow")?
        .as_secs();
    let future_reset = timestamp_from_unix_secs(future_reset_secs)?;
    let previous_low_file = tmp.path().join("previous_low.json");
    let low_state = serde_json::json!({
        "schema_version": 1,
        "adapter": "github",
        "collected_at": "2026-12-15T14:00:00Z",
        "api_consumption": {
            "unit": "points",
            "consumed": 28,
            "remaining": 500,
            "limit": 5000,
            "reset_at": future_reset.as_str()
        },
        "pull_requests": [],
        "tickets": [],
        "partial_errors": []
    });
    fs::write(&previous_low_file, serde_json::to_string(&low_state)?)?;
    let skip_marker = tmp.path().join("must_not_exist.marker");
    write_fake_gh(
        &bin_dir,
        &format!("touch '{}'\nexit 99\n", skip_marker.display()),
    )?;

    let skipped_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "digest",
            "--json",
            "--repo",
            "acme/service",
            "--previous-state",
        ])
        .arg(&previous_low_file)
        .env("PATH", &path_env)
        .output()?;

    assert!(
        skipped_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&skipped_output.stderr)
    );
    assert!(skipped_output.stderr.is_empty());
    assert!(
        !skip_marker.exists(),
        "gh must not be invoked when remaining rate limit is under 20%"
    );
    let skipped_parsed: AdapterResult = serde_json::from_slice(&skipped_output.stdout)?;
    assert!(is_rate_limit_skipped(&skipped_parsed));
    assert_eq!(skipped_parsed.api_consumption().consumed(), 0);
    assert_eq!(skipped_parsed.api_consumption().remaining(), Some(500));

    let bad_previous = tmp.path().join("bad_previous.json");
    fs::write(&bad_previous, "{not valid adapter result}")?;
    let bad_prev_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "digest",
            "--json",
            "--repo",
            "acme/service",
            "--previous-state",
        ])
        .arg(&bad_previous)
        .env("PATH", &path_env)
        .output()?;
    assert!(!bad_prev_output.status.success());
    assert!(bad_prev_output.stdout.is_empty());
    assert!(!skip_marker.exists());

    write_fake_gh(
        &bin_dir,
        "cat > /dev/null\nprintf 'HTTP/2.0 502 Bad Gateway\\r\\n\\r\\nBad Gateway'\nexit 1\n",
    )?;
    let error_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["digest", "--json", "--repo", "acme/service"])
        .env("PATH", &path_env)
        .output()?;

    assert!(!error_output.status.success());
    assert!(error_output.stdout.is_empty());
    assert!(!error_output.stderr.is_empty());

    Ok(())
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
fn reconcile_drops_closed_prs_on_clean_pass_and_isolates_issues_only_partial_errors()
-> Result<(), Box<dyn Error>> {
    let repos = vec![GithubRepo::parse("acme/service")?];
    let t1 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let t2 = Timestamp::parse("2026-12-15T14:02:00Z")?;

    let initial_result = parse_graphql_response(
        &two_repos()?,
        &RawGraphqlResponse {
            status_code: 200,
            body: COMPLETE_FIXTURE.to_owned(),
        },
        t1,
    )?;
    let previous = reconcile_snapshot(&DigestSnapshot::empty(), &initial_result).snapshot;

    let issues_error_only = serde_json::json!({
        "data": {
            "rateLimit": {
                "cost": 12,
                "remaining": 4960,
                "limit": 5000,
                "resetAt": "2026-12-15T15:00:00Z"
            },
            "r0": {
                "nameWithOwner": "acme/service",
                "pullRequests": {
                    "pageInfo": { "hasNextPage": false },
                    "nodes": []
                },
                "issues": null
            }
        },
        "errors": [
            {
                "type": "INTERNAL",
                "path": ["r0", "issues"],
                "message": "Issues temporarily unavailable."
            }
        ]
    })
    .to_string();

    let current = parse_graphql_response(
        &repos,
        &RawGraphqlResponse {
            status_code: 200,
            body: issues_error_only,
        },
        t2,
    )?;

    assert!(current.partial_errors().iter().any(|e| {
        e.scope() == &PartialErrorScope::Adapter
            && e.code().map(agent_supervisor::state::ErrorCode::as_str)
                == Some(GRAPHQL_ISSUES_PARTIAL_CODE)
    }));

    let reconciled = reconcile_snapshot(&previous, &current);
    assert!(
        reconciled.snapshot.pull_requests.is_empty(),
        "closed PRs must not be kept when only issues errored"
    );
    assert_eq!(
        reconciled.snapshot.tickets.len(),
        3,
        "previous tickets must be preserved when issues errored"
    );
    assert!(reconciled.new_events.is_empty());

    Ok(())
}

#[test]
fn linked_open_pull_requests_prevent_duplicate_issue_launches_and_bad_links_defer()
-> Result<(), Box<dyn Error>> {
    let repos = vec![
        GithubRepo::parse("acme-corp/service")?,
        GithubRepo::parse("acme-corp/docs")?,
    ];
    for (state, in_progress) in [("OPEN", true), ("CLOSED", false), ("MERGED", false)] {
        let mut body: serde_json::Value =
            serde_json::from_str(&COMPLETE_FIXTURE.replace("acme/", "acme-corp/"))?;
        body.pointer_mut("/data/r0/issues/nodes/0")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("issue")?
            .insert(
                "closedByPullRequestsReferences".to_owned(),
                serde_json::json!({"pageInfo":{"hasNextPage":false},"nodes":[{"state":state}]}),
            );
        let result = parse_graphql_response(
            &repos,
            &RawGraphqlResponse {
                status_code: 200,
                body: body.to_string(),
            },
            Timestamp::parse("2026-12-15T14:00:00Z")?,
        )?;
        assert_eq!(
            result
                .tickets()
                .first()
                .ok_or("ticket")?
                .has_open_pull_request(),
            in_progress
        );
    }
    for links in [
        serde_json::json!({"pageInfo":{"hasNextPage":true},"nodes":[]}),
        serde_json::json!({"pageInfo":{"hasNextPage":false},"nodes":[{}]}),
    ] {
        let mut body: serde_json::Value =
            serde_json::from_str(&COMPLETE_FIXTURE.replace("acme/", "acme-corp/"))?;
        body.pointer_mut("/data/r0/issues/nodes/0")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("issue")?
            .insert("closedByPullRequestsReferences".to_owned(), links);
        let result = parse_graphql_response(
            &repos,
            &RawGraphqlResponse {
                status_code: 200,
                body: body.to_string(),
            },
            Timestamp::parse("2026-12-15T14:00:00Z")?,
        )?;
        assert!(!result.partial_errors().is_empty());
    }
    Ok(())
}

#[test]
fn github_collects_open_issues_beyond_the_first_page() -> Result<(), Box<dyn Error>> {
    struct Pages {
        responses: RefCell<std::collections::VecDeque<RawGraphqlResponse>>,
        requests: RefCell<Vec<GraphqlRequest>>,
    }
    impl GraphqlTransport for Pages {
        fn execute(&self, request: &GraphqlRequest) -> Result<RawGraphqlResponse, DigestError> {
            self.requests.borrow_mut().push(request.clone());
            self.responses
                .borrow_mut()
                .pop_front()
                .ok_or(DigestError::InvalidConfig {
                    reason: "unexpected pagination request",
                })
        }
    }
    let mut first: serde_json::Value =
        serde_json::from_str(&COMPLETE_FIXTURE.replace("acme/", "acme-corp/"))?;
    let nodes = first
        .pointer_mut("/data/r0/issues/nodes")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("issues")?;
    let first_ticket = nodes.first().ok_or("first ticket")?.clone();
    *nodes = vec![first_ticket.clone()];
    *first
        .pointer_mut("/data/r0/issues/pageInfo")
        .ok_or("pageInfo")? = serde_json::json!({"hasNextPage":true,"endCursor":"next-page"});
    let mut second = first.clone();
    let mut second_ticket = first_ticket;
    let ticket = second_ticket.as_object_mut().ok_or("ticket")?;
    ticket.insert("id".into(), "I_OTHER".into());
    ticket.insert("number".into(), 1234.into());
    *second.pointer_mut("/data/r0/issues/nodes").ok_or("nodes")? =
        serde_json::json!([second_ticket]);
    *second
        .pointer_mut("/data/r0/issues/pageInfo")
        .ok_or("pageInfo")? = serde_json::json!({"hasNextPage":false,"endCursor":"last-page"});
    let transport = Pages {
        responses: RefCell::new(
            [
                RawGraphqlResponse {
                    status_code: 200,
                    body: first.to_string(),
                },
                RawGraphqlResponse {
                    status_code: 200,
                    body: second.to_string(),
                },
            ]
            .into(),
        ),
        requests: RefCell::new(Vec::new()),
    };
    let result = digest_github(
        &DigestConfig::new(vec![GithubRepo::parse("acme-corp/service")?])?,
        None,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &transport,
    )?;
    assert_eq!(result.tickets().len(), 2);
    assert_eq!(transport.requests.borrow().len(), 2);
    assert_eq!(
        transport
            .requests
            .borrow()
            .get(1)
            .and_then(|request| request.variables.get("issuesCursor0")),
        Some(&serde_json::json!("next-page"))
    );
    Ok(())
}
