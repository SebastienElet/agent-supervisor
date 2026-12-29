use std::cell::RefCell;

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, Comment, CommitSha,
    ConsumptionUnit, ExternalId, Forge, NonEmptyText, PullRequest, PullRequestInput,
    PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION, Timestamp, ValidationError,
};
use agent_supervisor_runtime::run::{
    AdapterSource, RunError, RunPolicies, RunReport, dispatch::WorkflowDispatcher,
    run_pass_with_sources,
};
use agent_supervisor_store::store::{DecisionId, RunMode, StateStore};

use crate::dispatch::dispatch_support::{
    Commands, Harness, REPO, SHA, TestResult, harness::Quota, minute_ts,
};

pub(super) type ReplayOutcome = (Harness, WorkflowDispatcher<Commands>, Vec<DecisionId>);

pub(super) struct PrCommentsSource {
    comments: RefCell<Vec<Comment>>,
}

impl PrCommentsSource {
    pub(super) const fn new() -> Self {
        Self {
            comments: RefCell::new(Vec::new()),
        }
    }

    pub(super) fn push(&self, id: &str, at: Timestamp) -> TestResult {
        self.comments.borrow_mut().push(Comment::new(
            ExternalId::parse(id)?,
            ActorId::parse("reviewer")?,
            at.clone(),
            at,
        )?);
        Ok(())
    }
}

impl AdapterSource for PrCommentsSource {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        let build = || -> Result<AdapterResult, ValidationError> {
            let pr = PullRequest::new(PullRequestInput {
                forge: Forge::Github,
                repository: RepositoryId::parse(REPO)?,
                number: PullRequestNumber::new(7)?,
                title: NonEmptyText::parse("Implement result")?,
                source_branch: None,
                destination_branch: None,
                state: PullRequestState::Open,
                is_draft: false,
                head_sha: CommitSha::parse(SHA)?,
                merge_commit_sha: None,
                author: ActorId::parse("work-bot")?,
                updated_at: collected_at.clone(),
                ci_runs: Vec::new(),
                reviews: Vec::new(),
                requested_reviewers: None,
                reviewer_assignments: None,
                review_viewer: None,
                comments: self.comments.borrow().clone(),
                threads: Vec::new(),
                tasks: Vec::new(),
            })?;
            AdapterResult::new(AdapterResultInput {
                schema_version: SCHEMA_VERSION,
                adapter: AdapterId::Github,
                collected_at,
                api_consumption: ApiConsumption::new(
                    ConsumptionUnit::Points,
                    1,
                    Some(4999),
                    Some(5000),
                    None,
                )?,
                pull_requests: vec![pr],
                tickets: Vec::new(),
                partial_errors: Vec::new(),
            })
        };
        build().map_err(RunError::Validation)
    }
}

pub(super) fn run_reloaded_pass(
    h: &Harness,
    at: Timestamp,
    source: &PrCommentsSource,
    dispatcher: &WorkflowDispatcher<Commands>,
) -> Result<RunReport, RunError> {
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let reloaded_store = StateStore::new(h.root.join("state"), RunMode::Live);
    run_pass_with_sources(
        &reloaded_store,
        at,
        &dispatcher.commands,
        &[source],
        &Quota,
        dispatcher,
        &policies,
    )
}

pub(super) fn replay_comment_schedule(
    comments: &[(u8, &str)],
    increment_completion: bool,
) -> Result<ReplayOutcome, Box<dyn std::error::Error>> {
    let h = Harness::new(false)?;
    let dispatcher = h.dispatcher()?;
    let source = PrCommentsSource::new();
    let mut sent_ids = Vec::new();
    let mut completions = 0_u64;
    let mut prompts_before = 0_usize;

    for minute in (0_u8..=58).step_by(2) {
        let at = minute_ts(14, minute)?;
        for &(at_minute, id) in comments {
            if minute == at_minute {
                source.push(id, at.clone())?;
            }
        }
        let current_prompts = dispatcher.commands.prompt_count();
        if current_prompts > prompts_before {
            "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
            if increment_completion {
                completions += 1;
                dispatcher.commands.completion.set(Some(completions));
            }
            prompts_before = current_prompts;
        }
        let report = run_reloaded_pass(&h, at, &source, &dispatcher)?;
        sent_ids.extend(report.sent_decisions);
    }
    Ok((h, dispatcher, sent_ids))
}
