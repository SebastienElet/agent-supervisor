use std::{collections::BTreeSet, path::Path};

use agent_supervisor_domain::{
    AdapterId, CommitSha, DegradedScopes, EventId, Forge, PullRequestKey, PullRequestState,
};
use agent_supervisor_forge::cleanup::CleanupForgePort;
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup, WorkspaceLaunch},
    store::{DecisionId, MachineState},
};

use super::{
    CleanupInputs, CleanupPorts, binding,
    decisions::{CompletionDecisions, PublicationResolution},
    pull_requests::{Publication, github_open_pr_matches_branch, pull_requests},
    review_followup::{self, ReviewFollowupOutcome},
    workspace::PresentCheckout,
};

pub(super) struct ObservedReviewVerdict {
    pub launch_event: EventId,
    pub verdict_event: EventId,
}

pub(super) struct ReviewCompletionOutcome {
    pub request: CloseRequest,
    pub stale_decisions: Vec<DecisionId>,
    pub observed_review: Option<ObservedReviewVerdict>,
}

#[derive(Default)]
struct ReviewEvidence {
    published: Option<PullRequestKey>,
    merged: Option<PullRequestKey>,
    followup_reason: Option<&'static str>,
    stopped_review: bool,
    review_verdict_published: bool,
    verdict_head: Option<CommitSha>,
}

impl ReviewEvidence {
    const fn close_reason(&self) -> Option<&'static str> {
        if let Some(reason) = self.followup_reason {
            Some(reason)
        } else if self.merged.is_some() {
            Some("pull_request_merged")
        } else if self.stopped_review {
            Some("review_stopped")
        } else if self.review_verdict_published {
            Some("review_verdict_published")
        } else if self.published.is_some() {
            Some("pull_request_ready")
        } else {
            None
        }
    }

    fn from_pull_requests(pull_requests: Vec<Publication>, keys: &mut BTreeSet<String>) -> Self {
        let mut published = None;
        let mut merged = None;
        for pr in pull_requests {
            keys.insert(pr.key.to_string());
            if pr.state == PullRequestState::Merged {
                merged = Some(pr.key);
            } else if pr.state == PullRequestState::Open && !pr.draft {
                published = Some(pr.key);
            }
        }
        Self {
            published,
            merged,
            ..Self::default()
        }
    }
}

pub(super) fn forge_actor(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    forge: Forge,
) -> Result<String, String> {
    if forge == Forge::Github {
        return github.authenticated_actor().map(|actor| actor.to_string());
    }
    inputs
        .sources
        .iter()
        .find(|source| source.adapter_id().supports_forge(forge))
        .ok_or("forge_actor_unavailable")?
        .cleanup_actor()
        .map_err(|_| "forge_actor_unavailable")?
        .map(|actor| actor.to_string())
        .ok_or("forge_actor_unavailable")
        .map_err(str::to_owned)
}

#[expect(
    clippy::too_many_arguments,
    reason = "review completion joins workspace binding, forge verification, exclusions and stop basis"
)]
pub(super) fn completion(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    record: &SessionCleanup,
    agent: &AgentSnapshot,
    ignored: &BTreeSet<String>,
    checkout: Option<PresentCheckout<'_>>,
    explicit_review_stop: bool,
) -> Result<ReviewCompletionOutcome, String> {
    let github = ports.github;
    let launch = record
        .launch
        .as_ref()
        .ok_or("workspace_ownership_unverified")?;
    let working_branch = checkout.map_or(launch.branch.as_str(), |present| present.branch);
    let head = checkout.map(|present| present.head);
    let terminal = agent.terminal_id().as_str();
    let bound = binding::bound_execution(state, record, &record.work_id, terminal)
        .ok_or("workspace_ownership_unverified")?;
    let decisions = CompletionDecisions::new(
        state,
        record,
        &record.work_id,
        terminal,
        agent.completion_seq(),
    );
    let _rule = inputs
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
    let review =
        binding::verified_review(state, inputs, github, record, launch, bound.decision_id)?
            .ok_or("workspace_ownership_unverified")?;
    if working_branch != launch.branch {
        return Err("locked_or_changed_worktree".to_owned());
    }
    let evidence = if explicit_review_stop {
        stopped_review_publication(
            state, inputs, github, launch, &review, &decisions, ignored, head, &mut keys,
        )?
    } else {
        review_publication(
            state,
            inputs,
            ports,
            launch,
            &review,
            bound.decision_id,
            terminal,
            &decisions,
            ignored,
            checkout.map(|present| (present.path, present.head)),
            &mut keys,
        )?
    };
    decisions.check_exclusions(&keys, ignored)?;
    let reason = evidence.close_reason();
    let work_terminal =
        evidence.merged.is_some() || evidence.followup_reason.is_some() || evidence.stopped_review;
    let verdict_event = evidence
        .verdict_head
        .as_ref()
        .map(|head_sha| EventId::PullRequestHead {
            pr: review.pr.clone(),
            head_sha: head_sha.clone(),
        });
    let resolution = PublicationResolution {
        publication_verified: reason.is_some(),
        work_terminal,
        review_verdict_published: evidence.review_verdict_published,
        review_event: Some(review.event),
        verdict_event: verdict_event.as_ref(),
        merged_pr: evidence.merged.as_ref(),
    };
    let stale_decisions = decisions.check(&keys, &resolution)?;
    let Some(reason) = reason else {
        return Err("work_not_published_or_completed".to_owned());
    };
    let observed_review = evidence
        .review_verdict_published
        .then(|| ObservedReviewVerdict {
            launch_event: review.event.clone(),
            verdict_event: verdict_event.unwrap_or_else(|| review.event.clone()),
        });
    Ok(ReviewCompletionOutcome {
        request: CloseRequest {
            reason: reason.to_owned(),
            merged_pull_request: evidence.merged,
            repo_root: None,
            branch: None,
        },
        stale_decisions,
        observed_review,
    })
}

fn reviewer_aliases(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    forge: Forge,
    review: &binding::VerifiedReview<'_>,
) -> Result<Vec<String>, String> {
    let live_actor = forge_actor(inputs, github, forge)?;
    let live_actor_id = if forge == Forge::Github {
        github
            .authenticated_actor_id()?
            .map(|actor| actor.to_string())
    } else {
        None
    };
    let mut aliases = vec![
        review.recorded_reviewer.to_owned(),
        review.configured_reviewer.to_owned(),
        live_actor,
    ];
    if let Some(id) = live_actor_id {
        aliases.push(id);
    }
    Ok(aliases)
}

fn open_reviewed_pr_matches_branch(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    launch: &WorkspaceLaunch,
    review_pr: &PullRequestKey,
) -> Result<bool, String> {
    if launch.forge == Forge::Github {
        return github_open_pr_matches_branch(github, launch, review_pr.number());
    }
    let Some(adapter) = inputs
        .adapters
        .iter()
        .find(|adapter| adapter.adapter().supports_forge(launch.forge))
    else {
        return Ok(false);
    };
    let degraded = DegradedScopes::from_adapter_result(adapter);
    if degraded.covers_pr(review_pr) {
        return Ok(false);
    }
    Ok(adapter.pull_requests().iter().any(|pr| {
        pr.key() == *review_pr
            && pr.state() == PullRequestState::Open
            && pr.repository() == &launch.repository
            && pr.forge() == launch.forge
            && pr
                .source_branch()
                .is_some_and(|branch| branch.as_str() == launch.branch)
    }))
}

fn review_verdict_head<'a>(
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    launch: &WorkspaceLaunch,
    review: &binding::VerifiedReview<'a>,
    open_pr_matches_checkout: bool,
    checkout_head: Option<(&Path, &'a CommitSha)>,
) -> Result<Option<&'a CommitSha>, String> {
    if open_pr_matches_checkout {
        return match checkout_head {
            Some((checkout, head)) => {
                let is_descendant = head == review.head_sha
                    || ports.git.is_ancestor(checkout, review.head_sha, head)?;
                Ok(is_descendant.then_some(head))
            }
            None => Ok(Some(review.head_sha)),
        };
    }
    if checkout_head.is_none_or(|(_, head)| head == review.head_sha)
        && open_reviewed_pr_matches_branch(inputs, ports.github, launch, review.pr)?
    {
        return Ok(Some(review.head_sha));
    }
    Ok(None)
}

fn review_verdict_verified(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    launch: &WorkspaceLaunch,
    review: &binding::VerifiedReview<'_>,
    verdict_head: &CommitSha,
) -> Result<bool, String> {
    let verdict_event = if verdict_head == review.head_sha {
        review.event.clone()
    } else {
        EventId::PullRequestHead {
            pr: review.pr.clone(),
            head_sha: verdict_head.clone(),
        }
    };
    if state
        .planning()
        .direct_reviews
        .get(&verdict_event)
        .is_some_and(|entry| entry.verdict_observed)
    {
        return Ok(true);
    }
    let owned_aliases = reviewer_aliases(inputs, ports.github, launch.forge, review)?;
    let aliases: Vec<&str> = owned_aliases.iter().map(String::as_str).collect();
    match launch.forge {
        Forge::Github => ports.github.review_verdict_published(
            &launch.repository,
            review.pr.number(),
            verdict_head,
            &aliases,
        ),
        Forge::Bitbucket => inputs
            .sources
            .iter()
            .find(|source| source.adapter_id() == AdapterId::Bitbucket)
            .map_or(Ok(false), |source| {
                source
                    .cleanup_review_verdict_published(review.pr, verdict_head, &aliases)
                    .map_err(|_| "review_verdict_unavailable".to_owned())
            }),
        Forge::Gitlab => Ok(false),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "stopped review verification joins forge withdrawal lookup, workspace binding and exclusions"
)]
fn stopped_review_publication(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    launch: &WorkspaceLaunch,
    review: &binding::VerifiedReview<'_>,
    decisions: &CompletionDecisions<'_>,
    ignored: &BTreeSet<String>,
    head: Option<&CommitSha>,
    keys: &mut BTreeSet<String>,
) -> Result<ReviewEvidence, String> {
    let key = review.pr.to_string();
    keys.insert(key.clone());
    keys.insert(format!("pr:{key}"));
    decisions.check_exclusions(keys, ignored)?;
    let owned_aliases = reviewer_aliases(inputs, github, launch.forge, review)?;
    let aliases: Vec<&str> = owned_aliases.iter().map(String::as_str).collect();
    let withdrawn = inputs.adapters.iter().any(|adapter| {
        crate::run::review_withdrawal_verified(adapter, review.pr, Some(&launch.branch), &aliases)
    });
    if withdrawn {
        if launch.forge == Forge::Github
            && !github_open_pr_matches_branch(github, launch, review.pr.number())?
        {
            return Err("review_withdrawal_unverified".to_owned());
        }
        return Ok(ReviewEvidence {
            stopped_review: true,
            ..ReviewEvidence::default()
        });
    }
    let prs = pull_requests(
        state,
        inputs,
        github,
        launch,
        Some(&key),
        head,
        Some(review.head_sha),
    )?;
    let evidence = ReviewEvidence::from_pull_requests(prs, keys);
    if evidence.merged.is_some() {
        return Ok(evidence);
    }
    Err("review_withdrawal_unverified".to_owned())
}

#[expect(
    clippy::too_many_arguments,
    reason = "review publication joins forge lookup, follow-up verification, workspace binding and exclusions"
)]
fn review_publication(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    launch: &WorkspaceLaunch,
    review: &binding::VerifiedReview<'_>,
    bound_decision_id: &str,
    terminal: &str,
    decisions: &CompletionDecisions<'_>,
    ignored: &BTreeSet<String>,
    checkout_head: Option<(&Path, &CommitSha)>,
    keys: &mut BTreeSet<String>,
) -> Result<ReviewEvidence, String> {
    let key = review.pr.to_string();
    keys.insert(key.clone());
    keys.insert(format!("pr:{key}"));
    decisions.check_exclusions(keys, ignored)?;
    let prs = pull_requests(
        state,
        inputs,
        ports.github,
        launch,
        Some(&key),
        checkout_head.map(|(_, head)| head),
        Some(review.head_sha),
    )?;
    let mut evidence = ReviewEvidence::from_pull_requests(prs, keys);
    if evidence.merged.is_some() {
        return Ok(evidence);
    }
    let verdict_head = review_verdict_head(
        inputs,
        ports,
        launch,
        review,
        evidence.published.is_some(),
        checkout_head,
    )?;
    evidence.published = None;
    if let Some(head) = verdict_head
        && review_verdict_verified(state, inputs, ports, launch, review, head)?
    {
        evidence.review_verdict_published = true;
        evidence.verdict_head = Some(head.clone());
        return Ok(evidence);
    }
    let Some((checkout, head)) = checkout_head else {
        return Ok(evidence);
    };
    match review_followup::resolve(
        state,
        inputs,
        ports,
        launch,
        review,
        bound_decision_id,
        terminal,
        checkout,
        head,
        decisions,
        ignored,
        keys,
    )? {
        ReviewFollowupOutcome::NotMerged => Ok(evidence),
        ReviewFollowupOutcome::Delivered { merged_pr } => Ok(ReviewEvidence {
            merged: Some(merged_pr),
            followup_reason: Some("review_followup_delivered"),
            ..ReviewEvidence::default()
        }),
        ReviewFollowupOutcome::Disposed { merged_pr } => Ok(ReviewEvidence {
            merged: Some(merged_pr),
            followup_reason: Some("review_followup_disposed"),
            ..ReviewEvidence::default()
        }),
    }
}
