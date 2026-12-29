use std::{collections::BTreeSet, path::Path};

use agent_supervisor_domain::{CommitSha, Forge, PullRequestKey, PullRequestState, Tracker};
use agent_supervisor_forge::cleanup::CleanupForgePort;
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_process::{git::SquashVerification, herdr::AgentSnapshot};
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup, WorkspaceLaunch},
    store::{DecisionId, MachineState},
};

pub(super) use super::ticket::forge_actor;
use super::{
    CleanupInputs, CleanupPorts, binding,
    decisions::CompletionDecisions,
    pull_requests::{BitbucketSquashCandidate, Publication, pull_requests},
    ticket::ticket_evidence,
};

#[expect(
    clippy::too_many_arguments,
    reason = "completion joins persisted state, live adapters, git/forge ports, checkout path and verified head"
)]
pub(super) fn completion(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    checkout: &Path,
    record: &SessionCleanup,
    agent: &AgentSnapshot,
    ignored: &BTreeSet<String>,
    head: &CommitSha,
    remote_contains: bool,
) -> Result<(CloseRequest, Vec<DecisionId>), String> {
    let launch = record
        .launch
        .as_ref()
        .ok_or("workspace_ownership_unverified")?;
    let terminal = agent.terminal_id().as_str();
    let bound = binding::bound_execution(state, record, &record.work_id, terminal)
        .ok_or("workspace_ownership_unverified")?;
    let decisions = CompletionDecisions::new(
        state,
        record,
        &record.work_id,
        terminal,
        agent.completion_seq(),
    )?;
    let rule = inputs
        .policy
        .repositories
        .get(&launch.repository)
        .filter(|rule| rule.policy != RepositoryPolicy::Observe)
        .filter(|_| inputs.policy.repository_forges.get(&launch.repository) == Some(&launch.forge))
        .ok_or("repository_excluded")?;
    if state
        .planning()
        .paused_repositories
        .contains(&launch.repository)
    {
        return Err("repository_paused".to_owned());
    }
    let work = &record.work_id;
    let mut keys = BTreeSet::from([work.clone(), format!("herdr:{terminal}")]);
    let review = binding::verified_review(
        state,
        inputs,
        ports.github,
        record,
        launch,
        bound.decision_id,
    )?;
    let evidence = if let Some(review) = &review {
        review_publication(
            inputs,
            ports.github,
            launch,
            review,
            &decisions,
            ignored,
            head,
            &mut keys,
        )?
    } else {
        authored_publication(
            inputs, ports, checkout, launch, rule, work, &decisions, ignored, head, &mut keys,
        )?
    };
    decisions.check_exclusions(&keys, ignored)?;
    let reason = evidence.close_reason(remote_contains);
    let superseded = decisions.check(&keys, reason.is_some())?;
    let Some(reason) = reason else {
        return Err(evidence.missing_reason(remote_contains).to_owned());
    };
    Ok((
        CloseRequest {
            reason: reason.to_owned(),
            merged_pull_request: evidence.merged,
        },
        superseded,
    ))
}

struct PublicationEvidence {
    published: Option<PullRequestKey>,
    merged: Option<PullRequestKey>,
    ticket_completed: bool,
    squash_missing: Option<&'static str>,
}

impl PublicationEvidence {
    const fn close_reason(&self, remote_contains: bool) -> Option<&'static str> {
        if self.merged.is_some() {
            Some("pull_request_merged")
        } else if self.published.is_some() {
            Some("pull_request_ready")
        } else if self.ticket_completed && remote_contains {
            Some("ticket_completed")
        } else {
            None
        }
    }

    const fn missing_reason(&self, remote_contains: bool) -> &'static str {
        if let Some(reason) = self.squash_missing {
            return reason;
        }
        if self.ticket_completed && !remote_contains {
            return "unpushed_commits";
        }
        "work_not_published_or_completed"
    }

    fn from_pull_requests(
        pull_requests: Vec<Publication>,
        required_author: Option<&str>,
        ticket_completed: bool,
        keys: &mut BTreeSet<String>,
    ) -> Result<Self, String> {
        let mut published = None;
        let mut merged = None;
        for pr in pull_requests {
            keys.insert(pr.key.to_string());
            if required_author.is_some_and(|owner| !pr.author.eq_ignore_ascii_case(owner)) {
                return Err("pull_request_owned_by_someone_else".to_owned());
            }
            if pr.state == PullRequestState::Merged {
                merged = Some(pr.key);
            } else if pr.state == PullRequestState::Open && !pr.draft {
                published = Some(pr.key);
            }
        }
        Ok(Self {
            published,
            merged,
            ticket_completed,
            squash_missing: None,
        })
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "review publication joins forge lookup, workspace binding, exclusions and verified head"
)]
fn review_publication(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    launch: &WorkspaceLaunch,
    review: &binding::VerifiedReview<'_>,
    decisions: &CompletionDecisions<'_>,
    ignored: &BTreeSet<String>,
    head: &CommitSha,
    keys: &mut BTreeSet<String>,
) -> Result<PublicationEvidence, String> {
    let key = review.pr.to_string();
    keys.insert(key.clone());
    keys.insert(format!("pr:{key}"));
    decisions.check_exclusions(keys, ignored)?;
    let lookup = pull_requests(
        inputs,
        github,
        launch,
        Some(&key),
        head,
        Some(review.head_sha),
    )?;
    PublicationEvidence::from_pull_requests(lookup.matched, None, false, keys)
}

#[expect(
    clippy::too_many_arguments,
    reason = "authored publication joins ticket ownership, PR author verification, git squash proof and exclusions"
)]
fn authored_publication(
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    checkout: &Path,
    launch: &WorkspaceLaunch,
    rule: &agent_supervisor_planning::RepositoryRule,
    work: &str,
    decisions: &CompletionDecisions<'_>,
    ignored: &BTreeSet<String>,
    head: &CommitSha,
    keys: &mut BTreeSet<String>,
) -> Result<PublicationEvidence, String> {
    let user = rule.user.as_deref().ok_or("work_owner_unknown")?;
    let pr_work = work.strip_prefix("pr:");
    let ticket_completed = if let Some(key) = pr_work {
        keys.insert(key.to_owned());
        false
    } else {
        let ticket = ticket_evidence(inputs, ports.github, launch, work)?;
        if ticket.tracker == Tracker::Linear
            && inputs.policy.linear_target(work) != Some(&launch.repository)
        {
            return Err("repository_changed".to_owned());
        }
        ticket.verify_owner(rule.policy, user)?;
        keys.insert(ticket.key);
        keys.extend(ticket.pull_requests);
        ticket.completed
    };
    decisions.check_exclusions(keys, ignored)?;
    let lookup = pull_requests(inputs, ports.github, launch, pr_work, head, None)?;
    let matched_owner = if lookup.matched.is_empty() || work.contains('#') && pr_work.is_none() {
        Some(user.to_owned())
    } else {
        Some(forge_actor(inputs, ports.github, launch.forge)?)
    };
    let has_exact_match = !lookup.matched.is_empty();
    let mut evidence = PublicationEvidence::from_pull_requests(
        lookup.matched,
        matched_owner.as_deref(),
        ticket_completed,
        keys,
    )?;
    if launch.forge == Forge::Bitbucket && !has_exact_match {
        resolve_bitbucket_squash(
            inputs,
            ports,
            checkout,
            head,
            lookup.bitbucket_squash_candidates,
            lookup.bitbucket_unavailable,
            &mut evidence,
            keys,
        )?;
    }
    Ok(evidence)
}

#[expect(
    clippy::too_many_arguments,
    reason = "verifies Bitbucket squash candidates against forge actor and local git checkout"
)]
fn resolve_bitbucket_squash(
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    checkout: &Path,
    head: &CommitSha,
    candidates: Vec<BitbucketSquashCandidate>,
    bitbucket_unavailable: bool,
    evidence: &mut PublicationEvidence,
    keys: &mut BTreeSet<String>,
) -> Result<(), String> {
    for candidate in &candidates {
        keys.insert(candidate.key.to_string());
    }
    if candidates.is_empty() {
        if bitbucket_unavailable {
            evidence.squash_missing = Some("merge_evidence_unavailable");
        }
        return Ok(());
    }
    if candidates.iter().any(|candidate| candidate.degraded) {
        evidence.squash_missing = Some("merge_evidence_unavailable");
        return Ok(());
    }
    if candidates.len() > 1 {
        evidence.squash_missing = Some("ambiguous_merged_pull_request");
        return Ok(());
    }
    let Some(candidate) = candidates.into_iter().next() else {
        return Ok(());
    };
    let owner = forge_actor(inputs, ports.github, Forge::Bitbucket)?;
    if !candidate
        .author
        .trim_matches(['{', '}'])
        .eq_ignore_ascii_case(owner.trim_matches(['{', '}']))
    {
        return Err("pull_request_owned_by_someone_else".to_owned());
    }
    let Some(destination_branch) = candidate.destination_branch.as_deref() else {
        evidence.squash_missing = Some("merge_destination_unavailable");
        return Ok(());
    };
    let Some(merge_commit_sha) = candidate.merge_commit_sha.as_ref() else {
        evidence.squash_missing = Some("merge_commit_unavailable");
        return Ok(());
    };
    match ports
        .git
        .verify_squash_merge(checkout, head, merge_commit_sha, destination_branch)?
    {
        SquashVerification::Verified => {
            evidence.merged = Some(candidate.key);
        }
        SquashVerification::MergeCommitNotOnDestination => {
            evidence.squash_missing = Some("merge_commit_not_on_destination");
        }
        SquashVerification::MergeHistoryAmbiguous => {
            evidence.squash_missing = Some("merge_history_ambiguous");
        }
        SquashVerification::DifferingLocalPath => {
            evidence.squash_missing = Some("local_changes_differ_from_merge");
        }
    }
    Ok(())
}
