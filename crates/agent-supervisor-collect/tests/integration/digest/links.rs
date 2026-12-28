use super::*;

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
        matches!(e.scope(), PartialErrorScope::GithubIssues {repository} if repository.as_str()=="acme/service")
            && e.code().map(agent_supervisor_domain::ErrorCode::as_str)
                == Some(GRAPHQL_ISSUES_PARTIAL_CODE)
    }));

    let reconciled = reconcile_snapshot(&previous, &current);
    assert!(
        reconciled.snapshot.pull_requests.is_empty(),
        "closed PRs must not be kept when only issues errored"
    );
    assert_eq!(
        reconciled.snapshot.tickets.len(),
        2,
        "previous tickets for the affected repository must be preserved when issues errored"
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
        let issue = body
            .pointer_mut("/data/r0/issues/nodes/0")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("issue")?;
        for field in [
            "assignees",
            "labels",
            "blockedBy",
            "projectItems",
            "issueFieldValues",
        ] {
            issue.insert(
                field.to_owned(),
                serde_json::json!({"pageInfo": {"hasNextPage": false}, "nodes": []}),
            );
        }
        issue.insert(
            "createdAt".to_owned(),
            serde_json::json!("2026-12-15T13:30:00Z"),
        );
        issue.insert("author".to_owned(), serde_json::json!({"login": "alice"}));
        issue.insert("closedByPullRequestsReferences".to_owned(), serde_json::json!({
                "pageInfo": {"hasNextPage": false},
                "nodes": [{"state": state, "number": 42, "repository": {"nameWithOwner": "acme-corp/service"}}],
            }));
        let result = parse_graphql_response(
            &repos,
            &RawGraphqlResponse {
                status_code: 200,
                body: body.to_string(),
            },
            Timestamp::parse("2026-12-15T14:00:00Z")?,
        )?;
        let ticket = result.tickets().first().ok_or("ticket")?;
        assert_eq!(ticket.has_open_pull_request(), in_progress);
        assert_eq!(
            ticket.scheduling().linked_pull_requests.len(),
            usize::from(matches!(state, "OPEN" | "MERGED"))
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
            .and_then(|request| request.variables.get("cursor")),
        Some(&serde_json::json!("next-page"))
    );
    Ok(())
}
