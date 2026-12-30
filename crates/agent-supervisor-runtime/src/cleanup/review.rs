use std::{collections::BTreeSet, path::Path};

use agent_supervisor_domain::{
    AdapterId, CommitSha, DegradedScopes, Forge, PullRequestKey, PullRequestState,
};
use agent_supervisor_forge::cleanup::CleanupForgePort;
use agent_supervisor_store::{cleanup::WorkspaceLaunch, store::MachineState};

use super::{
    CleanupInputs, CleanupPorts, binding,
    decisions::CompletionDecisions,
    publication::{PublicationEvidence, forge_actor},
    pull_requests::{github_open_pr_matches_branch, pull_requests},
    review_followup::{self, ReviewFollowupOutcome},
    ticket::TicketDeliveryState,
};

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

fn review_verdict_verified(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    launch: &WorkspaceLaunch,
    review: &binding::VerifiedReview<'_>,
) -> Result<bool, String> {
    if state
        .planning()
        .direct_reviews
        .get(review.event)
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
            review.head_sha,
            &aliases,
        ),
        Forge::Bitbucket => inputs
            .sources
            .iter()
            .find(|source| source.adapter_id() == AdapterId::Bitbucket)
            .map_or(Ok(false), |source| {
                source
                    .cleanup_review_verdict_published(review.pr, review.head_sha, &aliases)
                    .map_err(|_| "review_verdict_unavailable".to_owned())
            }),
        Forge::Gitlab => Ok(false),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "stopped review verification joins forge withdrawal lookup, workspace binding and exclusions"
)]
pub(super) fn stopped_review_publication(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    launch: &WorkspaceLaunch,
    review: &binding::VerifiedReview<'_>,
    decisions: &CompletionDecisions<'_>,
    ignored: &BTreeSet<String>,
    head: Option<&CommitSha>,
    keys: &mut BTreeSet<String>,
) -> Result<PublicationEvidence, String> {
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
        return Ok(PublicationEvidence {
            stopped_review: true,
            ..PublicationEvidence::default()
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
    let evidence =
        PublicationEvidence::from_pull_requests(prs, None, TicketDeliveryState::Active, keys)?;
    if evidence.merged.is_some() {
        return Ok(evidence);
    }
    Err("review_withdrawal_unverified".to_owned())
}

#[expect(
    clippy::too_many_arguments,
    reason = "review publication joins forge lookup, follow-up verification, workspace binding and exclusions"
)]
pub(super) fn review_publication(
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
) -> Result<PublicationEvidence, String> {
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
    let mut evidence =
        PublicationEvidence::from_pull_requests(prs, None, TicketDeliveryState::Active, keys)?;
    if evidence.merged.is_some() {
        return Ok(evidence);
    }
    let open_review_head_aligned = evidence.published.is_some()
        || (checkout_head.is_none_or(|(_, head)| head == review.head_sha)
            && open_reviewed_pr_matches_branch(inputs, ports.github, launch, review.pr)?);
    evidence.published = None;
    if open_review_head_aligned && review_verdict_verified(state, inputs, ports, launch, review)? {
        evidence.review_verdict_published = true;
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
        ReviewFollowupOutcome::Delivered { merged_pr } => Ok(PublicationEvidence {
            merged: Some(merged_pr),
            followup_reason: Some("review_followup_delivered"),
            ..PublicationEvidence::default()
        }),
        ReviewFollowupOutcome::Disposed { merged_pr } => Ok(PublicationEvidence {
            merged: Some(merged_pr),
            followup_reason: Some("review_followup_disposed"),
            ..PublicationEvidence::default()
        }),
    }
}
