use std::error::Error;

use agent_supervisor_collect::github::{
    GhCliTransport, GithubRepo, GraphqlRequest, GraphqlTransport, build_graphql_request,
    parse_graphql_response,
};
use agent_supervisor_domain::{CommitSha, RepositoryId, Timestamp};
use agent_supervisor_forge::{
    cleanup::CleanupPullRequestSummary,
    dispatch::{DispatchForgePort, GithubDispatchAdapter},
};
use agent_supervisor_process::command::SystemJsonCommandRunner;
use serde_json::{Map, Value};

use crate::{
    FIXED_TS, TIMEOUT, TestResult, assert_helps, assert_invalid_flag_fails, gh_repo_slug, opt_in,
    ptr_array, ptr_str, ptr_u64, run_json, run_words, short_sha_prefix,
};

const GH_PAGE_QUERY: &str = "query($owner:String!,$name:String!,$after:String){ repository(owner:$owner,name:$name){ pullRequests(first:1,after:$after,states:[MERGED],orderBy:{field:UPDATED_AT,direction:DESC}){ nodes{ number headRefOid } pageInfo{ hasNextPage endCursor } } } }";

fn gh_pr_page(
    transport: &GhCliTransport,
    repo: &GithubRepo,
    after: Option<&str>,
) -> Result<Value, Box<dyn Error>> {
    let mut variables = Map::from_iter([
        ("owner".to_owned(), Value::from(repo.owner())),
        ("name".to_owned(), Value::from(repo.name())),
    ]);
    if let Some(cursor) = after {
        variables.insert("after".to_owned(), Value::from(cursor));
    }
    let response = transport.execute(&GraphqlRequest {
        query: GH_PAGE_QUERY.to_owned(),
        variables,
    })?;
    assert_eq!(response.status_code, 200);
    Ok(serde_json::from_str(&response.body)?)
}

#[test]
#[ignore = "opt-in: AGENT_SUPERVISOR_CONTRACT_TESTS=1"]
fn gh_graphql_pagination_and_full_sha_contract() -> TestResult {
    if !opt_in() {
        return Ok(());
    }
    assert_invalid_flag_fails("gh", "pr list")?;
    assert_helps(
        "gh",
        &[
            ("api", "--include --input --hostname"),
            ("pr list", "--repo --state --head --limit --json"),
            ("issue view", "--repo --json stateReason"),
        ],
    )?;

    let slug = gh_repo_slug();
    let repo = GithubRepo::parse(&slug)?;
    let transport = GhCliTransport::new(TIMEOUT);
    let request = build_graphql_request(std::slice::from_ref(&repo), true)?;
    let response = transport.execute(&request)?;
    assert_eq!(response.status_code, 200);
    let parsed = parse_graphql_response(
        std::slice::from_ref(&repo),
        &response,
        Timestamp::parse(FIXED_TS)?,
    )?;
    assert!(parsed.api_consumption().limit().is_some());

    let page1 = gh_pr_page(&transport, &repo, None)?;
    let pr1 = ptr_u64(&page1, "/data/repository/pullRequests/nodes/0/number")?;
    let sha1 = CommitSha::parse(ptr_str(
        &page1,
        "/data/repository/pullRequests/nodes/0/headRefOid",
    )?)?;
    if page1
        .pointer("/data/repository/pullRequests/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        == Some(true)
    {
        let cursor = ptr_str(&page1, "/data/repository/pullRequests/pageInfo/endCursor")?;
        let page2 = gh_pr_page(&transport, &repo, Some(cursor))?;
        assert_ne!(
            pr1,
            ptr_u64(&page2, "/data/repository/pullRequests/nodes/0/number")?
        );
    }

    let list_out = run_words(
        "gh",
        &format!(
            "pr list --repo {slug} --state merged --limit 1 --json number,state,isDraft,author,headRefName,headRefOid,isCrossRepository"
        ),
    )?;
    let summaries: Vec<CleanupPullRequestSummary> = serde_json::from_str(&list_out.stdout)?;
    assert!(!summaries.is_empty());

    let short = short_sha_prefix(&sha1)?;
    let commit = run_json("gh", &format!("api repos/{slug}/commits/{short}"))?;
    assert_eq!(CommitSha::parse(ptr_str(&commit, "/sha")?)?, sha1);
    Ok(())
}

#[test]
#[ignore = "opt-in: AGENT_SUPERVISOR_CONTRACT_TESTS=1"]
fn gh_actions_in_progress_and_check_run_contract() -> TestResult {
    if !opt_in() {
        return Ok(());
    }
    assert_helps(
        "gh",
        &[
            ("run view", "--repo --job --log-failed --json headSha"),
            ("run list", "--status --limit --json"),
        ],
    )?;
    assert_invalid_flag_fails("gh", "run view")?;

    let slug = gh_repo_slug();
    let repo_id = RepositoryId::parse(&slug)?;
    let active_runs = run_json(
        "gh",
        &format!(
            "run list --repo {slug} --status in_progress --limit 5 --json databaseId,status,headSha"
        ),
    )?;
    let _active_arr = ptr_array(&active_runs, "")?;

    let recent = run_json(
        "gh",
        &format!("run list --repo {slug} --limit 5 --json databaseId,status,conclusion,headSha"),
    )?;
    let head_sha = CommitSha::parse(ptr_str(&recent, "/0/headSha")?)?;
    let checks = run_json(
        "gh",
        &format!("api repos/{slug}/commits/{head_sha}/check-runs?per_page=5"),
    )?;
    let check_id = ptr_u64(&checks, "/check_runs/0/id")?;
    let runner = SystemJsonCommandRunner { timeout: TIMEOUT };
    let dispatch = GithubDispatchAdapter { commands: &runner };
    let evidence = dispatch.view_check_run(&repo_id, head_sha.as_str(), &check_id.to_string())?;
    assert_eq!(evidence.head_sha.as_deref(), Some(head_sha.as_str()));
    assert!(evidence.status.is_some());

    if let Ok(run_id) = ptr_u64(&active_runs, "/0/databaseId") {
        let detail = run_json(
            "gh",
            &format!("run view {run_id} --repo {slug} --json status,jobs"),
        )?;
        if detail.get("status").and_then(Value::as_str) == Some("in_progress")
            && let Ok(job_id) = ptr_u64(&detail, "/jobs/0/databaseId")
        {
            let url = format!("https://github.com/{slug}/actions/runs/{run_id}/job/{job_id}");
            assert!(
                dispatch
                    .view_failed_check_logs(&repo_id, &job_id.to_string(), Some(&url))?
                    .is_none()
            );
        }
    }
    Ok(())
}
