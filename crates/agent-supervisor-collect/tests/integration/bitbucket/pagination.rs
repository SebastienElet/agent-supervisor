use super::*;

const CLOUD_PRS_PAGE1: &str = "/repositories/acme/service/pullrequests?state=OPEN&pagelen=50";

fn cloud_pr(id: u64, sha: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "title": format!("PR #{id}"),
        "state": "OPEN",
        "draft": false,
        "source": { "commit": { "hash": sha } },
        "author": { "uuid": "{alice}" },
        "updated_on": "2026-12-16T11:00:00Z"
    })
}

fn empty_pr_details(
    responses: &mut serde_json::Map<String, serde_json::Value>,
    repo: &str,
    id: u64,
    sha: &str,
) {
    responses.insert(
        format!("/repositories/{repo}/commit/{sha}/statuses?pagelen=100"),
        serde_json::json!({ "values": [] }),
    );
    responses.insert(
        format!("/repositories/{repo}/pullrequests/{id}/comments?pagelen=100"),
        serde_json::json!({ "values": [] }),
    );
    responses.insert(
        format!("/repositories/{repo}/pullrequests/{id}/tasks?pagelen=100"),
        serde_json::json!({ "values": [] }),
    );
    responses.insert(
        format!("/repositories/{repo}/pipelines?target.commit.hash={sha}&pagelen=100"),
        serde_json::json!({ "values": [] }),
    );
}

#[test]
fn cloud_repository_pullrequests_use_pagelen_50_and_collect_over_50_prs_across_pages()
-> Result<(), Box<dyn Error>> {
    let page2 = format!("{CLOUD_PRS_PAGE1}&page=2");
    let mut responses = serde_json::Map::new();
    let mut first_page = Vec::with_capacity(50);
    let mut second_page = Vec::with_capacity(2);
    for id in 1..=52_u64 {
        let sha = format!("{id:040x}");
        empty_pr_details(&mut responses, "acme/service", id, &sha);
        if id <= 50 {
            first_page.push(cloud_pr(id, &sha));
        } else {
            second_page.push(cloud_pr(id, &sha));
        }
    }
    responses.insert(
        CLOUD_PRS_PAGE1.to_owned(),
        serde_json::json!({
            "values": first_page,
            "next": format!("https://api.bitbucket.org/2.0{page2}")
        }),
    );
    responses.insert(
        page2.clone(),
        serde_json::json!({
            "values": second_page,
            "next": null
        }),
    );

    let transport = FixtureTransport {
        responses: serde_json::Value::Object(responses),
        calls: RefCell::new(Vec::new()),
    };
    let large_budget = config()?.with_polling(3600, 1000, 300)?;
    let result = digest_bitbucket(
        &large_budget,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &transport,
    )?;
    assert!(!result.is_partial(), "{:?}", result.partial_errors());
    assert_eq!(result.pull_requests().len(), 52);
    assert_eq!(result.api_consumption().consumed(), 2 + 52 * 4);
    let calls = transport.calls.borrow();
    assert_eq!(calls.first().map(String::as_str), Some(CLOUD_PRS_PAGE1));
    assert_eq!(calls.get(1).map(String::as_str), Some(page2.as_str()));
    Ok(())
}

#[test]
fn cloud_discovery_pullrequests_use_pagelen_50_and_follow_next_pages() -> Result<(), Box<dyn Error>>
{
    let sha1 = "1111111111111111111111111111111111111111";
    let sha2 = "2222222222222222222222222222222222222222";
    let disc1 = "/workspaces/acme/pullrequests/%7Buser-id%7D?state=OPEN&pagelen=50";
    let disc2 = "/workspaces/acme/pullrequests/%7Buser-id%7D?pagelen=50&state=OPEN&page=2";
    let mut responses = serde_json::Map::new();
    responses.insert(
        "/user".to_owned(),
        serde_json::json!({ "uuid": "{user-id}" }),
    );
    responses.insert(
        "/user/workspaces?pagelen=100".to_owned(),
        serde_json::json!({ "values": [{ "workspace": { "slug": "acme" } }] }),
    );
    responses.insert(
        disc1.to_owned(),
        serde_json::json!({
            "values": [{
                "state": "OPEN",
                "author": { "uuid": "{user-id}" },
                "destination": { "repository": { "full_name": "acme/service" } }
            }],
            "next": "https://api.bitbucket.org/2.0/workspaces/acme/pullrequests/{user-id}?pagelen=50&state=OPEN&page=2"
        }),
    );
    responses.insert(
        disc2.to_owned(),
        serde_json::json!({
            "values": [{
                "state": "OPEN",
                "author": { "uuid": "{user-id}" },
                "destination": { "repository": { "full_name": "acme/web" } }
            }]
        }),
    );
    responses.insert(
        CLOUD_PRS_PAGE1.to_owned(),
        serde_json::json!({ "values": [cloud_pr(1, sha1)] }),
    );
    responses.insert(
        "/repositories/acme/web/pullrequests?state=OPEN&pagelen=50".to_owned(),
        serde_json::json!({ "values": [cloud_pr(2, sha2)] }),
    );
    empty_pr_details(&mut responses, "acme/service", 1, sha1);
    empty_pr_details(&mut responses, "acme/web", 2, sha2);

    let transport = FixtureTransport {
        responses: serde_json::Value::Object(responses),
        calls: RefCell::new(Vec::new()),
    };
    let config = BitbucketConfig::cloud_sources(Vec::new(), true)?;
    let result = digest_bitbucket(
        &config,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &transport,
    )?;
    assert!(!result.is_partial(), "{:?}", result.partial_errors());
    assert_eq!(result.pull_requests().len(), 2);
    let calls = transport.calls.borrow();
    assert!(calls.iter().any(|path| path == disc1));
    assert!(calls.iter().any(|path| path == disc2));
    Ok(())
}

#[test]
fn cloud_pullrequest_pagination_rejects_untrusted_mismatched_and_malformed_next_links()
-> Result<(), Box<dyn Error>> {
    for bad_next in [
        serde_json::json!(
            "https://untrusted.invalid/2.0/repositories/acme/service/pullrequests?page=2"
        ),
        serde_json::json!(
            "http://api.bitbucket.org/2.0/repositories/acme/service/pullrequests?page=2"
        ),
        serde_json::json!(
            "https://api.bitbucket.org/2.0/repositories/acme/other/pullrequests?page=2"
        ),
        serde_json::json!(
            "https://api.bitbucket.org/2.0//repositories/acme/service/pullrequests?page=2"
        ),
        serde_json::json!("https://api.bitbucket.org/2.0/more"),
        serde_json::json!("https://api.bitbucket.org/2.0/repositories/acme/service/pullrequests"),
        serde_json::json!(
            "https://api.bitbucket.org/2.0/repositories/acme/service/pullrequests?page=2#frag"
        ),
        serde_json::json!(
            "https://api.bitbucket.org/2.0/repositories/acme/service/pullrequests?page=2 bad"
        ),
        serde_json::json!(
            "https://api.bitbucket.org/2.0/repositories/acme/service%ZZ/pullrequests?page=2"
        ),
        serde_json::json!(""),
        serde_json::json!(123),
        serde_json::json!(format!("https://api.bitbucket.org/2.0{CLOUD_PRS_PAGE1}")),
    ] {
        let responses = serde_json::json!({
            CLOUD_PRS_PAGE1: {
                "values": [],
                "next": bad_next
            }
        });
        let transport = FixtureTransport {
            responses,
            calls: RefCell::new(Vec::new()),
        };
        let result = collect(&transport)?;
        assert!(result.is_partial(), "expected partial for next={bad_next}");
        assert_eq!(
            transport.calls.borrow().as_slice(),
            &[CLOUD_PRS_PAGE1],
            "unexpected follow-up request for next={bad_next}"
        );
    }
    Ok(())
}

#[test]
fn cloud_pullrequest_pagination_rejects_cycles_on_subsequent_pages() -> Result<(), Box<dyn Error>> {
    let page2 = format!("{CLOUD_PRS_PAGE1}&page=2");
    for cycle_target in [CLOUD_PRS_PAGE1, page2.as_str()] {
        let transport = FixtureTransport {
            responses: serde_json::json!({
                CLOUD_PRS_PAGE1: {
                    "values": [],
                    "next": format!("https://api.bitbucket.org/2.0{page2}")
                },
                page2.clone(): {
                    "values": [],
                    "next": format!("https://api.bitbucket.org/2.0{cycle_target}")
                }
            }),
            calls: RefCell::new(Vec::new()),
        };
        let result = collect(&transport)?;
        assert!(result.is_partial());
        assert_eq!(
            transport.calls.borrow().as_slice(),
            &[CLOUD_PRS_PAGE1, page2.as_str()]
        );
    }
    Ok(())
}

#[test]
fn cloud_pullrequest_pagination_allows_ten_pages_and_fails_closed_above_cap()
-> Result<(), Box<dyn Error>> {
    let mut exact_cap = serde_json::Map::new();
    for page in 1..=10_u64 {
        let path = if page == 1 {
            CLOUD_PRS_PAGE1.to_owned()
        } else {
            format!("{CLOUD_PRS_PAGE1}&page={page}")
        };
        let body = if page < 10 {
            serde_json::json!({
                "values": [],
                "next": format!("https://api.bitbucket.org/2.0{CLOUD_PRS_PAGE1}&page={}", page + 1)
            })
        } else {
            serde_json::json!({ "values": [] })
        };
        exact_cap.insert(path, body);
    }
    let exact_transport = FixtureTransport {
        responses: serde_json::Value::Object(exact_cap.clone()),
        calls: RefCell::new(Vec::new()),
    };
    let exact_result = collect(&exact_transport)?;
    assert!(
        !exact_result.is_partial(),
        "{:?}",
        exact_result.partial_errors()
    );
    assert_eq!(exact_transport.calls.borrow().len(), 10);

    exact_cap.insert(
        format!("{CLOUD_PRS_PAGE1}&page=10"),
        serde_json::json!({
            "values": [],
            "next": format!("https://api.bitbucket.org/2.0{CLOUD_PRS_PAGE1}&page=11")
        }),
    );
    exact_cap.insert(
        format!("{CLOUD_PRS_PAGE1}&page=11"),
        serde_json::json!({ "values": [] }),
    );
    let over_cap_transport = FixtureTransport {
        responses: serde_json::Value::Object(exact_cap),
        calls: RefCell::new(Vec::new()),
    };
    let over_cap_result = collect(&over_cap_transport)?;
    assert!(over_cap_result.is_partial());
    assert_eq!(over_cap_transport.calls.borrow().len(), 10);
    Ok(())
}

#[test]
fn cloud_pullrequest_pagination_enforces_budget_page_size_duplicates_and_page_errors()
-> Result<(), Box<dyn Error>> {
    let page2 = format!("{CLOUD_PRS_PAGE1}&page=2");
    let sha = "1111111111111111111111111111111111111111";

    let budget_transport = FixtureTransport {
        responses: serde_json::json!({
            CLOUD_PRS_PAGE1: {
                "values": [],
                "next": format!("https://api.bitbucket.org/2.0{page2}")
            }
        }),
        calls: RefCell::new(Vec::new()),
    };
    let tight_config = config()?.with_polling(600, 1000, 1)?;
    let budget_result = digest_bitbucket(
        &tight_config,
        None,
        Timestamp::parse("2026-12-16T12:00:00Z")?,
        &budget_transport,
    )?;
    assert!(budget_result.is_partial());
    assert_eq!(budget_transport.calls.borrow().len(), 1);

    let oversized: Vec<_> = (1..=51_u64).map(|id| cloud_pr(id, sha)).collect();
    let oversized_transport = FixtureTransport {
        responses: serde_json::json!({ CLOUD_PRS_PAGE1: { "values": oversized } }),
        calls: RefCell::new(Vec::new()),
    };
    assert!(collect(&oversized_transport)?.is_partial());

    let dup_transport = FixtureTransport {
        responses: serde_json::json!({
            CLOUD_PRS_PAGE1: {
                "values": [cloud_pr(7, sha)],
                "next": format!("https://api.bitbucket.org/2.0{page2}")
            },
            page2.clone(): {
                "values": [cloud_pr(7, sha)]
            }
        }),
        calls: RefCell::new(Vec::new()),
    };
    let dup_result = collect(&dup_transport)?;
    assert!(dup_result.is_partial());
    assert!(dup_result.pull_requests().is_empty());

    let missing_p2_transport = FixtureTransport {
        responses: serde_json::json!({
            CLOUD_PRS_PAGE1: {
                "values": [cloud_pr(1, sha)],
                "next": format!("https://api.bitbucket.org/2.0{page2}")
            }
        }),
        calls: RefCell::new(Vec::new()),
    };
    let missing_p2_result = collect(&missing_p2_transport)?;
    assert!(missing_p2_result.is_partial());
    assert!(missing_p2_result.pull_requests().is_empty());
    Ok(())
}
