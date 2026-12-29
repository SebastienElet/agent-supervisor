use std::error::Error;

use agent_supervisor_collect::{
    bitbucket::{BktCliTransport, BktTransport},
    linear::{LinearCliTransport, LinearRequest, LinearTransport, parse_response},
};
use agent_supervisor_domain::{CommitSha, Timestamp};
use serde_json::{Value, json};

use crate::{
    FIXED_TS, TIMEOUT, TestResult, assert_helps, assert_invalid_flag_fails, env_value, opt_in,
    ptr_array, ptr_str, run_words, short_sha_prefix,
};

const LINEAR_PAGE_QUERY: &str = "query SupervisorLinearContract($filter: IssueFilter!, $after: String) { issues(first: 1, after: $after, filter: $filter, orderBy: updatedAt) { nodes { id identifier title updatedAt createdAt priority creator { id } assignee { id } state { type name } attachments(first: 5) { nodes { url metadata } pageInfo { hasNextPage endCursor } } inverseRelations(first: 5) { nodes { type issue { id identifier state { type } attachments(first: 5) { nodes { url metadata } pageInfo { hasNextPage endCursor } } } } pageInfo { hasNextPage endCursor } } labels(first: 20) { nodes { name } pageInfo { hasNextPage } } comments(first: 100) { nodes { id user { id } createdAt updatedAt } pageInfo { hasNextPage } } } pageInfo { hasNextPage endCursor } } }";

fn linear_page(
    transport: &LinearCliTransport,
    workspace: Option<String>,
    after: Option<&str>,
) -> Result<String, Box<dyn Error>> {
    let filter = json!({ "state": { "type": { "nin": ["completed", "canceled"] } } });
    let variables = after.map_or_else(
        || json!({ "filter": filter }),
        |cursor| json!({ "filter": filter, "after": cursor }),
    );
    let response = transport.execute(&LinearRequest {
        query: LINEAR_PAGE_QUERY.to_owned(),
        variables,
        workspace,
    })?;
    assert_eq!(response.status_code, 200);
    Ok(response.body)
}

#[test]
#[ignore = "opt-in: AGENT_SUPERVISOR_CONTRACT_TESTS=1"]
fn bkt_cli_flags_and_optional_live_contract() -> TestResult {
    if !opt_in() {
        return Ok(());
    }
    assert_helps(
        "bkt",
        &[("api", "<path> --method --context --input --param")],
    )?;
    assert_invalid_flag_fails("bkt", "api")?;
    let _contexts = run_words("bkt", "context list")?;

    let Some(repo) = env_value("AGENT_SUPERVISOR_CONTRACT_BKT_REPO") else {
        return Ok(());
    };
    let transport =
        BktCliTransport::new(TIMEOUT, env_value("AGENT_SUPERVISOR_CONTRACT_BKT_CONTEXT"));
    let user: Value = serde_json::from_str(&transport.get("/user")?)?;
    let _uuid = ptr_str(&user, "/uuid")?;

    let page: Value = serde_json::from_str(&transport.get(&format!(
        "/repositories/{repo}/pullrequests?state=OPEN&pagelen=1"
    ))?)?;
    assert!(ptr_array(&page, "/values")?.len() <= 1);
    if let Ok(raw_hash) = ptr_str(&page, "/values/0/source/commit/hash") {
        let lookup = match CommitSha::parse(raw_hash) {
            Ok(full) => short_sha_prefix(&full)?.to_owned(),
            Err(_) => raw_hash.to_owned(),
        };
        let commit: Value = serde_json::from_str(
            &transport.get(&format!("/repositories/{repo}/commit/{lookup}"))?,
        )?;
        assert!(
            CommitSha::parse(ptr_str(&commit, "/hash")?)?
                .as_str()
                .starts_with(&lookup)
        );
    }
    Ok(())
}

#[test]
#[ignore = "opt-in: AGENT_SUPERVISOR_CONTRACT_TESTS=1"]
fn linear_cli_graphql_and_pagination_contract() -> TestResult {
    if !opt_in() {
        return Ok(());
    }
    assert_helps(
        "linear",
        &[("api", "--variables-json --no-input --workspace --paginate")],
    )?;
    assert_invalid_flag_fails("linear", "api")?;

    let workspace = env_value("AGENT_SUPERVISOR_CONTRACT_LINEAR_WORKSPACE");
    let transport = LinearCliTransport::new(TIMEOUT);
    let body1 = linear_page(&transport, workspace.clone(), None)?;
    let _parsed = parse_response(&body1, Timestamp::parse(FIXED_TS)?)?;
    let p1: Value = serde_json::from_str(&body1)?;
    assert!(
        p1.get("errors")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
    );
    assert!(ptr_array(&p1, "/data/issues/nodes")?.len() <= 1);

    if p1
        .pointer("/data/issues/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        == Some(true)
    {
        let cursor = ptr_str(&p1, "/data/issues/pageInfo/endCursor")?;
        let p2: Value = serde_json::from_str(&linear_page(&transport, workspace, Some(cursor))?)?;
        assert_ne!(
            p1.pointer("/data/issues/nodes/0/id")
                .and_then(Value::as_str),
            p2.pointer("/data/issues/nodes/0/id")
                .and_then(Value::as_str)
        );
    }
    Ok(())
}
