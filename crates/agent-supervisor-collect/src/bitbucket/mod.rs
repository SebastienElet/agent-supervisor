mod config;
mod parser;
mod parser_ci;
mod pass;
mod schedule;
mod transport;

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    time::Duration,
};

use crate::polling::POLL_INTERVAL_CODE;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, ErrorCode,
    Forge, NonEmptyText, PartialError, PartialErrorScope, PullRequest, SCHEMA_VERSION, Timestamp,
    ValidationError, add_duration,
};

pub use config::{
    BitbucketConfig, BitbucketEdition, DEFAULT_MAX_REQUESTS_PER_PASS, DEFAULT_POLL_INTERVAL_SECS,
    DEFAULT_REQUESTS_PER_HOUR,
};
pub use schedule::{BUDGET_EXHAUSTED_CODE, BitbucketPassHints};
pub use transport::{BktCliTransport, BktTransport};

#[derive(Debug)]
pub enum BitbucketError {
    InvalidConfig(&'static str),
    Transport(String),
    InvalidResponse(String),
    BudgetExhausted,
    Validation(ValidationError),
}

impl fmt::Display for BitbucketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(message) => write!(f, "invalid Bitbucket configuration: {message}"),
            Self::Transport(message) => write!(f, "bkt transport failed: {message}"),
            Self::InvalidResponse(message) => write!(f, "invalid Bitbucket response: {message}"),
            Self::BudgetExhausted => write!(f, "request budget exhausted"),
            Self::Validation(error) => write!(f, "normalized state validation failed: {error}"),
        }
    }
}

impl BitbucketError {
    const fn partial_code(&self) -> &'static str {
        match self {
            Self::BudgetExhausted => BUDGET_EXHAUSTED_CODE,
            Self::InvalidConfig(_)
            | Self::Transport(_)
            | Self::InvalidResponse(_)
            | Self::Validation(_) => "bitbucket_partial",
        }
    }
}

impl Error for BitbucketError {}

impl From<ValidationError> for BitbucketError {
    fn from(error: ValidationError) -> Self {
        Self::Validation(error)
    }
}

/// Collects Bitbucket facts through the locally authenticated `bkt` CLI.
///
/// # Errors
/// Returns an error for an incompatible previous result, invalid polling clock or normalized result.
pub fn digest_bitbucket(
    config: &BitbucketConfig,
    previous: Option<&AdapterResult>,
    collected_at: Timestamp,
    transport: &impl BktTransport,
) -> Result<AdapterResult, BitbucketError> {
    digest_bitbucket_with_hints(
        config,
        previous,
        &BitbucketPassHints::default(),
        collected_at,
        transport,
    )
}

/// Collects Bitbucket facts while reusing known commit SHAs and open-task state from persisted memory.
///
/// # Errors
/// Returns an error for an incompatible previous result, invalid polling clock or normalized result.
pub fn digest_bitbucket_with_hints(
    config: &BitbucketConfig,
    previous: Option<&AdapterResult>,
    hints: &BitbucketPassHints,
    collected_at: Timestamp,
    transport: &impl BktTransport,
) -> Result<AdapterResult, BitbucketError> {
    if let Some(previous) = previous {
        if previous.adapter() != AdapterId::Bitbucket {
            return Err(BitbucketError::InvalidConfig(
                "previous state must be a Bitbucket AdapterResult",
            ));
        }
        let next_poll = add_duration(
            previous.collected_at(),
            Duration::from_secs(config.poll_interval_secs()),
        )
        .map_err(|error| BitbucketError::InvalidResponse(error.to_string()))?;
        if collected_at < next_poll {
            let mut errors: Vec<_> = previous
                .partial_errors()
                .iter()
                .filter(|error| error.code().map(ErrorCode::as_str) != Some(POLL_INTERVAL_CODE))
                .cloned()
                .collect();
            errors.push(partial_error(
                PartialErrorScope::Adapter,
                POLL_INTERVAL_CODE,
                "pass skipped until polling interval elapses",
            )?);
            return result(
                config,
                previous.collected_at().clone(),
                0,
                previous.pull_requests().to_vec(),
                errors,
            );
        }
    }
    let mut pass = pass::Pass {
        transport,
        edition: config.edition(),
        consumed: 0,
        budget: config.max_requests_per_pass(),
        hints: BitbucketPassHints::from_previous(previous, hints),
        commit_sha_cache: BTreeMap::new(),
        review_repositories: config.review_repositories(),
        review_viewer: None,
    };
    let mut cores = Vec::new();
    let mut errors = Vec::new();
    let mut repositories: BTreeSet<_> = config.repositories().iter().cloned().collect();
    if config.discover() {
        match pass.discover_repositories() {
            Ok(discovered) => repositories.extend(discovered),
            Err(error) => {
                return result(
                    config,
                    collected_at,
                    pass.consumed,
                    Vec::new(),
                    vec![partial_error(
                        PartialErrorScope::Adapter,
                        "bitbucket_discovery_partial",
                        &error.to_string(),
                    )?],
                );
            }
        }
    }
    pass.read_review_viewer();
    let deferred = schedule::DeferredScopes::from_previous(previous);
    let mut candidates = Vec::new();
    for repository in &repositories {
        pass.list_repository_candidates(repository, &deferred, &mut candidates, &mut errors)?;
    }
    schedule::order_global_candidates(&mut candidates);
    for candidate in &candidates {
        match pass.collect_core(&candidate.repository, candidate.number, &candidate.raw) {
            Ok(core) => cores.push((candidate, core)),
            Err(error) => errors.push(details_error(
                candidate,
                pass.edition,
                error.partial_code(),
                &error,
            )?),
        }
    }
    let merged = lookup_merges(&mut pass, previous, hints);
    let pull_requests = collect_details(&mut pass, cores, merged, &mut errors)?;
    result(config, collected_at, pass.consumed, pull_requests, errors)
}

fn lookup_merges<T: BktTransport>(
    pass: &mut pass::Pass<'_, T>,
    previous: Option<&AdapterResult>,
    hints: &BitbucketPassHints,
) -> BTreeMap<agent_supervisor_domain::PullRequestKey, PullRequest> {
    let mut merged = BTreeMap::new();
    if let Some(previous) = previous {
        for pr in previous
            .pull_requests()
            .iter()
            .filter(|pr| pr.state() == agent_supervisor_domain::PullRequestState::Merged)
        {
            if hints
                .merge_targets
                .get(pr.repository())
                .is_some_and(|keys| keys.iter().any(|key| pr_mentions(pr, key)))
            {
                merged.insert(pr.key(), pr.clone());
            }
        }
    }
    for (repository, key) in hints
        .merge_targets
        .iter()
        .flat_map(|(repo, keys)| keys.iter().map(move |key| (repo, key)))
    {
        if pass.consumed >= pass.budget {
            break;
        }
        if merged
            .values()
            .any(|pr| pr.repository() == repository && pr_mentions(pr, key))
        {
            continue;
        }
        if let Ok(Some(pr)) = pass.lookup_merge(repository, key) {
            merged.insert(pr.key(), pr);
        }
    }
    merged
}

fn collect_details<T: BktTransport>(
    pass: &mut pass::Pass<'_, T>,
    cores: Vec<(&schedule::PendingPullRequest, pass::CorePullRequest)>,
    merged: BTreeMap<agent_supervisor_domain::PullRequestKey, PullRequest>,
    errors: &mut Vec<PartialError>,
) -> Result<Vec<PullRequest>, BitbucketError> {
    let mut with_discussion = Vec::new();
    for (candidate, mut core) in cores {
        match pass.collect_discussion(&core.input, &candidate.raw) {
            Ok((comments, tasks)) => {
                core.input.comments = comments;
                core.input.tasks = tasks;
            }
            Err(error @ BitbucketError::BudgetExhausted) => errors.push(details_error(
                candidate,
                pass.edition,
                agent_supervisor_domain::BITBUCKET_DISCUSSION_PARTIAL,
                &error,
            )?),
            Err(error) => {
                errors.push(details_error(
                    candidate,
                    pass.edition,
                    error.partial_code(),
                    &error,
                )?);
                continue;
            }
        }
        with_discussion.push((candidate, core));
    }
    let mut pull_requests = Vec::new();
    for (candidate, mut core) in with_discussion {
        match pass.collect_steps(&core) {
            Ok(steps) => core.input.ci_runs.extend(steps),
            Err(error @ BitbucketError::BudgetExhausted) => errors.push(details_error(
                candidate,
                pass.edition,
                agent_supervisor_domain::BITBUCKET_STEPS_PARTIAL,
                &error,
            )?),
            Err(error) => {
                errors.push(details_error(
                    candidate,
                    pass.edition,
                    error.partial_code(),
                    &error,
                )?);
                continue;
            }
        }
        let pr = PullRequest::new(core.input)?;
        if !merged.contains_key(&pr.key()) {
            pull_requests.push(pr);
        }
    }
    pull_requests.extend(merged.into_values().filter(|pr| {
        !errors.iter().any(|error| match error.scope() {
            PartialErrorScope::Repository { forge, repository } => {
                *forge == pr.forge() && repository == pr.repository()
            }
            PartialErrorScope::PullRequest {
                forge,
                repository,
                number,
            } => {
                *forge == pr.forge()
                    && repository == pr.repository()
                    && *number == pr.number()
                    && !agent_supervisor_domain::is_bitbucket_pr_detail_error(error.code())
            }
            PartialErrorScope::GithubIssues { .. }
            | PartialErrorScope::GithubPullRequests { .. }
            | PartialErrorScope::Ticket { .. }
            | PartialErrorScope::HerdrWorkspace { .. }
            | PartialErrorScope::Adapter => false,
        })
    }));
    Ok(pull_requests)
}

fn pr_mentions(pr: &PullRequest, key: &str) -> bool {
    if let Some(branch) = key.strip_prefix("branch:") {
        return pr
            .source_branch()
            .is_some_and(|source| source.as_str() == branch);
    }
    agent_supervisor_domain::mentions_ticket_key(pr.title().as_str(), key)
        || pr.source_branch().is_some_and(|branch| {
            agent_supervisor_domain::mentions_ticket_key(branch.as_str(), key)
        })
}

fn details_error(
    candidate: &schedule::PendingPullRequest,
    edition: BitbucketEdition,
    code: &str,
    error: &BitbucketError,
) -> Result<PartialError, BitbucketError> {
    let error = partial_error(
        PartialErrorScope::PullRequest {
            forge: Forge::Bitbucket,
            repository: candidate.repository.clone(),
            number: candidate.number,
        },
        code,
        &error.to_string(),
    )?;
    let title = parser::string(&candidate.raw, "title")
        .ok()
        .and_then(|title| NonEmptyText::parse(title).ok());
    Ok(error.with_pull_request_references(
        title
            .into_iter()
            .chain(parser::pull_request_branch(&candidate.raw, edition))
            .collect(),
    ))
}

fn partial_error(
    scope: PartialErrorScope,
    code: &str,
    message: &str,
) -> Result<PartialError, BitbucketError> {
    Ok(PartialError::new(
        scope,
        Some(ErrorCode::parse(code)?),
        NonEmptyText::parse(message.replace(['\n', '\r', '\t'], " "))?,
    ))
}

fn result(
    config: &BitbucketConfig,
    collected_at: Timestamp,
    consumed: u64,
    pull_requests: Vec<PullRequest>,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, BitbucketError> {
    AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Bitbucket,
        collected_at,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Requests,
            consumed,
            None,
            Some(config.requests_per_hour()),
            None,
        )?,
        pull_requests,
        tickets: Vec::new(),
        partial_errors,
    })
    .map_err(Into::into)
}
