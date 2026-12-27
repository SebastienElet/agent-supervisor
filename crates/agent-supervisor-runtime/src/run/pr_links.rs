use agent_supervisor_domain::{
    AdapterId, AdapterResult, ErrorCode, Forge, ForgePullRequestEvidence, PartialErrorScope,
    PullRequestState, Tracker,
};

use crate::plan::PlanPolicy;

pub(super) fn project(results: &mut [AdapterResult], policy: &PlanPolicy) {
    let Some(linear) = results
        .iter()
        .find(|result| result.adapter() == AdapterId::Linear)
    else {
        return;
    };
    let evidence = linear
        .tickets()
        .iter()
        .filter_map(|ticket| {
            evidence(ticket.key().as_str(), results, policy)
                .map(|evidence| (ticket.key().clone(), evidence))
        })
        .collect();
    if let Some(linear) = results
        .iter_mut()
        .find(|result| result.adapter() == AdapterId::Linear)
    {
        linear.set_ticket_forge_pull_request_evidence(&evidence);
    }
}

pub(super) fn evidence(
    work_id: &str,
    results: &[AdapterResult],
    policy: &PlanPolicy,
) -> Option<ForgePullRequestEvidence> {
    let target = policy.linear_target(work_id)?;
    let forge = *policy.repository_forges.get(target)?;
    let snapshot = results
        .iter()
        .find(|result| result.adapter().supports_forge(forge))?;
    let same_repository = |repository: &agent_supervisor_domain::RepositoryId| {
        repository.as_str().eq_ignore_ascii_case(target.as_str())
    };
    if snapshot.pull_requests().iter().any(|pr| {
        pr.forge() == forge
            && same_repository(pr.repository())
            && pr.state() == PullRequestState::Open
            && (mentions_key(pr.title().as_str(), work_id)
                || pr
                    .source_branch()
                    .is_some_and(|branch| mentions_key(branch.as_str(), work_id)))
    }) {
        return Some(ForgePullRequestEvidence::Open);
    }
    snapshot
        .partial_errors()
        .iter()
        .any(|error| match error.scope() {
            PartialErrorScope::PullRequest {
                forge: affected,
                repository,
                ..
            }
            | PartialErrorScope::Repository {
                forge: affected,
                repository,
            } => *affected == forge && same_repository(repository),
            PartialErrorScope::GithubPullRequests { repository } => {
                forge == Forge::Github && same_repository(repository)
            }
            PartialErrorScope::Adapter => !matches!(
                error.code().map(ErrorCode::as_str),
                Some(
                    agent_supervisor_domain::GRAPHQL_ISSUES_PARTIAL_CODE
                        | agent_supervisor_domain::GRAPHQL_ISSUES_TRUNCATED_CODE
                )
            ),
            PartialErrorScope::Ticket { .. }
            | PartialErrorScope::GithubIssues { .. }
            | PartialErrorScope::HerdrWorkspace { .. } => false,
        })
        .then_some(ForgePullRequestEvidence::Unavailable)
}

fn mentions_key(text: &str, key: &str) -> bool {
    let text = text.to_ascii_uppercase();
    let key = key.to_ascii_uppercase();
    text.match_indices(&key).any(|(start, token)| {
        let preceding = start
            .checked_sub(1)
            .and_then(|index| text.as_bytes().get(index));
        let following = text.as_bytes().get(start + token.len());
        preceding.is_none_or(|byte| !byte.is_ascii_alphanumeric() && !matches!(byte, b'-' | b'_'))
            && following.is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_')
    })
}

pub(super) fn finished_work_id(
    decision: &agent_supervisor_store::store::DecisionRecord,
) -> Option<&str> {
    decision
        .event_ids()
        .iter()
        .any(|event| {
            matches!(
                event,
                agent_supervisor_domain::EventId::Ticket {
                    tracker: Tracker::Linear,
                    ..
                }
            )
        })
        .then(|| {
            decision
                .human_context()
                .map(|context| context.work_id.as_str())
        })
        .flatten()
}
