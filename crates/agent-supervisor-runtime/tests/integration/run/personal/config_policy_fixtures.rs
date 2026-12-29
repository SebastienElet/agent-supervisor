use std::{error::Error, fs, path::Path};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion,
    ConsumptionUnit, Forge, NonEmptyText, PullRequest, PullRequestInput, PullRequestNumber,
    PullRequestState, RepositoryId, SCHEMA_VERSION, Ticket,
};
use agent_supervisor_runtime::run::{RunPolicies, sources::RunSources};

use crate::runtime_support::{adapter::StaticAdapter, sha, ts};

use super::{
    super::{adapter_result, ci_done, comment},
    linear_run_result, linear_ticket,
};

fn pr_for_forge(
    forge: Forge,
    repo: &str,
    number: u64,
    at: &str,
    conclusion: Option<CiConclusion>,
) -> Result<PullRequest, Box<dyn Error>> {
    let ci_runs = match conclusion {
        Some(conclusion) => vec![ci_done("check-1", "CI", 1, conclusion, at)?],
        None => Vec::new(),
    };
    Ok(PullRequest::new(PullRequestInput {
        forge,
        repository: RepositoryId::parse(repo)?,
        number: PullRequestNumber::new(number)?,
        title: NonEmptyText::parse(format!("{repo}#{number}"))?,
        source_branch: None,
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: sha('a')?,
        merge_commit_sha: None,
        author: ActorId::parse("acme-user")?,
        updated_at: ts(at)?,
        ci_runs,
        reviews: Vec::new(),
        requested_reviewers: None,
        reviewer_assignments: None,
        review_viewer: None,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?)
}

fn bitbucket_adapter_result(
    collected_at: &str,
    pull_requests: Vec<PullRequest>,
) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Bitbucket,
        collected_at: ts(collected_at)?,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 1, None, None, None)?,
        pull_requests,
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    })?)
}

fn linear_ticket_with_key(
    id: &str,
    key: &str,
    updated_at: &str,
    comment_at: Option<(&str, &str)>,
) -> Result<Ticket, Box<dyn Error>> {
    let comments = match comment_at {
        Some((cid, at)) => vec![comment(cid, "reviewer", at)?],
        None => Vec::new(),
    };
    linear_ticket(
        id,
        key,
        &format!("Ticket {key}"),
        "todo",
        updated_at,
        vec!["acme-user".into()],
        comments,
    )
}

pub(super) fn load_mixed_policy_config(root: &Path) -> Result<RunPolicies, Box<dyn Error>> {
    let config_path = root.join("config.toml");
    fs::write(
        &config_path,
        r#"version = 1

[caps]
new_starts_per_pass = 3
active_per_repo = 2

[linear]
team = "ENG"

[linear.targets]
"ENG-10" = ["acme/bb-dispatch"]
"ENG-20" = ["acme/bb-observe"]

[contexts.main.repositories."acme/gh-observe"]
forge = "github"
policy = "observe"

[contexts.main.repositories."acme/gh-dispatch"]
forge = "github"
policy = "trusted"
user = "acme-user"

[contexts.main.repositories."acme/bb-dispatch"]
forge = "bitbucket"
policy = "assigned"
user = "acme-user"

[contexts.main.repositories."acme/bb-observe"]
forge = "bitbucket"
policy = "observe"
"#,
    )?;
    let sources = RunSources::load_file(&config_path)?;
    Ok(RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    })
}

pub(super) fn mixed_forge_adapters(
    base_at: &str,
    at: &str,
    with_events: bool,
) -> Result<(StaticAdapter, StaticAdapter, StaticAdapter), Box<dyn Error>> {
    let conclusion = with_events.then_some(CiConclusion::Failure);
    let gh = StaticAdapter::ok(adapter_result(
        at,
        vec![
            pr_for_forge(Forge::Github, "acme/gh-observe", 1, at, conclusion)?,
            pr_for_forge(Forge::Github, "acme/gh-dispatch", 2, at, conclusion)?,
            pr_for_forge(Forge::Github, "acme/bb-dispatch", 9, at, conclusion)?,
        ],
        Vec::new(),
        Vec::new(),
    )?);
    let bb = StaticAdapter::ok(bitbucket_adapter_result(
        at,
        vec![
            pr_for_forge(Forge::Bitbucket, "acme/bb-dispatch", 3, at, conclusion)?,
            pr_for_forge(Forge::Bitbucket, "acme/bb-observe", 4, at, conclusion)?,
        ],
    )?);
    let lin = StaticAdapter::ok(linear_run_result(
        at,
        vec![
            linear_ticket_with_key(
                "lin-10",
                "ENG-10",
                base_at,
                with_events.then_some(("c-10", at)),
            )?,
            linear_ticket_with_key(
                "lin-20",
                "ENG-20",
                base_at,
                with_events.then_some(("c-20", at)),
            )?,
        ],
    )?);
    Ok((gh, bb, lin))
}
