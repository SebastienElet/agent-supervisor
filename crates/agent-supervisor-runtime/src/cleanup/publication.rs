use std::{collections::BTreeSet, path::Path};

use agent_supervisor_domain::{
    AdapterId, CommitSha, DegradedScopes, EventId, Forge, PullRequestKey, PullRequestState, Tracker,
};
use agent_supervisor_forge::cleanup::CleanupForgePort;
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup, WorkspaceLaunch},
    store::{DecisionId, MachineState},
};

pub(super) use super::ticket::forge_actor;
use super::{
    CleanupInputs, CleanupPorts, binding,
    decisions::{CompletionDecisions, PublicationResolution},
    pull_requests::{Publication, github_open_pr_matches_branch, pull_requests},
    review_followup::{self, ReviewFollowupOutcome},
    ticket::ticket_evidence,
};

pub(super) struct CompletionOutcome {
    pub request: CloseRequest,
    pub stale_decisions: Vec<DecisionId>,
    pub observed_review_event: Option<EventId>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "completion joins workspace binding, forge verification, exclusions and stop basis"
)]
pub(super) fn completion(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    record: &SessionCleanup,
    agent: &AgentSnapshot,
    ignored: &BTreeSet<String>,
    checkout_head: Option<(&Path, &CommitSha)>,
    explicit_review_stop: bool,
) -> Result<CompletionOutcome, String> {
    let github = ports.github;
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
    );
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
    let review =
        binding::verified_review(state, inputs, github, record, launch, bound.decision_id)?;
    let evidence = if explicit_review_stop {
        let review = review.as_ref().ok_or("workspace_ownership_unverified")?;
        stopped_review_publication(
            state,
            inputs,
            github,
            launch,
            review,
            &decisions,
            ignored,
            checkout_head.map(|(_, head)| head),
            &mut keys,
        )?
    } else if let Some(review) = &review {
        review_publication(
            state,
            inputs,
            ports,
            launch,
            review,
            bound.decision_id,
            terminal,
            &decisions,
            ignored,
            checkout_head,
            &mut keys,
        )?
    } else {
        authored_publication(
            state,
            inputs,
            github,
            launch,
            rule,
            work,
            &decisions,
            ignored,
            checkout_head.map(|(_, head)| head),
            &mut keys,
        )?
    };
    finalize_completion(&decisions, &keys, ignored, work, review.as_ref(), evidence)
}

fn finalize_completion(
    decisions: &CompletionDecisions<'_>,
    keys: &BTreeSet<String>,
    ignored: &BTreeSet<String>,
    work: &str,
    review: Option<&binding::VerifiedReview<'_>>,
    evidence: PublicationEvidence,
) -> Result<CompletionOutcome, String> {
    decisions.check_exclusions(keys, ignored)?;
    let reason = evidence.close_reason();
    let work_terminal = evidence.ticket_completed
        || (work.starts_with("pr:")
            && (evidence.merged.is_some()
                || evidence.followup_reason.is_some()
                || evidence.stopped_review));
    let resolution = PublicationResolution {
        publication_verified: reason.is_some(),
        work_terminal,
        review_verdict_published: evidence.review_verdict_published,
        review_event: review.map(|verified| verified.event),
        merged_pr: evidence.merged.as_ref(),
    };
    let stale_decisions = decisions.check(keys, &resolution)?;
    let Some(reason) = reason else {
        return Err("work_not_published_or_completed".to_owned());
    };
    let observed_review_event = evidence
        .review_verdict_published
        .then(|| review.map(|verified| verified.event.clone()))
        .flatten();
    Ok(CompletionOutcome {
        request: CloseRequest {
            reason: reason.to_owned(),
            merged_pull_request: evidence.merged,
        },
        stale_decisions,
        observed_review_event,
    })
}

struct PublicationEvidence {
    published: Option<PullRequestKey>,
    merged: Option<PullRequestKey>,
    followup_reason: Option<&'static str>,
    stopped_review: bool,
    review_verdict_published: bool,
    ticket_completed: bool,
}

impl PublicationEvidence {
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
        } else if self.ticket_completed {
            Some("ticket_completed")
        } else {
            None
        }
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
            followup_reason: None,
            stopped_review: false,
            review_verdict_published: false,
            ticket_completed,
        })
    }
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
            published: None,
            merged: None,
            followup_reason: None,
            stopped_review: true,
            review_verdict_published: false,
            ticket_completed: false,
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
    let evidence = PublicationEvidence::from_pull_requests(prs, None, false, keys)?;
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
    let mut evidence = PublicationEvidence::from_pull_requests(prs, None, false, keys)?;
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
            published: None,
            merged: Some(merged_pr),
            followup_reason: Some("review_followup_delivered"),
            stopped_review: false,
            review_verdict_published: false,
            ticket_completed: false,
        }),
        ReviewFollowupOutcome::Disposed { merged_pr } => Ok(PublicationEvidence {
            published: None,
            merged: Some(merged_pr),
            followup_reason: Some("review_followup_disposed"),
            stopped_review: false,
            review_verdict_published: false,
            ticket_completed: false,
        }),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "authored publication joins ticket ownership, PR author verification and exclusions"
)]
fn authored_publication(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    launch: &WorkspaceLaunch,
    rule: &agent_supervisor_planning::RepositoryRule,
    work: &str,
    decisions: &CompletionDecisions<'_>,
    ignored: &BTreeSet<String>,
    head: Option<&CommitSha>,
    keys: &mut BTreeSet<String>,
) -> Result<PublicationEvidence, String> {
    let user = rule.user.as_deref().ok_or("work_owner_unknown")?;
    let pr_work = work.strip_prefix("pr:");
    let ticket_completed = if let Some(key) = pr_work {
        keys.insert(key.to_owned());
        false
    } else {
        let ticket = ticket_evidence(inputs, github, launch, work)?;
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
    let pull_requests = pull_requests(state, inputs, github, launch, pr_work, head, None)?;
    let owner = if pull_requests.is_empty() || work.contains('#') && pr_work.is_none() {
        user.to_owned()
    } else {
        forge_actor(inputs, github, launch.forge)?
    };
    PublicationEvidence::from_pull_requests(pull_requests, Some(&owner), ticket_completed, keys)
}
