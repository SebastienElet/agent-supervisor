use std::{error::Error, fs, time::Duration};

use agent_supervisor_domain::{
    ActorId, CiConclusion, CiRun, CiStatus, Comment, ErrorCode, ExternalId, Forge, NonEmptyText,
    PartialError, PartialErrorScope, PullRequest, PullRequestNumber, PullRequestState,
    PullRequestTask, RepositoryId, Review, ReviewDecision, TaskState, Timestamp,
};
use agent_supervisor_process::herdr::{
    AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrId, HerdrSnapshot,
};
use agent_supervisor_runtime::run::{
    BlockedConfig, BlockedTracker, BlockedTrackerState, DEFAULT_BLOCKED_THRESHOLD,
    DEFAULT_BLOCKED_THRESHOLD_SECS, DisabledWakeupDispatcher, KIND_DECLARED_BLOCKED, RunError,
    RunReport, RunStatus, WakeupDispatcher, WorkKey, WorkObservation, read_blocked_state,
};
use agent_supervisor_store::clock::{Clock, ManualClock};
use agent_supervisor_store::store::{DecisionStatus, RunLockAcquisition, RunMode, StateStore};
use serde_json::json;

use crate::runtime_support::adapter::{RecordingDispatcher, StaticAdapter, github_adapter};
use crate::runtime_support::codexbar::StubCodexbar;
use crate::runtime_support::fixtures::{PrBuilder, ci_run, review};
use crate::runtime_support::herdr::{StaticHerdr, herdr_snapshot};
use crate::runtime_support::temp_root::TempRoot;
use crate::runtime_support::ts;
use crate::scheduling::{run_pass, run_pass_with_blocked_config};

struct AgentSpec<'a> {
    terminal_id: &'a str,
    pane_id: &'a str,
    agent_name: Option<&'a str>,
    status: AgentStatus,
    state_change_seq: u64,
    completion_seq: Option<u64>,
    focused: bool,
    revision: u64,
}

fn make_agent(spec: &AgentSpec<'_>) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(spec.terminal_id)?,
        issue_key: None,
        repository: Some(RepositoryId::parse("acme/service")?),
        workspace_id: HerdrId::parse("w1")?,
        tab_id: HerdrId::parse("w1:t1")?,
        pane_id: HerdrId::parse(spec.pane_id)?,
        agent: match spec.agent_name {
            Some(name) => Some(NonEmptyText::parse(name)?),
            None => None,
        },
        status: spec.status,
        focused: spec.focused,
        revision: spec.revision,
        state_change_seq: spec.state_change_seq,
        completion_seq: spec.completion_seq,
    }))
}

fn open_pr(number: u64, head: char, updated_at: &str) -> Result<PrBuilder, Box<dyn Error>> {
    Ok(PrBuilder::open(number, head, ts(updated_at)?))
}

fn ci_run_at(
    id: &str,
    name: &str,
    attempt: u32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    updated_at: Option<&str>,
) -> Result<CiRun, Box<dyn Error>> {
    ci_run(
        id,
        name,
        attempt,
        status,
        conclusion,
        updated_at.map(ts).transpose()?,
    )
}

fn review_at(
    id: &str,
    author: &str,
    decision: ReviewDecision,
    at: Option<&str>,
) -> Result<Review, Box<dyn Error>> {
    review(id, author, decision, at.map(ts).transpose()?)
}

fn run_pr_pass(
    store: &StateStore,
    at: Timestamp,
    herdr: &HerdrSnapshot,
    prs: Vec<PullRequest>,
    partial_errors: Vec<PartialError>,
    config: BlockedConfig,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, Box<dyn Error>> {
    let adapter = StaticAdapter::ok(github_adapter(&at, prs, Vec::new(), partial_errors)?);
    Ok(run_pass_with_blocked_config(
        store,
        at,
        &StaticHerdr::from_snapshot(herdr.clone()),
        &adapter,
        &StubCodexbar::all_unavailable(),
        dispatcher,
        config,
    )?)
}

mod boundary;
mod helpers;
mod inactive_work;
mod non_progress;
mod progress;
mod recovery;
mod reported;
mod reservations;
mod resilience;
mod retirement;
mod retirement_helpers;
mod retirement_retention;
mod scoping;
mod scoping_fallback;
mod scoping_sources;
mod scoping_worktrees;
mod threshold;
mod validation;
