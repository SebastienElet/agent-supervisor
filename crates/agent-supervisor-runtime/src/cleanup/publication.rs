use std::collections::BTreeSet;

use agent_supervisor_domain::{CommitSha, PullRequestKey, PullRequestState, Tracker};
use agent_supervisor_forge::cleanup::CleanupForgePort;
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup, WorkspaceLaunch},
    store::{DecisionId, MachineState},
};

pub(super) use super::ticket::forge_actor;
use super::{
    CleanupInputs, binding,
    decisions::CompletionDecisions,
    pull_requests::{Publication, pull_requests},
    ticket::ticket_evidence,
};

pub(super) fn completion(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    record: &SessionCleanup,
    agent: &AgentSnapshot,
    ignored: &BTreeSet<String>,
    head: &CommitSha,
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
    let review =
        binding::verified_review(state, inputs, github, record, launch, bound.decision_id)?;
    let evidence = if let Some(review) = &review {
        review_publication(
            inputs, github, launch, review, &decisions, ignored, head, &mut keys,
        )?
    } else {
        authored_publication(
            inputs, github, launch, rule, work, &decisions, ignored, head, &mut keys,
        )?
    };
    decisions.check_exclusions(&keys, ignored)?;
    let reason = evidence.close_reason();
    let superseded = decisions.check(&keys, reason.is_some())?;
    let Some(reason) = reason else {
        return Err("work_not_published_or_completed".to_owned());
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
}

impl PublicationEvidence {
    const fn close_reason(&self) -> Option<&'static str> {
        if self.merged.is_some() {
            Some("pull_request_merged")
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
            ticket_completed,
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
    let prs = pull_requests(
        inputs,
        github,
        launch,
        Some(&key),
        head,
        Some(review.head_sha),
    )?;
    PublicationEvidence::from_pull_requests(prs, None, false, keys)
}

#[expect(
    clippy::too_many_arguments,
    reason = "authored publication joins ticket ownership, PR author verification and exclusions"
)]
fn authored_publication(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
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
    let pull_requests = pull_requests(inputs, github, launch, pr_work, head, None)?;
    let owner = if pull_requests.is_empty() || work.contains('#') && pr_work.is_none() {
        user.to_owned()
    } else {
        forge_actor(inputs, github, launch.forge)?
    };
    PublicationEvidence::from_pull_requests(pull_requests, Some(&owner), ticket_completed, keys)
}
