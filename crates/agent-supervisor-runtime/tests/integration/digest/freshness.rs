use super::*;
use agent_supervisor_collect::github::{DigestSnapshot, reconcile_snapshot};
use agent_supervisor_domain::{CiConclusion, EventId, ThreadStatus};
use agent_supervisor_planning::{DependencyResolution, Priority};

fn linked(updated: bool) -> TestResult<Value> {
    let mut response = page(0, true)?;
    let ticket = response
        .pointer_mut("/data/r0/issues/nodes/0")
        .and_then(Value::as_object_mut)
        .ok_or("ticket")?;
    let connection = |nodes: Value| json!({"pageInfo":{"hasNextPage":false},"nodes":nodes});
    ticket.insert("author".into(), json!({"login":"alice"}));
    ticket.insert("createdAt".into(), json!("2026-12-10T12:00:00Z"));
    ticket.insert("body".into(), json!("## Goal\nTest\n## Validation\nPass"));
    for field in ["assignees", "labels", "issueFieldValues"] {
        ticket.insert(field.into(), connection(json!([])));
    }
    let priority = if updated { "High" } else { "Low" };
    let state = if updated { "CLOSED" } else { "OPEN" };
    let reason = updated.then_some("COMPLETED");
    let links = if updated {
        json!([{"number":41,"state":"OPEN","repository":{"nameWithOwner":"example/repo-0"}}])
    } else {
        json!([])
    };
    ticket.insert(
        "projectItems".into(),
        connection(json!([{"fieldValueByName":{"name":priority}}])),
    );
    ticket.insert("blockedBy".into(),connection(json!([{"number":4,"state":state,"stateReason":reason,"repository":{"nameWithOwner":"example/other"}}])));
    ticket.insert("closedByPullRequestsReferences".into(), connection(links));
    if updated {
        set(
            &mut response,
            "/data/r0/pullRequests/nodes/0/commits/nodes/0/commit/statusCheckRollup/contexts/nodes/0/conclusion",
            json!("FAILURE"),
        )?;
        set(
            &mut response,
            "/data/r0/pullRequests/nodes/0/reviewThreads/nodes/0/isResolved",
            json!(true),
        )?;
    }
    Ok(response)
}

#[test]
fn unchanged_parent_timestamps_refresh_checks_threads_and_issue_relationships() -> TestResult {
    let before = Recording::new([linked(false)?]).collect(1, true)?;
    let after = Recording::new([linked(true)?]).collect(1, true)?;
    let snapshot = reconcile_snapshot(&DigestSnapshot::empty(), &before).snapshot;
    let refreshed = reconcile_snapshot(&snapshot, &after);
    let pr = refreshed.snapshot.pull_requests.first().ok_or("PR")?;
    let previous = snapshot.pull_requests.first().ok_or("previous PR")?;
    assert_eq!(pr.updated_at(), previous.updated_at());
    assert_eq!(
        previous.threads().first().ok_or("thread")?.status(),
        ThreadStatus::Unresolved
    );
    assert_eq!(
        pr.threads().first().ok_or("thread")?.status(),
        ThreadStatus::Resolved
    );
    assert!(matches!(
        refreshed.new_events.as_slice(),
        [EventId::CiRun {
            conclusion: CiConclusion::Failure,
            ..
        }]
    ));
    let ticket = refreshed.snapshot.tickets.first().ok_or("ticket")?;
    let old = snapshot.tickets.first().ok_or("previous ticket")?;
    assert_eq!(ticket.updated_at(), old.updated_at());
    assert!(!old.has_open_pull_request());
    assert!(ticket.has_open_pull_request());
    assert_eq!(old.scheduling().priority, Priority::P3);
    assert_eq!(ticket.scheduling().priority, Priority::P1);
    assert_eq!(
        old.scheduling()
            .dependencies
            .first()
            .ok_or("blocker")?
            .resolution,
        DependencyResolution::Open
    );
    assert_eq!(
        ticket
            .scheduling()
            .dependencies
            .first()
            .ok_or("blocker")?
            .resolution,
        DependencyResolution::Completed
    );
    assert_eq!(
        ticket.scheduling().linked_pull_requests,
        ["github:example/repo-0#41"]
    );
    Ok(())
}

#[test]
fn incomplete_link_evidence_cannot_authorize_scheduling() -> TestResult {
    for field in [
        "closedByPullRequestsReferences",
        "blockedBy",
        "assignees",
        "labels",
        "issueFieldValues",
        "projectItems",
    ] {
        let mut response = linked(false)?;
        set(
            &mut response,
            &format!("/data/r0/issues/nodes/0/{field}"),
            Value::Null,
        )?;
        let result = Recording::new([response]).collect(1, true)?;
        assert!(
            result
                .tickets()
                .iter()
                .all(|ticket| !ticket.scheduling().complete),
            "{field}"
        );
    }
    Ok(())
}
