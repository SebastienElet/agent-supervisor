use std::collections::BTreeSet;

use agent_supervisor_domain::{EventId, PullRequestKey, PullRequestState, Tracker};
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
    pull_requests::{Publication, PullRequestLookup, branch_pull_requests},
    review::{review_publication, stopped_review_publication},
    squash,
    ticket::{TicketDeliveryState, ticket_evidence},
    workspace::PresentCheckout,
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
    checkout: Option<PresentCheckout<'_>>,
    explicit_review_stop: bool,
) -> Result<CompletionOutcome, String> {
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
    if review.is_some() && working_branch != launch.branch {
        return Err("locked_or_changed_worktree".to_owned());
    }
    let evidence = if explicit_review_stop {
        let review = review.as_ref().ok_or("workspace_ownership_unverified")?;
        stopped_review_publication(
            state, inputs, github, launch, review, &decisions, ignored, head, &mut keys,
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
            checkout.map(|present| (present.path, present.head)),
            &mut keys,
        )?
    } else {
        authored_publication(
            state, inputs, ports, launch, rule, work, &bound, agent, &decisions, ignored, checkout,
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
    let work_terminal = evidence.ticket_state == TicketDeliveryState::Completed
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

#[derive(Default)]
pub(super) struct PublicationEvidence {
    pub(super) published: Option<PullRequestKey>,
    pub(super) merged: Option<PullRequestKey>,
    pub(super) followup_reason: Option<&'static str>,
    pub(super) stopped_review: bool,
    pub(super) review_verdict_published: bool,
    pub(super) ticket_state: TicketDeliveryState,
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
        } else {
            match self.ticket_state {
                TicketDeliveryState::Completed => Some("ticket_completed"),
                TicketDeliveryState::InReview => Some("ticket_in_review"),
                TicketDeliveryState::Active => None,
            }
        }
    }

    pub(super) fn from_pull_requests(
        pull_requests: Vec<Publication>,
        required_author: Option<&str>,
        ticket_state: TicketDeliveryState,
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
            ticket_state,
            ..Self::default()
        })
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "authored publication joins ticket ownership, PR author verification, squash proof and exclusions"
)]
fn authored_publication(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    launch: &WorkspaceLaunch,
    rule: &agent_supervisor_planning::RepositoryRule,
    work: &str,
    bound: &binding::BoundExecution<'_>,
    agent: &AgentSnapshot,
    decisions: &CompletionDecisions<'_>,
    ignored: &BTreeSet<String>,
    checkout: Option<PresentCheckout<'_>>,
    keys: &mut BTreeSet<String>,
) -> Result<PublicationEvidence, String> {
    let working_branch = checkout.map_or(launch.branch.as_str(), |present| present.branch);
    let head = checkout.map(|present| present.head);
    let github = ports.github;
    let user = rule.user.as_deref().ok_or("work_owner_unknown")?;
    let pr_work = work.strip_prefix("pr:");
    let ticket = if let Some(key) = pr_work {
        keys.insert(key.to_owned());
        None
    } else {
        let ticket = ticket_evidence(inputs, github, launch, work)?;
        if ticket.tracker == Tracker::Linear
            && inputs.policy.linear_target(work) != Some(&launch.repository)
        {
            return Err("repository_changed".to_owned());
        }
        ticket.verify_owner(rule.policy, user)?;
        keys.insert(ticket.key.clone());
        keys.extend(ticket.pull_requests.iter().cloned());
        Some(ticket)
    };
    decisions.check_exclusions(keys, ignored)?;
    let branch_prs = branch_pull_requests(
        state,
        inputs,
        github,
        &PullRequestLookup {
            launch,
            branch: working_branch,
            pr_work,
            head,
            reviewed_head: None,
        },
    )?;
    let owner = if branch_prs.exact.is_empty() || work.contains('#') && pr_work.is_none() {
        user.to_owned()
    } else {
        forge_actor(inputs, github, launch.forge)?
    };
    let ticket_state = match ticket.as_ref().map(|ticket| ticket.delivery_state) {
        Some(TicketDeliveryState::Completed) => TicketDeliveryState::Completed,
        Some(TicketDeliveryState::InReview)
            if ticket.as_ref().is_some_and(|ticket| {
                !ticket.has_open_pull_request
                    && ticket.pull_requests.is_empty()
                    && !ticket.forge_pull_requests_unavailable
                    && branch_prs.forge_verified
                    && branch_prs.exact.is_empty()
                    && !branch_prs.has_open_pr
                    && branch_prs.merged_candidates.is_empty()
                    && ticket.updated_at.as_ref().is_some_and(|updated_at| {
                        bound.completion.is_some_and(|completion| {
                            completion.confirmed
                                && Some(completion.completion_seq) == agent.completion_seq()
                                && updated_at < &completion.observed_at
                        })
                    })
            }) =>
        {
            TicketDeliveryState::InReview
        }
        _ => TicketDeliveryState::Active,
    };
    let mut evidence = PublicationEvidence::from_pull_requests(
        branch_prs.exact,
        Some(&owner),
        ticket_state,
        keys,
    )?;
    if evidence.merged.is_none()
        && evidence.published.is_none()
        && !branch_prs.has_open_pr
        && !branch_prs.merged_candidates.is_empty()
        && let Some(present) = checkout
        && !(evidence.ticket_state == TicketDeliveryState::Completed
            && ports.git.remote_contains(present.path, present.head)?)
    {
        let expected_author = if work.contains('#') && pr_work.is_none() {
            user.to_owned()
        } else {
            forge_actor(inputs, github, launch.forge)?
        };
        evidence.merged = squash::verify_merged_branch(
            inputs,
            ports,
            launch,
            &expected_author,
            &branch_prs.merged_candidates,
            decisions,
            ignored,
            (present.path, present.head),
            keys,
        )?;
    }
    Ok(evidence)
}
