use std::{error::Error, fs, path::Path, time::Duration};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
    CiStatus, Comment, CommitSha, ConsumptionUnit, ExternalId, Forge, NonEmptyText, PartialError,
    PullRequest, PullRequestInput, PullRequestNumber, PullRequestState, RepositoryId,
    SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_store::store::{RunMode, StateStore};
use agent_supervisor_webhook::{
    CurlWebhookTransport, WebhookConfig, WebhookSecret, WebhookUrl, WebhookWakeupDispatcher,
};

use crate::{fakes::ts, scheduling};

mod cli;
mod dispatch_routing;
mod dispatch_stubs;
mod retry_limits;
mod routing;
mod routing_tests;

pub(crate) fn ci_run(
    id: &str,
    attempt: u32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    at: &Timestamp,
) -> Result<CiRun, Box<dyn Error>> {
    Ok(CiRun::new(
        ExternalId::parse(id)?,
        NonEmptyText::parse("ci")?,
        attempt,
        status,
        conclusion,
        Some(at.clone()),
    )?)
}

pub(crate) fn pr_snapshot(
    at: &Timestamp,
    ci_runs: Vec<CiRun>,
    comments: Vec<Comment>,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, Box<dyn Error>> {
    let pr = PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme/service")?,
        number: PullRequestNumber::new(42)?,
        title: NonEmptyText::parse("PR #42 Confidential Title")?,
        source_branch: None,
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse(std::iter::repeat_n('a', 40).collect::<String>())?,
        merge_commit_sha: None,
        author: ActorId::parse("seb")?,
        updated_at: at.clone(),
        ci_runs,
        reviews: Vec::new(),
        requested_reviewers: None,
        reviewer_assignments: None,
        review_viewer: None,
        comments,
        threads: Vec::new(),
        tasks: Vec::new(),
    })?;
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: at.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            25,
            Some(4800),
            Some(5000),
            Some(ts("2026-12-31T23:59:59Z")?),
        )?,
        pull_requests: vec![pr],
        tickets: Vec::new(),
        partial_errors,
    })?)
}

pub(crate) fn dispatcher_for_server(
    url: &str,
    secret: &str,
    timeout: Duration,
) -> Result<
    scheduling::PlannedDispatcher<Box<WebhookWakeupDispatcher<CurlWebhookTransport>>>,
    Box<dyn Error>,
> {
    let config = WebhookConfig::new(WebhookUrl::parse(url)?, WebhookSecret::parse(secret)?)
        .with_timeout(timeout)?;
    Ok(scheduling::PlannedDispatcher(Box::new(
        WebhookWakeupDispatcher::with_curl(config)?,
    )))
}

pub(crate) fn assert_no_secret_leaks(
    state_root: &Path,
    extra_outputs: &[&str],
    forbidden: &[&str],
) -> Result<(), Box<dyn Error>> {
    let store = StateStore::new(state_root, RunMode::Live);
    let state_disk = serde_json::to_string(&store.load_state()?.ok_or("state")?)?;
    let obs_disk = serde_json::to_string(
        &store
            .load_observations::<serde_json::Value>()?
            .ok_or("observations")?,
    )?;
    let journal_disk = serde_json::to_string(&store.load_pass_journal(None)?)?;
    let raw_db = String::from_utf8_lossy(&fs::read(store.paths().database_file())?).into_owned();
    for surface in extra_outputs.iter().copied().chain([
        state_disk.as_str(),
        obs_disk.as_str(),
        journal_disk.as_str(),
        raw_db.as_str(),
    ]) {
        for secret in forbidden {
            assert!(!surface.contains(secret), "leaked sensitive value");
        }
    }
    Ok(())
}
