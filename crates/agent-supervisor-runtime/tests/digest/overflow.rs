use super::*;
use agent_supervisor_collect::github::is_rate_limit_skipped;
use agent_supervisor_domain::PartialErrorScope;

fn overflowing() -> TestResult<(Value, Value)> {
    let mut initial = page(0, true)?;
    let path = "/data/r0/pullRequests/nodes/0/reviewThreads";
    let thread = initial
        .pointer(&format!("{path}/nodes/0"))
        .ok_or("thread")?;
    let mut threads = Vec::new();
    for index in 0..11 {
        let mut next = thread.clone();
        set(&mut next, "/id", json!(format!("thread-{index}")))?;
        for comment in 0..2 {
            set(
                &mut next,
                &format!("/comments/nodes/{comment}/id"),
                json!(format!("comment-{index}-{comment}")),
            )?;
        }
        threads.push(next);
    }
    let mut pr = initial
        .pointer("/data/r0/pullRequests/nodes/0")
        .ok_or("PR")?
        .clone();
    set(&mut pr, "/reviewThreads/nodes", json!(threads))?;
    threads.pop();
    set(
        &mut initial,
        path,
        json!({"pageInfo":{"hasNextPage":true},"nodes":threads}),
    )?;
    let rate = initial.pointer("/data/rateLimit").ok_or("quota")?;
    let detail =
        json!({"data":{"rateLimit":rate,"r0":{"nameWithOwner":"example/repo-0","pullRequest":pr}}});
    Ok((initial, detail))
}

#[test]
fn targeted_read_replaces_ten_threads_with_eleven_complete_threads() -> TestResult {
    let recording = Recording::new(<[Value; 2]>::from(overflowing()?));
    let result = recording.collect(1, true)?;
    assert!(!result.is_partial(), "{:?}", result.partial_errors());
    let pr = result.pull_requests().first().ok_or("PR")?;
    assert_eq!(pr.threads().len(), 11);
    assert_eq!(
        pr.threads()
            .iter()
            .map(|t| t.comments().len())
            .sum::<usize>(),
        22
    );
    assert_eq!(result.api_consumption().consumed(), 4);
    let requests = recording.requests.borrow();
    assert_eq!(requests.len(), 2);
    let request = requests.last().ok_or("no refetch")?;
    let doc = Document::parse(request)?;
    assert_eq!(doc.nodes, 1201);
    assert!(doc.has("pullRequest"));
    assert!(!doc.has("pullRequests") && !doc.has("issues"));
    assert_eq!(request.variables.get("number"), Some(&json!(41)));
    Ok(())
}

#[test]
fn inconsistent_or_incomplete_detail_defers_only_that_pr() -> TestResult {
    for (field, value) in [
        ("nameWithOwner", json!("example/other")),
        ("pullRequest/number", json!(99)),
        (
            "pullRequest/headRefOid",
            json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        ),
        ("pullRequest/state", json!("CLOSED")),
        (
            "pullRequest/reviewThreads/pageInfo/hasNextPage",
            json!(true),
        ),
        ("pullRequest/reviewThreads/pageInfo", Value::Null),
        ("pullRequest", Value::Null),
    ] {
        let (initial, mut detail) = overflowing()?;
        set(&mut detail, &format!("/data/r0/{field}"), value)?;
        if field == "pullRequest/headRefOid" {
            set(
                &mut detail,
                "/data/r0/pullRequest/commits/nodes/0/commit/oid",
                json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            )?;
        }
        let result = Recording::new([initial, detail, page(1, true)?]).collect(2, true)?;
        assert_eq!(result.pull_requests().len(), 1, "{field}");
        assert_eq!(result.tickets().len(), 2);
        assert_eq!(result.api_consumption().consumed(), 6);
        assert!(
            matches!(result.partial_errors().first().map(agent_supervisor_domain::PartialError::scope),Some(PartialErrorScope::PullRequest{number,..}) if number.get()==41)
        );
    }
    Ok(())
}

#[test]
fn low_quota_stops_before_details_continuations_and_unvisited_repositories() -> TestResult {
    for pending in ["detail", "issues", "pullRequests", "none"] {
        let mut initial = if pending == "detail" {
            overflowing()?.0
        } else {
            page(0, true)?
        };
        if matches!(pending, "issues" | "pullRequests") {
            next(&mut initial, pending, &json!("next"))?;
        }
        set(&mut initial, "/data/rateLimit/remaining", json!(999))?;
        let recording = Recording::new([initial]);
        let result = recording.collect(2, true)?;
        assert!(is_rate_limit_skipped(&result));
        assert_eq!(recording.requests.borrow().len(), 1);
        assert_eq!(result.api_consumption().consumed(), 2);
        assert_eq!(result.api_consumption().remaining(), Some(999));
        assert_eq!(result.tickets().is_empty(), pending == "issues");
        assert_eq!(
            result.pull_requests().is_empty(),
            matches!(pending, "detail" | "pullRequests")
        );
        let previous = Recording::new([page(0, true)?, page(1, true)?]).collect(2, true)?;
        let scopes = agent_supervisor_runtime::run::DegradedScopes::from_adapter_result(&result);
        for ticket in previous.tickets() {
            assert_eq!(
                scopes.covers_ticket(ticket.tracker(), ticket.id(), Some(ticket)),
                pending == "issues" || ticket.id().as_str() == "ticket-1"
            );
        }
    }
    Ok(())
}
