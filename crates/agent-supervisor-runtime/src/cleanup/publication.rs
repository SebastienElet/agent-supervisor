use std::collections::BTreeSet;

use agent_supervisor_domain::{
    AdapterId, CommitSha, DegradedScopes, Forge, PartialErrorScope, PullRequestKey,
    PullRequestNumber, PullRequestState, Ticket, Tracker,
};
use agent_supervisor_forge::cleanup::CleanupForgePort;
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup},
    control::work_key,
    store::{DecisionId, MachineState},
};

use super::{CleanupInputs, binding, decisions::CompletionDecisions};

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
    let publication_verified =
        evidence.merged.is_some() || evidence.published.is_some() || evidence.ticket_completed;
    let superseded = decisions.check(&keys, publication_verified)?;

    let reason = if evidence.merged.is_some() {
        "pull_request_merged"
    } else if evidence.published.is_some() {
        "pull_request_ready"
    } else if evidence.ticket_completed {
        "ticket_completed"
    } else {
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
    launch: &agent_supervisor_store::cleanup::WorkspaceLaunch,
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
    launch: &agent_supervisor_store::cleanup::WorkspaceLaunch,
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

struct TicketEvidence {
    tracker: Tracker,
    key: String,
    completed: bool,
    author: Option<String>,
    assignees: Vec<String>,
    labels: Vec<String>,
    pull_requests: Vec<String>,
}

impl TicketEvidence {
    fn verify_owner(&self, policy: RepositoryPolicy, user: &str) -> Result<(), String> {
        if self.labels.iter().any(|label| {
            label.eq_ignore_ascii_case("no-agent") || label.eq_ignore_ascii_case("needs-design")
        }) {
            return Err("ticket_excluded".to_owned());
        }
        if self
            .assignees
            .iter()
            .any(|assignee| !assignee.eq_ignore_ascii_case(user))
        {
            return Err("work_owned_by_someone_else".to_owned());
        }
        let assigned = self
            .assignees
            .iter()
            .any(|assignee| assignee.eq_ignore_ascii_case(user));
        let trusted = policy == RepositoryPolicy::Trusted
            && self
                .author
                .as_ref()
                .is_some_and(|author| author.eq_ignore_ascii_case(user));
        if !assigned && !trusted {
            return Err("work_owner_unknown".to_owned());
        }
        Ok(())
    }
}

impl From<&Ticket> for TicketEvidence {
    fn from(ticket: &Ticket) -> Self {
        let metadata = ticket.scheduling();
        Self {
            tracker: ticket.tracker(),
            key: work_key(&ticket.event_id()),
            completed: matches!(
                (ticket.tracker(), ticket.state().as_str()),
                (Tracker::Linear, "done" | "completed") | (Tracker::GithubIssues, "closed")
            ),
            author: metadata.author.clone(),
            assignees: metadata.assignees.clone(),
            labels: metadata.labels.clone(),
            pull_requests: metadata
                .linked_pull_requests
                .iter()
                .cloned()
                .chain(
                    metadata
                        .unresolved_pull_requests
                        .iter()
                        .map(ToString::to_string),
                )
                .collect(),
        }
    }
}

fn ticket_evidence(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    launch: &agent_supervisor_store::cleanup::WorkspaceLaunch,
    work: &str,
) -> Result<TicketEvidence, String> {
    let github_issue = work.rsplit_once('#');
    if github_issue.is_some_and(|(repo, _)| {
        launch.forge != Forge::Github || !repo.eq_ignore_ascii_case(launch.repository.as_str())
    }) {
        return Err("repository_changed".to_owned());
    }
    let adapter_id = if github_issue.is_some() {
        AdapterId::Github
    } else {
        AdapterId::Linear
    };
    let adapter = inputs
        .adapters
        .iter()
        .find(|adapter| adapter.adapter() == adapter_id)
        .ok_or("ticket_source_unavailable")?;
    if let Some(ticket) = adapter
        .tickets()
        .iter()
        .find(|ticket| ticket.key().as_str() == work)
    {
        if DegradedScopes::from_adapter_result(adapter).covers_ticket(
            ticket.tracker(),
            ticket.id(),
            Some(ticket),
        ) || !ticket.scheduling().complete
        {
            return Err("ticket_metadata_unavailable".to_owned());
        }
        return Ok(ticket.into());
    }
    if adapter
        .partial_errors()
        .iter()
        .any(|error| error.scope() == &PartialErrorScope::Adapter)
    {
        return Err("ticket_source_unavailable".to_owned());
    }
    if let Some((_, number)) = github_issue {
        let number = number
            .parse::<u64>()
            .ok()
            .and_then(|number| PullRequestNumber::new(number).ok())
            .ok_or("invalid_ticket_number")?;
        let issue = github.view_issue(&launch.repository, number)?;
        return Ok(TicketEvidence {
            tracker: Tracker::GithubIssues,
            key: format!("{}:{}", Tracker::GithubIssues, issue.id),
            completed: issue.state == "CLOSED" && issue.state_reason == "COMPLETED",
            author: Some(issue.author.login.to_string()),
            assignees: issue
                .assignees
                .into_iter()
                .map(|author| author.login.to_string())
                .collect(),
            labels: issue.labels.into_iter().map(|label| label.name).collect(),
            pull_requests: Vec::new(),
        });
    }
    inputs
        .sources
        .iter()
        .find(|source| source.adapter_id() == AdapterId::Linear)
        .ok_or("ticket_unavailable_or_excluded")?
        .cleanup_ticket(work)
        .map_err(|_| "ticket_lookup_failed".to_owned())?
        .as_ref()
        .filter(|ticket| ticket.scheduling().complete)
        .map(TicketEvidence::from)
        .ok_or_else(|| "ticket_unavailable_or_excluded".to_owned())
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
        .ok_or_else(|| "forge_actor_unavailable".to_owned())
}

struct Publication {
    key: PullRequestKey,
    state: PullRequestState,
    draft: bool,
    author: String,
}

fn pull_requests(
    inputs: &CleanupInputs<'_>,
    github: &dyn CleanupForgePort,
    launch: &agent_supervisor_store::cleanup::WorkspaceLaunch,
    pr_work: Option<&str>,
    head: &CommitSha,
    reviewed_head: Option<&CommitSha>,
) -> Result<Vec<Publication>, String> {
    let Some(adapter) = inputs
        .adapters
        .iter()
        .find(|adapter| adapter.adapter().supports_forge(launch.forge))
    else {
        return Ok(Vec::new());
    };
    let allowed_key = |key: &PullRequestKey| pr_work.is_none_or(|work| work == key.to_string());
    let head_matches = |state: PullRequestState, pr_head: &CommitSha| {
        pr_head == head
            || (state == PullRequestState::Merged
                && reviewed_head.is_some_and(|reviewed| reviewed == head))
    };
    if launch.forge == Forge::Github {
        return Ok(github
            .list_pull_requests_for_branch(&launch.repository, &launch.branch)?
            .into_iter()
            .filter_map(|row| {
                let key = PullRequestKey::new(Forge::Github, launch.repository.clone(), row.number);
                let pr = row.pull_request;
                let state = match pr.state.as_str() {
                    "OPEN" => PullRequestState::Open,
                    "MERGED" => PullRequestState::Merged,
                    _ => return None,
                };
                if !allowed_key(&key)
                    || pr.is_cross_repository
                    || pr.head_ref_name != launch.branch
                    || !head_matches(state, &pr.head_ref_oid)
                {
                    return None;
                }
                Some(Publication {
                    key,
                    state,
                    draft: pr.is_draft,
                    author: pr.author.login.to_string(),
                })
            })
            .collect());
    }
    let degraded = DegradedScopes::from_adapter_result(adapter);
    Ok(adapter
        .pull_requests()
        .iter()
        .filter_map(|pr| {
            let key = pr.key();
            (allowed_key(&key)
                && !degraded.covers_pr(&key)
                && pr.repository() == &launch.repository
                && pr.forge() == launch.forge
                && pr
                    .source_branch()
                    .is_some_and(|branch| branch.as_str() == launch.branch)
                && matches!(
                    pr.state(),
                    PullRequestState::Open | PullRequestState::Merged
                )
                && head_matches(pr.state(), pr.head_sha()))
            .then(|| Publication {
                key,
                state: pr.state(),
                draft: pr.is_draft(),
                author: pr.author().to_string(),
            })
        })
        .collect())
}
