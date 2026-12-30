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

type DetailSlot<'a> = Option<(&'a schedule::PendingPullRequest, pass::CorePullRequest)>;

pub(super) fn collect_details<T: BktTransport>(
    pass: &mut pass::Pass<'_, T>,
    cores: Vec<(&schedule::PendingPullRequest, pass::CorePullRequest)>,
    merged: BTreeMap<PullRequestKey, PullRequest>,
    deferred: &schedule::DeferredScopes,
    errors: &mut Vec<PartialError>,
) -> Result<Vec<PullRequest>, BitbucketError> {
    let mut slots: Vec<DetailSlot<'_>> = cores.into_iter().map(Some).collect();
    let discussion_order = detail_order(&slots, |candidate| {
        deferred.discussion_deferred_rank(&candidate.repository, candidate.number)
    });
    let steps_order = detail_order(&slots, |candidate| {
        deferred.steps_deferred_rank(&candidate.repository, candidate.number)
    });
    let remaining = pass.budget.saturating_sub(pass.consumed);
    let total_discussion_requests = slots
        .iter()
        .flatten()
        .fold(0_u64, |acc, (candidate, core)| {
            let (need_comments, need_tasks) = pass.discussion_needs(&core.input, &candidate.raw);
            acc.saturating_add(u64::from(need_comments) + u64::from(need_tasks))
        });
    let total_step_requests = slots.iter().flatten().fold(0_u64, |acc, (_, core)| {
        acc.saturating_add(u64::try_from(core.pipelines.len()).unwrap_or(u64::MAX))
    });
    let step_reserve = reserved_steps_budget(
        remaining,
        deferred.has_deferred_steps(),
        total_discussion_requests,
        total_step_requests,
    );
    let discussion_limit = pass.budget.saturating_sub(step_reserve);

    collect_discussions(pass, &mut slots, discussion_order, discussion_limit, errors)?;
    collect_all_steps(pass, &mut slots, steps_order, errors)?;

    let mut pull_requests = Vec::new();
    for (_, core) in slots.into_iter().flatten() {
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

fn collect_discussions<T: BktTransport>(
    pass: &mut pass::Pass<'_, T>,
    slots: &mut [DetailSlot<'_>],
    order: Vec<usize>,
    discussion_limit: u64,
    errors: &mut Vec<PartialError>,
) -> Result<(), BitbucketError> {
    for idx in order {
        let Some(slot) = slots.get_mut(idx) else {
            continue;
        };
        let Some((candidate, core)) = slot.as_mut() else {
            continue;
        };
        let (need_comments, need_tasks) = pass.discussion_needs(&core.input, &candidate.raw);
        let cost = u64::from(need_comments) + u64::from(need_tasks);
        if cost > discussion_limit.saturating_sub(pass.consumed) {
            errors.push(details_error(
                candidate,
                pass.edition,
                agent_supervisor_domain::BITBUCKET_DISCUSSION_PARTIAL,
                &BitbucketError::BudgetExhausted,
            )?);
            continue;
        }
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
                *slot = None;
            }
        }
    }
    Ok(())
}

fn collect_all_steps<T: BktTransport>(
    pass: &mut pass::Pass<'_, T>,
    slots: &mut [DetailSlot<'_>],
    order: Vec<usize>,
    errors: &mut Vec<PartialError>,
) -> Result<(), BitbucketError> {
    for idx in order {
        let Some(slot) = slots.get_mut(idx) else {
            continue;
        };
        let Some((candidate, core)) = slot.as_mut() else {
            continue;
        };
        match pass.collect_steps(core) {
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
                *slot = None;
            }
        }
    }
    Ok(())
}

fn detail_order(
    slots: &[DetailSlot<'_>],
    rank_of: impl Fn(&schedule::PendingPullRequest) -> Option<usize>,
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..slots.len()).collect();
    order.sort_by(|&left, &right| {
        let left_rank = slots
            .get(left)
            .and_then(Option::as_ref)
            .and_then(|(candidate, _)| rank_of(candidate));
        let right_rank = slots
            .get(right)
            .and_then(Option::as_ref)
            .and_then(|(candidate, _)| rank_of(candidate));
        schedule::cmp_deferred_rank(left_rank, right_rank)
    });
    order
}

fn reserved_steps_budget(
    remaining: u64,
    steps_deferred_before: bool,
    total_discussion_requests: u64,
    total_step_requests: u64,
) -> u64 {
    if total_step_requests == 0 || remaining == 0 {
        return 0;
    }
    if total_discussion_requests == 0 {
        return remaining.min(total_step_requests);
    }
    let base = remaining.div_euclid(3);
    let share = if base > 0 {
        base
    } else if steps_deferred_before {
        remaining.div_ceil(2)
    } else {
        0
    };
    share.min(total_step_requests)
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
