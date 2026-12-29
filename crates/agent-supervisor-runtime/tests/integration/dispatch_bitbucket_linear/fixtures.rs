use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use agent_supervisor_collect::bitbucket::BitbucketConfig;
use agent_supervisor_domain::{
    AdapterId, CommitSha, EventId, ExternalId, Forge, NonEmptyText, PullRequestKey,
    PullRequestNumber, RepositoryId,
};
use agent_supervisor_planning::{
    Candidate, CandidateKind, ForgeRequest, Priority, Readiness, StepTrigger, budget::BudgetPolicy,
};
use agent_supervisor_runtime::run::{
    BitbucketAdapterSource, RunPolicies, RunReport,
    dispatch::WorkflowDispatcher,
    run_pass_with_planning,
    sources::{RunSources, SourceOverrides},
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, RunLock, RunLockAcquisition, StateStore,
};

use super::{
    DispatchFixtureCommands, EmptyHerdr, FULL_SHA, Quota, REPO, StaticAdapter, StubBktTransport,
    bitbucket_responses_json, bitbucket_snapshot, linear_snapshot, ts,
};
use crate::dispatch::dispatch_support::harness::create_temp_dir;

pub(super) fn temp_dir(label: &str) -> Result<PathBuf, Box<dyn Error>> {
    create_temp_dir(&format!("dispatch-bb-linear-{label}"))
}

pub(super) fn write_bitbucket_linear_config(
    root: &Path,
    forge: &str,
) -> Result<PathBuf, Box<dyn Error>> {
    fs::write(
        root.join("prompts/start.md"),
        "Start {{ticket.id}} in {{repo}}: {{ticket.title}} | {{ticket.acceptance}} | {{ticket.links}}",
    )?;
    fs::write(
        root.join("prompts/pr.md"),
        "Work on PR {{pr.id}} in {{repo}}: {{pr.title}} ({{pr.head}}) {{pr.url}}",
    )?;
    let config_path = root.join("config.toml");
    fs::write(
        &config_path,
        format!(
            r#"version = 1
skills = ["implement", "tdd", "review"]

[bitbucket]
bkt_context = "work-bkt"

[linear]
team = "ACME"
workspace = "work-linear"
assignee_id = "linear-user-1"

[linear.targets]
"ACME-42" = ["{REPO}"]

[defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
when = ["assigned", "open"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement", "tdd"]
variables = ["repo", "ticket.id", "ticket.title", "ticket.description", "ticket.acceptance", "ticket.links"]
required_variables = ["ticket.id", "ticket.title"]
next = {{ pr_opened = "wait_ci", resume = "resume_ticket" }}

[workflows.ticket.steps.resume_ticket]
on = ["resume"]
when = ["open"]
priority = 80
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id", "ticket.title", "ticket.description", "ticket.acceptance", "ticket.links"]

[workflows.ticket.steps.wait_ci]
on = ["ci_passed"]
priority = 10
action = "wait"
next = {{ ci_failed = "fix_ci", review_requested = "review_pr", resume = "resume_pr" }}

[workflows.ticket.steps.fix_ci]
on = ["ci_failed"]
priority = 90
action = "agent"
prompt = "prompts/pr.md"
skills = ["tdd"]
variables = ["repo", "pr.id", "pr.title", "pr.description", "pr.url", "pr.head", "pr.base", "pr.author"]
required_variables = ["pr.id", "pr.head"]
next = {{ resume = "resume_pr" }}

[workflows.ticket.steps.review_pr]
on = ["review_requested"]
priority = 100
action = "agent"
prompt = "prompts/pr.md"
skills = ["review"]
variables = ["repo", "pr.id", "pr.title", "pr.url", "pr.head", "pr.author"]

[workflows.ticket.steps.resume_pr]
on = ["resume"]
priority = 75
action = "agent"
prompt = "prompts/pr.md"
skills = ["implement"]
variables = ["repo", "pr.id", "pr.title", "pr.url", "pr.head"]

[contexts.work]
bot = "{{work-bot}}"

[contexts.work.repositories."{REPO}"]
forge = "{forge}"
checkout = "/tmp/acme-corp/service"
policy = "assigned"
user = "linear-user-1"
workflows = ["ticket"]
"#
        ),
    )?;
    Ok(config_path)
}

pub(super) fn load_sources(config_path: &Path) -> Result<RunSources, Box<dyn Error>> {
    let mut sources = RunSources::load(&SourceOverrides {
        config: Some(config_path.to_path_buf()),
        ..SourceOverrides::default()
    })?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    Ok(sources)
}

pub(super) fn bb_adapter_from(
    step_state: &str,
    status_state: &str,
    comment_count: usize,
) -> Result<BitbucketAdapterSource<StubBktTransport>, Box<dyn Error>> {
    Ok(BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?,
        StubBktTransport(bitbucket_responses_json(
            step_state,
            status_state,
            comment_count,
        )),
    ))
}

pub(super) fn bitbucket_pass(
    store: &StateStore,
    at: &str,
    step_state: &str,
    status_state: &str,
    comments: usize,
    dispatcher: &WorkflowDispatcher<DispatchFixtureCommands>,
    policies: &RunPolicies,
) -> Result<RunReport, Box<dyn Error>> {
    let adapter = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_snapshot(step_state, status_state, comments, ts(at)?)?,
    };
    Ok(run_pass_with_planning(
        store,
        ts(at)?,
        &dispatcher.commands,
        &[&adapter],
        &Quota,
        dispatcher,
        policies,
    )?)
}

pub(super) fn linear_pass(
    store: &StateStore,
    at: &str,
    comments: usize,
    dispatcher: &WorkflowDispatcher<DispatchFixtureCommands>,
    policies: &RunPolicies,
) -> Result<RunReport, Box<dyn Error>> {
    let adapter = StaticAdapter {
        id: AdapterId::Linear,
        result: linear_snapshot(comments, ts(at)?)?,
    };
    Ok(run_pass_with_planning(
        store,
        ts(at)?,
        &EmptyHerdr,
        &[&adapter],
        &Quota,
        dispatcher,
        policies,
    )?)
}

pub(super) fn review_pr_fixture() -> Result<(DecisionRecord, Candidate), Box<dyn Error>> {
    let pr_key = PullRequestKey::new(
        Forge::Bitbucket,
        RepositoryId::parse(REPO)?,
        PullRequestNumber::new(42)?,
    );
    let decision = DecisionRecord::new_pending(
        DecisionId::parse("bb-review-1")?,
        DecisionKind::parse("review_requested")?,
        vec![EventId::PullRequestHead {
            pr: pr_key.clone(),
            head_sha: CommitSha::parse(FULL_SHA)?,
        }],
        NonEmptyText::parse("Review requested on Bitbucket PR")?,
        ts("2026-12-16T11:00:00Z")?,
    )?;
    let candidate = Candidate {
        id: "bb-review-1".to_owned(),
        work_id: format!("pr:{pr_key}"),
        repository: Some(RepositoryId::parse(REPO)?),
        human_request: None,
        trigger: StepTrigger::ReviewRequested {
            request: ForgeRequest {
                forge: Forge::Bitbucket,
                id: ExternalId::parse("req-42")?,
            },
        },
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Review,
        issue: false,
        resume_authorized: false,
        priority: Priority::P2,
        queued_at: ts("2026-12-16T11:00:00Z")?,
        author: None,
        assignees: Vec::new(),
        labels: Vec::new(),
        open: true,
        linked_pr: true,
        active_session: false,
        metadata_complete: true,
        dependencies: Vec::new(),
        available: true,
    };
    Ok((decision, candidate))
}

pub(super) fn acquire_lock(store: &StateStore) -> Result<RunLock, Box<dyn Error>> {
    match store.try_acquire_run_lock()? {
        RunLockAcquisition::Acquired(lock) => Ok(lock),
        RunLockAcquisition::Busy => Err("busy lock".into()),
    }
}
