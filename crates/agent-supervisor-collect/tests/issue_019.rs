#[path = "../../../tests/support/github.rs"]
mod github;
use std::error::Error;

use agent_supervisor_collect::github::{
    DigestConfig, DigestError, DigestSnapshot, GithubRepo, GraphqlRequest, GraphqlTransport,
    RawGraphqlResponse, digest_github, reconcile_snapshot,
};
use agent_supervisor_domain::{AdapterResult, PartialErrorScope, PullRequest, Timestamp};
use serde_json::{Value, json};

const COMPLETE: &str = include_str!("../../../tests/fixtures/github_graphql_complete.json");
const PARTIAL: &str = include_str!("../../../tests/fixtures/github_graphql_partial_errors.json");

struct FixtureTransport<'a>(&'a str);

impl GraphqlTransport for FixtureTransport<'_> {
    fn execute(&self, request: &GraphqlRequest) -> Result<RawGraphqlResponse, DigestError> {
        github::response(
            self.0,
            request
                .variables
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
    }
}

fn collect(body: &str, collected_at: &str) -> Result<AdapterResult, Box<dyn Error>> {
    let config = DigestConfig::new(vec![
        GithubRepo::parse("acme/service")?,
        GithubRepo::parse("acme/docs")?,
    ])?;
    Ok(digest_github(
        &config,
        None,
        Timestamp::parse(collected_at)?,
        &FixtureTransport(body),
    )?)
}

fn readable_errored_response() -> Result<Value, Box<dyn Error>> {
    let complete: Value = serde_json::from_str(COMPLETE)?;
    let mut partial: Value = serde_json::from_str(PARTIAL)?;
    for path in [
        "/data/r0/pullRequests/nodes/1/reviews",
        "/data/r0/issues/nodes/1/comments",
        "/data/r1",
    ] {
        *partial
            .pointer_mut(path)
            .ok_or("missing partial fixture field")? = complete
            .pointer(path)
            .ok_or("missing complete fixture field")?
            .clone();
    }
    for path in [
        "/data/r1/pullRequests/nodes/0/headRefOid",
        "/data/r1/pullRequests/nodes/0/commits/nodes/0/commit/oid",
    ] {
        *partial.pointer_mut(path).ok_or("missing docs PR field")? =
            json!("cccccccccccccccccccccccccccccccccccccccc");
    }
    Ok(partial)
}

fn find_pr<'a>(
    prs: &'a [PullRequest],
    repository: &str,
    number: u64,
) -> Result<&'a PullRequest, Box<dyn Error>> {
    prs.iter()
        .find(|pr| pr.repository().as_str() == repository && pr.number().get() == number)
        .ok_or_else(|| format!("missing {repository}#{number}").into())
}

#[test]
fn http_200_errors_override_readable_data_and_preserve_complete_previous_prs()
-> Result<(), Box<dyn Error>> {
    let initial = collect(COMPLETE, "2026-12-15T14:00:05Z")?;
    let previous = reconcile_snapshot(&DigestSnapshot::empty(), &initial).snapshot;
    let mut body = readable_errored_response()?;
    let partial = collect(&body.to_string(), "2026-12-15T14:02:05Z")?;
    *body.get_mut("errors").ok_or("missing fixture errors")? = json!([]);
    let clean = collect(&body.to_string(), "2026-12-15T14:04:05Z")?;

    assert!(!clean.is_partial(), "all candidate data must be readable");
    assert_eq!(clean.pull_requests().len(), 3);
    assert!(partial.is_partial());
    assert_eq!(partial.pull_requests().len(), 1);
    assert_eq!(partial.partial_errors().len(), 3);
    assert_eq!(
        partial
            .partial_errors()
            .iter()
            .filter(|error| matches!(error.scope(), PartialErrorScope::PullRequest { .. }))
            .count(),
        1
    );

    let reconciled = reconcile_snapshot(&previous, &partial);
    assert!(!reconciled.skipped);
    assert_eq!(reconciled.snapshot.pull_requests.len(), 3);
    for (repository, number) in [("acme/service", 42), ("acme/docs", 7)] {
        let before = find_pr(&previous.pull_requests, repository, number)?;
        assert_ne!(before, find_pr(clean.pull_requests(), repository, number)?);
        assert_eq!(
            find_pr(&reconciled.snapshot.pull_requests, repository, number)?,
            before
        );
    }
    let healthy = find_pr(&reconciled.snapshot.pull_requests, "acme/service", 41)?;
    assert_ne!(
        healthy,
        find_pr(&previous.pull_requests, "acme/service", 41)?
    );
    assert_eq!(healthy, find_pr(clean.pull_requests(), "acme/service", 41)?);
    assert_eq!(
        partial
            .event_ids()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec![
            "github:acme/service#41:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "github:acme/service#41:ci=152691931732:attempt=2:success",
            "github:acme/service#41:review=PRR_kwDO_41_1:changes_requested",
            "github:acme/service#41:review=PRR_kwDO_41_3:approved",
            "github:acme/service#41:comment=IC_kwDO_41_10",
            "github_issues:I_kwDO_service_101:state=open:updated=2026-12-15T14:01:00Z",
        ]
    );
    assert_eq!(
        reconciled
            .new_events
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec![
            "github:acme/service#41:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "github:acme/service#41:review=PRR_kwDO_41_3:approved",
            "github_issues:I_kwDO_service_101:state=open:updated=2026-12-15T14:01:00Z",
        ]
    );
    Ok(())
}

#[test]
fn repeated_partial_passes_defer_events_until_recovery_then_emit_them_once()
-> Result<(), Box<dyn Error>> {
    let initial = collect(COMPLETE, "2026-12-15T14:00:05Z")?;
    let previous = reconcile_snapshot(&DigestSnapshot::empty(), &initial).snapshot;
    let mut body = readable_errored_response()?;
    let partial = collect(&body.to_string(), "2026-12-15T14:02:05Z")?;
    let first = reconcile_snapshot(&previous, &partial);
    let partial_again = collect(&body.to_string(), "2026-12-15T14:04:05Z")?;
    let repeated = reconcile_snapshot(&first.snapshot, &partial_again);
    assert!(repeated.new_events.is_empty());
    assert_eq!(repeated.snapshot, first.snapshot);

    *body.get_mut("errors").ok_or("missing fixture errors")? = json!([]);
    let clean = collect(&body.to_string(), "2026-12-15T14:06:05Z")?;
    assert!(!clean.is_partial());
    let recovered = reconcile_snapshot(&repeated.snapshot, &clean);
    assert_eq!(recovered.snapshot.pull_requests, clean.pull_requests());
    assert_eq!(
        recovered
            .new_events
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec![
            "github:acme/service#42:head=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "github:acme/docs#7:head=cccccccccccccccccccccccccccccccccccccccc",
            "github_issues:I_kwDO_service_102:state=open:updated=2026-12-15T14:01:30Z",
        ]
    );
    let replayed = reconcile_snapshot(&recovered.snapshot, &clean);
    assert!(replayed.new_events.is_empty());
    assert_eq!(replayed.snapshot, recovered.snapshot);
    Ok(())
}
