use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use agent_supervisor_domain::{
    AdapterId, CommitSha, DegradedScopes, Forge, PullRequestKey, PullRequestState,
};
use agent_supervisor_process::git::FollowupPublicationCheck;
use agent_supervisor_store::{cleanup::WorkspaceLaunch, store::MachineState};

use super::{CleanupInputs, CleanupPorts, binding::VerifiedReview, decisions::CompletionDecisions};
use crate::run::CleanupMergedPullRequest;

pub(super) enum ReviewFollowupOutcome {
    NotMerged,
    Delivered { merged_pr: PullRequestKey },
    Disposed { merged_pr: PullRequestKey },
}

#[expect(
    clippy::too_many_arguments,
    reason = "follow-up reconciliation joins forge state, operator disposition, git proof and exclusions"
)]
pub(super) fn resolve(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    launch: &WorkspaceLaunch,
    review: &VerifiedReview<'_>,
    bound_decision_id: &str,
    terminal: &str,
    checkout: &Path,
    head: &CommitSha,
    decisions: &CompletionDecisions<'_>,
    ignored: &BTreeSet<String>,
    keys: &mut BTreeSet<String>,
) -> Result<ReviewFollowupOutcome, String> {
    if !reviewed_pr_is_merged(state, inputs, ports, launch, review.pr)? {
        return Ok(ReviewFollowupOutcome::NotMerged);
    }

    if let Some(disposition) = state
        .planning()
        .direct_reviews
        .get(review.event)
        .and_then(|entry| entry.disposition.as_ref())
    {
        if disposition.decision_id.as_str() != bound_decision_id
            || disposition.terminal_id.as_str() != terminal
        {
            return Err("review_disposition_binding_changed".to_owned());
        }
        if &disposition.checkout_head != head {
            return Err("review_disposition_head_mismatch".to_owned());
        }
        if let Some(delivered_pr) = &disposition.delivered_pr {
            keys.insert(delivered_pr.to_string());
            keys.insert(format!("pr:{delivered_pr}"));
            decisions.check_exclusions(keys, ignored)?;
        }
        return Ok(ReviewFollowupOutcome::Disposed {
            merged_pr: review.pr.clone(),
        });
    }

    let (candidates, lookup_failed) = collect_separate_merged_prs(state, inputs, launch, review.pr);
    let mut ambiguous = false;
    let mut unverified = lookup_failed;

    for candidate in candidates.into_values() {
        match ports.git.verify_followup_publication(
            checkout,
            review.head_sha,
            head,
            &candidate.destination_branch,
            &candidate.merge_commit,
            candidate.source_head_hash.as_deref(),
        ) {
            Ok(FollowupPublicationCheck::Verified) => {
                let mut candidate_keys = keys.clone();
                candidate_keys.insert(candidate.key.to_string());
                candidate_keys.insert(format!("pr:{}", candidate.key));
                decisions.check_exclusions(&candidate_keys, ignored)?;
                keys.extend(candidate_keys);
                return Ok(ReviewFollowupOutcome::Delivered {
                    merged_pr: review.pr.clone(),
                });
            }
            Ok(FollowupPublicationCheck::Ambiguous) => {
                ambiguous = true;
            }
            Ok(FollowupPublicationCheck::NotDelivered) => {}
            Err(_) => {
                unverified = true;
            }
        }
    }

    if ambiguous {
        return Err("review_followup_ambiguous".to_owned());
    }
    if unverified {
        return Err("review_followup_unverified".to_owned());
    }
    Err("work_not_published_or_completed".to_owned())
}

fn reviewed_pr_is_merged(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    launch: &WorkspaceLaunch,
    review_pr: &PullRequestKey,
) -> Result<bool, String> {
    let Some(adapter) = inputs
        .adapters
        .iter()
        .find(|adapter| adapter.adapter().supports_forge(launch.forge))
    else {
        return Ok(false);
    };
    if launch.forge == Forge::Github {
        return Ok(ports
            .github
            .list_pull_requests_for_branch(&launch.repository, &launch.branch)?
            .into_iter()
            .any(|row| {
                row.number == review_pr.number()
                    && row.pull_request.state == "MERGED"
                    && !row.pull_request.is_cross_repository
                    && row.pull_request.head_ref_name == launch.branch
            }));
    }
    let degraded = DegradedScopes::from_adapter_result(adapter);
    if degraded.covers_pr(review_pr) {
        return Ok(false);
    }
    let merged_memory = state
        .adapter_memory(AdapterId::Bitbucket)
        .into_iter()
        .flat_map(|memory| &memory.merged_pull_requests);
    Ok(adapter
        .pull_requests()
        .iter()
        .chain(merged_memory)
        .any(|pr| {
            pr.key() == *review_pr
                && pr.state() == PullRequestState::Merged
                && pr.repository() == &launch.repository
                && pr.forge() == launch.forge
                && pr
                    .source_branch()
                    .is_some_and(|branch| branch.as_str() == launch.branch)
        }))
}

fn collect_separate_merged_prs(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    launch: &WorkspaceLaunch,
    review_pr: &PullRequestKey,
) -> (BTreeMap<PullRequestKey, CleanupMergedPullRequest>, bool) {
    let mut candidates = BTreeMap::new();
    let mut lookup_failed = false;
    if launch.forge != Forge::Bitbucket {
        return (candidates, lookup_failed);
    }
    let Some(adapter) = inputs
        .adapters
        .iter()
        .find(|adapter| adapter.adapter() == AdapterId::Bitbucket)
    else {
        return (candidates, lookup_failed);
    };
    let degraded = DegradedScopes::from_adapter_result(adapter);
    let bitbucket_source = inputs
        .sources
        .iter()
        .find(|source| source.adapter_id() == AdapterId::Bitbucket);

    if let Some(source) = bitbucket_source {
        match source.cleanup_merged_pull_requests(&launch.repository) {
            Ok(entries) => {
                for entry in entries {
                    if entry.key != *review_pr
                        && entry.key.forge() == launch.forge
                        && entry.key.repository() == &launch.repository
                        && !degraded.covers_pr(&entry.key)
                    {
                        candidates.entry(entry.key.clone()).or_insert(entry);
                    }
                }
            }
            Err(_) => lookup_failed = true,
        }
    }

    let merged_memory = state
        .adapter_memory(AdapterId::Bitbucket)
        .into_iter()
        .flat_map(|memory| &memory.merged_pull_requests);
    for pr in adapter.pull_requests().iter().chain(merged_memory) {
        let key = pr.key();
        if key == *review_pr
            || candidates.contains_key(&key)
            || pr.forge() != launch.forge
            || pr.repository() != &launch.repository
            || pr.state() != PullRequestState::Merged
            || degraded.covers_pr(&key)
        {
            continue;
        }
        let Some(destination_branch) = pr.destination_branch() else {
            continue;
        };
        let Some(merge_commit) =
            bitbucket_source.and_then(|source| source.cleanup_squash_commit(pr))
        else {
            continue;
        };
        candidates.insert(
            key.clone(),
            CleanupMergedPullRequest {
                key,
                destination_branch: destination_branch.as_str().to_owned(),
                source_head_hash: Some(pr.head_sha().as_str().to_owned()),
                merge_commit,
            },
        );
    }

    (candidates, lookup_failed)
}
