mod dispatch_and_isolation;
mod recovery_and_webhooks;

use std::{error::Error, fs, num::NonZeroU32, path::Path};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
    CiStatus, CommitSha, ConsumptionUnit, EventId, ExternalId, Forge, NonEmptyText, PullRequest,
    PullRequestInput, PullRequestKey, PullRequestNumber, PullRequestState, RepositoryId,
    SCHEMA_VERSION, SchedulingMetadata, Ticket, TicketInput, TicketKey, TicketState, Timestamp,
    Tracker,
};
use agent_supervisor_planning::budget::BudgetPolicy;
use agent_supervisor_runtime::run::{
    RunError, RunPolicies, RunReport, dispatch::WorkflowDispatcher, run_pass_with_planning,
    sources::RunSources,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, RunMode, StateStore,
};

use crate::dispatch::dispatch_support::{
    SHA, TestResult,
    harness::{Quota, StaticAdapter, TempRoot, dispatcher_with},
    multi_agent::MultiAgentCommands,
    now,
};

type DispatchRun = (
    StateStore,
    WorkflowDispatcher<MultiAgentCommands>,
    Result<RunReport, RunError>,
);

const WORK_REPO: &str = "acme-corp/service";
const PERSONAL_REPO: &str = "me/app";
const WORK_CHECKOUT: &str = "/tmp/work/service";
const PERSONAL_CHECKOUT: &str = "/tmp/personal/app";

fn multi_repo_commands(mappings: &[(&str, &str)]) -> MultiAgentCommands {
    MultiAgentCommands::with_checkouts(mappings, WORK_CHECKOUT)
}

fn github_ticket(
    repo: &str,
    number: u64,
    assignee: Option<&str>,
    updated_at: &Timestamp,
) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse(format!("{repo}-{number}"))?,
        key: TicketKey::parse(format!("{repo}#{number}"))?,
        title: NonEmptyText::parse(format!("Issue {number}"))?,
        state: TicketState::parse("open")?,
        updated_at: updated_at.clone(),
        coordinator: None,
        has_open_pull_request: false,
        comments: Vec::new(),
        scheduling: SchedulingMetadata {
            author: assignee.map(ToOwned::to_owned),
            assignees: assignee.into_iter().map(ToOwned::to_owned).collect(),
            labels: Vec::new(),
            created_at: Some(updated_at.clone()),
            complete: true,
            ..SchedulingMetadata::default()
        },
    })?)
}

fn github_adapter(at: &Timestamp, tickets: Vec<Ticket>) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: at.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            1,
            Some(4999),
            Some(5000),
            None,
        )?,
        partial_errors: Vec::new(),
        pull_requests: Vec::new(),
        tickets,
    })?)
}

fn write_prompt_fixtures(root: &Path) -> TestResult {
    fs::write(
        root.join("prompts/work-generic.md"),
        "WORK_GENERIC {{ticket.id}} in {{repo}}.",
    )?;
    fs::write(
        root.join("prompts/work-bot.md"),
        "WORK_BOT_PROMPT {{ticket.id}} in {{repo}}.",
    )?;
    fs::write(
        root.join("prompts/personal-generic.md"),
        "PERSONAL_GENERIC {{ticket.id}} in {{repo}}.",
    )?;
    fs::write(
        root.join("prompts/personal-bot.md"),
        "PERSONAL_BOT_PROMPT {{ticket.id}} in {{repo}}.",
    )?;
    Ok(())
}

fn workflow_definitions(personal_assigned: bool) -> String {
    let personal_when = if personal_assigned {
        "when = [\"assigned\"]\n"
    } else {
        ""
    };
    format!(
        r#"version = 1
skills = ["implement", "tdd"]

[caps]
active_agents = 4
open_tasks = 8
active_per_repo = 2
new_starts_per_pass = 3

[workflows.work_flow.steps.start]
on = ["ticket_ready"]
when = ["assigned"]
priority = 80
action = "agent"
prompt = "prompts/work-generic.md"
skills = ["implement"]
variables = ["repo", "ticket.id"]

[workflows.work_flow.steps.wait_ci]
on = ["ci_passed"]
priority = 0
action = "wait"

[workflows.personal_flow.steps.start]
on = ["ticket_ready"]
{personal_when}priority = 70
action = "agent"
prompt = "prompts/personal-generic.md"
skills = ["tdd"]
variables = ["repo", "ticket.id"]

[workflows.personal_flow.steps.ci_agent]
on = ["ci_passed"]
priority = 10
action = "agent"
prompt = "prompts/personal-generic.md"
skills = ["tdd"]
variables = ["repo", "ticket.id"]
"#
    )
}

fn two_context_config(personal_assigned: bool) -> String {
    format!(
        r#"{}
[contexts.work]
bot = "work-bot"
workflows = ["work_flow"]
[contexts.work.caps]
active_per_repo = 2

[contexts.work.repositories."{WORK_REPO}"]
forge = "github"
checkout = "{WORK_CHECKOUT}"
policy = "trusted"
user = "work-bot"
[contexts.work.repositories."{WORK_REPO}".bots."work-bot"]
permissions = ["publish"]
[contexts.work.repositories."{WORK_REPO}".bots."work-bot".steps.work_flow.start]
prompt = "prompts/work-bot.md"

[contexts.personal]
bot = "personal-bot"
workflows = ["personal_flow"]
[contexts.personal.caps]
active_per_repo = 1

[contexts.personal.repositories."{PERSONAL_REPO}"]
forge = "github"
checkout = "{PERSONAL_CHECKOUT}"
policy = "trusted"
user = "personal-bot"
[contexts.personal.repositories."{PERSONAL_REPO}".bots."personal-bot".steps.personal_flow.start]
prompt = "prompts/personal-bot.md"
"#,
        workflow_definitions(personal_assigned)
    )
}

fn load_configured_sources(
    label: &str,
    config_toml: &str,
) -> Result<(TempRoot, RunSources), Box<dyn Error>> {
    let tmp = TempRoot::new(&format!("dispatch-multi-ctx-{label}"))?;
    write_prompt_fixtures(tmp.path())?;
    fs::write(tmp.path().join("config.toml"), config_toml)?;
    let mut sources = RunSources::load_file(&tmp.path().join("config.toml"))?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    Ok((tmp, sources))
}

fn run_baseline_and_dispatch(
    tmp: &TempRoot,
    sources: &RunSources,
    mappings: &[(&str, &str)],
    at: Timestamp,
    tickets: Vec<Ticket>,
) -> Result<DispatchRun, Box<dyn Error>> {
    let store = StateStore::new(tmp.path().join("state"), RunMode::Live);
    let baseline_at = Timestamp::parse("2026-12-15T13:55:00Z")?;
    let empty_adapter = github_adapter(&baseline_at, Vec::new())?;
    let adapter = github_adapter(&at, tickets)?;
    let dispatcher = dispatcher_with(
        sources.dispatch.clone().ok_or("dispatch config")?,
        multi_repo_commands(mappings),
    );
    let policies = RunPolicies {
        planning: sources.planning.clone(),
        ..RunPolicies::default()
    };
    run_pass_with_planning(
        &store,
        baseline_at,
        &dispatcher.commands,
        &[&StaticAdapter(empty_adapter)],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let result = run_pass_with_planning(
        &store,
        at,
        &dispatcher.commands,
        &[&StaticAdapter(adapter)],
        &Quota,
        &dispatcher,
        &policies,
    );
    Ok((store, dispatcher, result))
}

fn make_ci_passed_decision(
    id: &str,
    repo: &str,
    number: u64,
    at: &Timestamp,
) -> Result<DecisionRecord, Box<dyn Error>> {
    let pr = PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: RepositoryId::parse(repo)?,
        number: PullRequestNumber::new(number)?,
        title: NonEmptyText::parse("PR")?,
        author: ActorId::parse("author")?,
        source_branch: None,
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse(SHA)?,
        merge_commit_sha: None,
        updated_at: at.clone(),
        ci_runs: vec![CiRun::new(
            ExternalId::parse(format!("ci-{number}"))?,
            NonEmptyText::parse("test")?,
            1,
            CiStatus::Completed,
            Some(CiConclusion::Success),
            Some(at.clone()),
        )?],
        reviews: Vec::new(),
        requested_reviewers: None,
        reviewer_assignments: None,
        review_viewer: None,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?;
    let event = EventId::CiRun {
        pr: PullRequestKey::new(Forge::Github, pr.repository().clone(), pr.number()),
        ci_id: ExternalId::parse(format!("ci-{number}"))?,
        attempt: NonZeroU32::MIN,
        conclusion: CiConclusion::Success,
    };
    Ok(DecisionRecord::new_pending(
        DecisionId::parse(id)?,
        DecisionKind::parse("ci_passed")?,
        vec![event],
        NonEmptyText::parse("Green CI")?,
        at.clone(),
    )?)
}
