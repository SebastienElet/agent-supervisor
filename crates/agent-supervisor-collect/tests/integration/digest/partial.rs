use std::error::Error;

use agent_supervisor_collect::github::{
    DigestConfig, DigestSnapshot, GRAPHQL_PARTIAL_CODE, digest_github, reconcile_snapshot,
};
use agent_supervisor_domain::{AdapterResult, Forge, PartialErrorScope, RepositoryId, Timestamp};

use super::{
    COMPLETE_FIXTURE, PARTIAL_ERRORS_FIXTURE, RecordingTransport, assert_pr_partial_error,
    two_repos,
};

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

    assert_pr_partial_error(partial, "acme/service", 42, GRAPHQL_PARTIAL_CODE)?;
    let docs_scope = PartialErrorScope::Repository {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme/docs")?,
    };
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
