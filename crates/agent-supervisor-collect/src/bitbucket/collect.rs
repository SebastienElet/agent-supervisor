use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterResult, Forge, NonEmptyText, PartialError, PartialErrorScope, PullRequest,
    PullRequestKey, PullRequestState,
};

use super::{
    BitbucketEdition, BitbucketError, BitbucketPassHints, BktTransport, parser, partial_error,
    pass, schedule,
};

pub(super) fn lookup_merges<T: BktTransport>(
    pass: &mut pass::Pass<'_, T>,
    previous: Option<&AdapterResult>,
    hints: &BitbucketPassHints,
) -> BTreeMap<PullRequestKey, PullRequest> {
    let mut merged = BTreeMap::new();
    if let Some(previous) = previous {
        for pr in previous
            .pull_requests()
            .iter()
            .filter(|pr| pr.state() == PullRequestState::Merged)
        {
            if hints
                .merge_targets
                .get(pr.repository())
                .is_some_and(|keys| {
                    keys.iter()
                        .any(|key| !key.starts_with("branch:") && pr_mentions(pr, key))
                })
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
        if !key.starts_with("branch:")
            && merged
                .values()
                .any(|pr| pr.repository() == repository && pr_mentions(pr, key))
        {
            continue;
        }
        if let Ok(prs) = pass.lookup_merge(repository, key) {
            for pr in prs {
                merged.insert(pr.key(), pr);
            }
        }
    }
    merged
}

pub(super) fn collect_details<T: BktTransport>(
    pass: &mut pass::Pass<'_, T>,
    cores: Vec<(&schedule::PendingPullRequest, pass::CorePullRequest)>,
    merged: BTreeMap<PullRequestKey, PullRequest>,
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
    pull_requests.extend(
        merged
            .into_values()
            .filter(|pr| !errors.iter().any(|error| error_blocks_merged_pr(error, pr))),
    );
    Ok(pull_requests)
}

fn error_blocks_merged_pr(error: &PartialError, pr: &PullRequest) -> bool {
    match error.scope() {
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
    }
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

pub(super) fn details_error(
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
