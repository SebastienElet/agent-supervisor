use std::{env, error::Error, process::Command, time::Duration};

use agent_supervisor_collect::{
    bitbucket::{BktCliTransport, BktTransport},
    github::{
        GhCliTransport, GithubRepo, GraphqlRequest, GraphqlTransport, build_graphql_request,
        parse_graphql_response,
    },
    linear::{LinearCliTransport, LinearRequest, LinearTransport, parse_response},
};
use agent_supervisor_domain::{CommitSha, RepositoryId, Timestamp};
use agent_supervisor_forge::{
    cleanup::CleanupPullRequestSummary,
    dispatch::{DispatchForgePort, GithubDispatchAdapter},
};
use agent_supervisor_process::{
    command::{CommandOutput, SystemJsonCommandRunner, execute_command},
    herdr::{
        HerdrCliAdapter, HerdrControlPort, HerdrWorkspacePort, SystemHerdrWorkspaceAdapter,
        parse_snapshot_str,
    },
    route::{
        CandidateStatus, CodexbarRunner, GuardWindow, Provider, SystemCodexbarRunner,
        route_with_provider_pools,
    },
    usage::{GrokBotUsageProbe, parse_grok_bot_usage, read_grok_bot_usage},
};
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn Error>>;

const CONTRACT_ENV: &str = "AGENT_SUPERVISOR_CONTRACT_TESTS";
const DEFAULT_GH_REPO: &str = "SebastienElet/agent-supervisor";
const TIMEOUT: Duration = Duration::from_secs(20);
const FIXED_TS: &str = "2026-12-28T12:00:00Z";
const GH_PAGE_QUERY: &str = "query($owner:String!,$name:String!,$after:String){ repository(owner:$owner,name:$name){ pullRequests(first:1,after:$after,states:[MERGED],orderBy:{field:UPDATED_AT,direction:DESC}){ nodes{ number headRefOid } pageInfo{ hasNextPage endCursor } } } }";
const LINEAR_PAGE_QUERY: &str = "query SupervisorLinearContract($filter: IssueFilter!, $after: String) { issues(first: 1, after: $after, filter: $filter, orderBy: updatedAt) { nodes { id identifier title updatedAt createdAt priority creator { id } assignee { id } state { type name } attachments(first: 5) { nodes { url metadata } pageInfo { hasNextPage endCursor } } inverseRelations(first: 5) { nodes { type issue { id identifier state { type } attachments(first: 5) { nodes { url metadata } pageInfo { hasNextPage endCursor } } } } pageInfo { hasNextPage endCursor } } labels(first: 20) { nodes { name } pageInfo { hasNextPage } } comments(first: 100) { nodes { id user { id } createdAt updatedAt } pageInfo { hasNextPage } } } pageInfo { hasNextPage endCursor } } }";

fn opt_in() -> bool {
    env::var(CONTRACT_ENV).as_deref() == Ok("1")
}

fn env_value(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn gh_repo_slug() -> String {
    env_value("AGENT_SUPERVISOR_CONTRACT_GH_REPO").unwrap_or_else(|| DEFAULT_GH_REPO.to_owned())
}

fn run_words(program: &str, args: &str) -> Result<CommandOutput, Box<dyn Error>> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let out = execute_command(Command::new(program).args(&tokens), TIMEOUT)?;
    if out.exit_code != Some(0) {
        return Err(format!(
            "`{program} {args}` exited {:?}: {}",
            out.exit_code,
            out.stderr.trim()
        )
        .into());
    }
    Ok(out)
}

fn run_json(program: &str, args: &str) -> Result<Value, Box<dyn Error>> {
    Ok(serde_json::from_str(&run_words(program, args)?.stdout)?)
}

fn ptr_str<'a>(value: &'a Value, path: &str) -> Result<&'a str, Box<dyn Error>> {
    value
        .pointer(path)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing string at `{path}`").into())
}

fn ptr_u64(value: &Value, path: &str) -> Result<u64, Box<dyn Error>> {
    value
        .pointer(path)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("missing u64 at `{path}`").into())
}

fn ptr_array<'a>(value: &'a Value, path: &str) -> Result<&'a Vec<Value>, Box<dyn Error>> {
    value
        .pointer(path)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("missing array at `{path}`").into())
}

fn assert_invalid_flag_fails(program: &str, sub: &str) -> TestResult {
    let mut args: Vec<&str> = sub.split_whitespace().collect();
    args.push("--agent-supervisor-invalid-flag");
    let out = execute_command(Command::new(program).args(&args), TIMEOUT)?;
    assert_ne!(out.exit_code, Some(0), "`{program}` accepted invalid flag");
    Ok(())
}

fn assert_helps(program: &str, checks: &[(&str, &str)]) -> TestResult {
    for &(sub, tokens) in checks {
        let out = run_words(program, &format!("{sub} --help"))?;
        let help = format!("{}\n{}", out.stdout, out.stderr);
        for token in tokens.split_whitespace() {
            assert!(
                help.contains(token),
                "`{program} {sub}` missing `{token}`:\n{help}"
            );
        }
    }
    Ok(())
}

fn short_sha_prefix(sha: &CommitSha) -> Result<&str, Box<dyn Error>> {
    let short = sha.as_str().get(..12).ok_or("SHA shorter than 12 chars")?;
    assert!(CommitSha::parse(short).is_err());
    Ok(short)
}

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
fn herdr_workspace_close_and_command_flags_contract() -> TestResult {
    if !opt_in() {
        return Ok(());
    }
    let close_help = run_words("herdr", "workspace close --help")?;
    assert!(
        close_help
            .stdout
            .contains("Usage: herdr workspace close <workspace_id>")
    );
    assert!(!close_help.stdout.contains("--workspace"));
    assert_invalid_flag_fails("herdr", "workspace close")?;

    assert_helps(
        "herdr",
        &[
            (
                "pane read",
                "--source recent-unwrapped --lines --format text",
            ),
            (
                "worktree create",
                "--cwd --branch --base --label --no-focus",
            ),
            ("worktree open", "--cwd --branch --path --label --no-focus"),
            ("worktree remove", "--workspace"),
            ("agent start", "--kind --pane --timeout"),
            ("agent prompt", "--wait --until --timeout"),
            ("agent focus", "<target>"),
        ],
    )
}

#[test]
#[ignore = "opt-in: AGENT_SUPERVISOR_CONTRACT_TESTS=1"]
fn herdr_snapshot_json_contract() -> TestResult {
    if !opt_in() {
        return Ok(());
    }
    let output = run_words("herdr", "api snapshot")?;
    assert!(output.stderr.is_empty(), "stderr: {}", output.stderr);
    let raw: Value = serde_json::from_str(&output.stdout)?;
    assert_eq!(ptr_str(&raw, "/result/type")?, "session_snapshot");
    let _id = ptr_str(&raw, "/id")?;
    for field in ["workspaces", "tabs", "panes", "layouts", "agents"] {
        let _arr = ptr_array(&raw, &format!("/result/snapshot/{field}"))?;
    }

    let parsed = parse_snapshot_str(&output.stdout)?;
    assert!(parsed.protocol().get() >= 1);

    let runner = SystemJsonCommandRunner { timeout: TIMEOUT };
    let dispatch = HerdrCliAdapter { commands: &runner }.snapshot()?;
    let summaries = SystemHerdrWorkspaceAdapter { timeout: TIMEOUT }.list_workspaces()?;
    assert_eq!(
        u64::try_from(dispatch.workspaces.len())?,
        parsed.counters().workspaces
    );
    assert_eq!(
        u64::try_from(summaries.len())?,
        parsed.counters().workspaces
    );
    Ok(())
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

#[test]
#[ignore = "opt-in: AGENT_SUPERVISOR_CONTRACT_TESTS=1"]
fn codexbar_usage_and_guard_contract() -> TestResult {
    if !opt_in() {
        return Ok(());
    }
    assert_helps(
        "codexbar",
        &[
            ("usage", "--provider --json"),
            ("guard", "--provider --window --min-remaining --json"),
        ],
    )?;
    assert_invalid_flag_fails("codexbar", "usage")?;

    let runner = SystemCodexbarRunner::new().with_timeout(TIMEOUT);
    let cursor = runner.run_usage(Provider::Cursor)?;
    assert_eq!(cursor.exit_code, Some(0));
    let _grok = parse_grok_bot_usage(&cursor.stdout)?;
    assert!(matches!(
        read_grok_bot_usage(&runner),
        GrokBotUsageProbe::Available(_)
    ));

    let decision = route_with_provider_pools(&runner, |_| true);
    assert_eq!(decision.evaluations.len(), 3);
    for eval in &decision.evaluations {
        assert_ne!(
            eval.status,
            CandidateStatus::Unavailable,
            "codexbar failed for `{}`: {:?}",
            eval.provider,
            eval.reason
        );
        assert!(!eval.windows.is_empty());
    }

    let guard = runner.run_guard(Provider::Codex, GuardWindow::Weekly)?;
    assert!(matches!(guard.exit_code, Some(0 | 1 | 69)));
    if matches!(guard.exit_code, Some(0 | 1)) {
        let payload: Value = serde_json::from_str(&guard.stdout)?;
        assert_eq!(ptr_str(&payload, "/provider")?, "codex");
        assert_eq!(ptr_str(&payload, "/window")?, "weekly");
        let _decision = ptr_str(&payload, "/decision")?;
        assert!(
            payload
                .get("remainingPercent")
                .and_then(Value::as_f64)
                .is_some()
        );
    }
    Ok(())
}
