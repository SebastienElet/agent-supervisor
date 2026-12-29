use std::error::Error;

use agent_supervisor_domain::{
    AdapterResult, ApiConsumption, CiConclusion, CiRun, CiStatus, Comment, ConsumptionUnit,
    ExternalId, NonEmptyText, PartialError, PullRequest, PullRequestTask, Review, ReviewDecision,
    TaskState, Ticket, TicketInput, TicketKey, TicketState, Tracker,
};
use agent_supervisor_process::route::CodexbarRunner;
use agent_supervisor_runtime::run::{RunReport, WakeupDispatcher};
use agent_supervisor_store::store::StateStore;

use crate::{
    runtime_support::{
        adapter::{RecordingDispatcher, StaticAdapter, github_adapter},
        codexbar::StubCodexbar,
        fixtures::{
            PrBuilder, ci_run as support_ci_run, comment as support_comment,
            review as support_review,
        },
        herdr::StaticHerdr,
        temp_root::TempRoot,
        ts,
    },
    scheduling::run_pass,
};

const GITHUB_COMPLETE_FIXTURE: &str =
    include_str!("../../../../tests/fixtures/github_graphql_complete.json");

fn pr_open(number: u64, head: char, updated_at: &str) -> Result<PrBuilder, Box<dyn Error>> {
    Ok(PrBuilder::open(number, head, ts(updated_at)?))
}

fn consumption(remaining: u64, reset_at: &str) -> Result<ApiConsumption, Box<dyn Error>> {
    Ok(ApiConsumption::new(
        ConsumptionUnit::Points,
        25,
        Some(remaining),
        Some(5000),
        Some(ts(reset_at)?),
    )?)
}

fn adapter_result(
    collected_at: &str,
    pull_requests: Vec<PullRequest>,
    tickets: Vec<Ticket>,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, Box<dyn Error>> {
    github_adapter(&ts(collected_at)?, pull_requests, tickets, partial_errors)
}

fn comment(id: &str, author: &str, at: &str) -> Result<Comment, Box<dyn Error>> {
    support_comment(id, author, &ts(at)?)
}

fn review(
    id: &str,
    author: &str,
    decision: ReviewDecision,
    at: &str,
) -> Result<Review, Box<dyn Error>> {
    support_review(id, author, decision, Some(ts(at)?))
}

fn task(id: &str, state: TaskState, at: &str) -> Result<PullRequestTask, Box<dyn Error>> {
    Ok(PullRequestTask::new(
        ExternalId::parse(id)?,
        state,
        NonEmptyText::parse(format!("Task {id}"))?,
        Some(ts(at)?),
    ))
}

fn github_ticket(
    repo: &str,
    id: &str,
    title: &str,
    state: &str,
    at: &str,
    has_open_pull_request: bool,
) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        scheduling: agent_supervisor_planning::SchedulingMetadata {
            author: Some("acme-user".into()),
            complete: true,
            ..Default::default()
        },
        has_open_pull_request,
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse(id)?,
        key: TicketKey::parse(format!("{repo}#{id}"))?,
        title: NonEmptyText::parse(title)?,
        state: TicketState::parse(state)?,
        updated_at: ts(at)?,
        coordinator: None,
        comments: Vec::new(),
    })?)
}

fn ticket(id: &str, state: &str, at: &str) -> Result<Ticket, Box<dyn Error>> {
    github_ticket("acme/service", id, &format!("Issue {id}"), state, at, false)
}

fn ci_running(id: &str, name: &str, attempt: u32, at: &str) -> Result<CiRun, Box<dyn Error>> {
    support_ci_run(id, name, attempt, CiStatus::InProgress, None, Some(ts(at)?))
}

fn ci_done(
    id: &str,
    name: &str,
    attempt: u32,
    conclusion: CiConclusion,
    at: &str,
) -> Result<CiRun, Box<dyn Error>> {
    support_ci_run(
        id,
        name,
        attempt,
        CiStatus::Completed,
        Some(conclusion),
        Some(ts(at)?),
    )
}

fn run_with_result(
    store: &StateStore,
    at: &str,
    result: AdapterResult,
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, Box<dyn Error>> {
    let herdr = StaticHerdr::ok()?;
    Ok(run_pass(
        store,
        ts(at)?,
        &herdr,
        &StaticAdapter::ok(result),
        codexbar,
        dispatcher,
    )?)
}

mod dry_run;
mod failures;
mod observations;
mod personal;
mod transitions;
