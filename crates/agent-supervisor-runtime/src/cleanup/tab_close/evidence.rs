use std::collections::BTreeSet;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, Forge, PullRequest, PullRequestKey, PullRequestNumber,
    PullRequestState, RepositoryId, Ticket, TicketState, Tracker,
};
use agent_supervisor_forge::tab_close::{TabCloseForgePort, TabClosePullRequest};
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_store::store::MachineState;

use crate::{cleanup::CleanupConfig, plan::PlanPolicy};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WorkEvidence {
    pub close_reason: &'static str,
    pub merged_pr_head: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkTarget {
    PullRequest(PullRequestKey),
    GithubTicket(RepositoryId),
    LinearTicket,
}

fn parse_pr_key(raw: &str) -> Option<PullRequestKey> {
    let (forge_raw, rest) = raw.split_once(':')?;
    let forge = forge_raw.parse::<Forge>().ok()?;
    let (repo_raw, num_raw) = rest.rsplit_once('#')?;
    let repo = RepositoryId::parse(repo_raw).ok()?;
    let number = PullRequestNumber::new(num_raw.parse().ok()?).ok()?;
    Some(PullRequestKey::new(forge, repo, number))
}

fn classify_work(work_id: &str, repo: &RepositoryId, policy: &PlanPolicy) -> WorkTarget {
    if let Some(raw_pr) = work_id.strip_prefix("pr:")
        && let Some(key) = parse_pr_key(raw_pr)
    {
        return WorkTarget::PullRequest(key);
    }
    if let Some((prefix, _)) = work_id.rsplit_once('#')
        && let Ok(ticket_repo) = RepositoryId::parse(prefix)
    {
        return WorkTarget::GithubTicket(ticket_repo);
    }
    if policy.linear_target(work_id).is_some() {
        return WorkTarget::LinearTicket;
    }
    if work_id.contains('-') && !work_id.contains('/') && !work_id.contains('#') {
        return WorkTarget::LinearTicket;
    }
    WorkTarget::GithubTicket(repo.clone())
}

pub(super) fn expected_repository(
    work_id: &str,
    policy: &PlanPolicy,
    state: &MachineState,
) -> Option<RepositoryId> {
    if let Some(raw_pr) = work_id.strip_prefix("pr:")
        && let Some(key) = parse_pr_key(raw_pr)
    {
        return Some(key.repository().clone());
    }
    if let Some((prefix, _)) = work_id.rsplit_once('#')
        && let Ok(repo) = RepositoryId::parse(prefix)
    {
        return Some(repo);
    }
    if let Some(repo) = policy.linear_target(work_id) {
        return Some(repo.clone());
    }
    state
        .adapters()
        .values()
        .flat_map(AdapterResult::pull_requests)
        .find(|pr| pr_mentions(pr, work_id))
        .map(|pr| pr.repository().clone())
}

pub(super) struct WorkLookup<'a> {
    pub work_id: &'a str,
    pub forge: Forge,
    pub repo: &'a RepositoryId,
    pub branch: Option<&'a str>,
    pub local_head: &'a str,
}

pub(super) fn resolve_work_evidence(
    state: &MachineState,
    policy: &PlanPolicy,
    config: &CleanupConfig,
    forge_port: &dyn TabCloseForgePort,
    lookup: &WorkLookup<'_>,
) -> Result<WorkEvidence, String> {
    let work_id = lookup.work_id;
    let forge = lookup.forge;
    let repo = lookup.repo;
    let branch = lookup.branch;
    let local_head = lookup.local_head;
    let target = classify_work(work_id, repo, policy);
    let pr_owners = collect_pr_owners(repo, policy, config);
    let ticket_owners = collect_ticket_owners(&target, repo, policy, config);

    let mut ticket_completed = false;
    let mut linked_pr_keys: Vec<PullRequestKey> = Vec::new();
    match &target {
        WorkTarget::PullRequest(key) => {
            linked_pr_keys.push(key.clone());
        }
        WorkTarget::GithubTicket(_) | WorkTarget::LinearTicket => {
            let tracker = match &target {
                WorkTarget::GithubTicket(_) => Tracker::GithubIssues,
                WorkTarget::LinearTicket => Tracker::Linear,
                WorkTarget::PullRequest(_) => unreachable_target(),
            };
            if let Some(ticket) = find_snapshot_ticket(state, tracker, work_id) {
                check_ticket_exclusions(ticket.scheduling().labels.as_slice(), config)?;
                check_ticket_ownership(
                    &ticket.scheduling().assignees,
                    ticket.scheduling().author.as_deref(),
                    &ticket_owners,
                    policy.repositories.get(repo).map(|r| r.policy),
                )?;
                ticket_completed = is_completed_ticket_state(ticket.state());
                for raw in &ticket.scheduling().linked_pull_requests {
                    if let Some(key) = parse_pr_key(raw) {
                        linked_pr_keys.push(key);
                    }
                }
            } else if let Ok(live) = forge_port.view_ticket(tracker, Some(repo), work_id) {
                check_ticket_exclusions(&live.labels, config)?;
                check_ticket_ownership(
                    &live.assignees,
                    live.author.as_deref(),
                    &ticket_owners,
                    policy.repositories.get(repo).map(|r| r.policy),
                )?;
                ticket_completed = is_completed_ticket_state(&live.state);
            }
        }
    }

    let snapshot_prs = matching_snapshot_prs(state, forge, repo, work_id, branch, &linked_pr_keys);
    let mut saw_draft = false;
    if !snapshot_prs.is_empty() {
        if let Some(evidence) = evaluate_snapshot_prs(&snapshot_prs, &pr_owners, &mut saw_draft)? {
            return Ok(evidence);
        }
    } else if !ticket_completed {
        let live_prs = fetch_live_prs(forge_port, &target, forge, repo, branch)?;
        if let Some(evidence) =
            evaluate_live_prs(&live_prs, &pr_owners, local_head, &mut saw_draft)?
        {
            return Ok(evidence);
        }
    }

    if ticket_completed {
        return Ok(WorkEvidence {
            close_reason: "completed_ticket",
            merged_pr_head: None,
        });
    }
    if saw_draft {
        return Err("pr_draft".to_owned());
    }
    Err("work_not_finished".to_owned())
}

const fn unreachable_target() -> Tracker {
    Tracker::Linear
}

fn find_snapshot_ticket<'a>(
    state: &'a MachineState,
    tracker: Tracker,
    work_id: &str,
) -> Option<&'a Ticket> {
    let adapter = match tracker {
        Tracker::GithubIssues => AdapterId::Github,
        Tracker::Linear => AdapterId::Linear,
        Tracker::GitlabIssues => AdapterId::Gitlab,
    };
    state
        .adapter(adapter)?
        .tickets()
        .iter()
        .find(|ticket| ticket.key().as_str() == work_id)
}

fn matching_snapshot_prs<'a>(
    state: &'a MachineState,
    forge: Forge,
    repo: &RepositoryId,
    work_id: &str,
    branch: Option<&str>,
    linked_keys: &[PullRequestKey],
) -> Vec<&'a PullRequest> {
    state
        .adapters()
        .values()
        .filter(|adapter| adapter.adapter().supports_forge(forge))
        .flat_map(AdapterResult::pull_requests)
        .filter(|pr| {
            pr.forge() == forge
                && pr.repository().as_str().eq_ignore_ascii_case(repo.as_str())
                && (linked_keys.iter().any(|key| key == &pr.key())
                    || branch
                        .is_some_and(|b| pr.source_branch().is_some_and(|src| src.as_str() == b))
                    || pr_mentions(pr, work_id))
        })
        .collect()
}

fn evaluate_snapshot_prs(
    prs: &[&PullRequest],
    owners: &BTreeSet<String>,
    saw_draft: &mut bool,
) -> Result<Option<WorkEvidence>, String> {
    let mut merged_head: Option<String> = None;
    for pr in prs {
        let mut effective_owners = owners.clone();
        if let Some(viewer) = pr.review_viewer() {
            effective_owners.insert(normalize_actor(viewer.as_str()));
        }
        check_pr_author(Some(pr.author().as_str()), &effective_owners)?;
        match pr.state() {
            PullRequestState::Open => {
                if pr.is_draft() {
                    *saw_draft = true;
                } else {
                    return Ok(Some(WorkEvidence {
                        close_reason: "open_pr",
                        merged_pr_head: None,
                    }));
                }
            }
            PullRequestState::Merged => {
                merged_head = Some(pr.head_sha().as_str().to_owned());
            }
            PullRequestState::Closed => {}
        }
    }
    Ok(merged_head.map(|head| WorkEvidence {
        close_reason: "merged_pr",
        merged_pr_head: Some(head),
    }))
}

fn fetch_live_prs(
    forge_port: &dyn TabCloseForgePort,
    target: &WorkTarget,
    forge: Forge,
    repo: &RepositoryId,
    branch: Option<&str>,
) -> Result<Vec<TabClosePullRequest>, String> {
    if let WorkTarget::PullRequest(key) = target {
        return match forge_port.view_pull_request(forge, repo, key.number().get()) {
            Ok(pr) => Ok(vec![pr]),
            Err(err) if err == "not_found" => Ok(Vec::new()),
            Err(err) => Err(err),
        };
    }
    let Some(branch) = branch.filter(|b| !matches!(*b, "main" | "master")) else {
        return Ok(Vec::new());
    };
    forge_port.list_pull_requests_for_branch(forge, repo, branch)
}

fn evaluate_live_prs(
    prs: &[TabClosePullRequest],
    owners: &BTreeSet<String>,
    local_head: &str,
    saw_draft: &mut bool,
) -> Result<Option<WorkEvidence>, String> {
    let mut merged: Vec<&TabClosePullRequest> = Vec::new();
    for pr in prs {
        check_pr_author(pr.author.as_deref(), owners)?;
        match pr.state {
            PullRequestState::Open => {
                if pr.is_draft {
                    *saw_draft = true;
                } else {
                    return Ok(Some(WorkEvidence {
                        close_reason: "open_pr",
                        merged_pr_head: None,
                    }));
                }
            }
            PullRequestState::Merged => merged.push(pr),
            PullRequestState::Closed => {}
        }
    }
    if let Some(exact) = merged
        .iter()
        .find(|pr| pr.head_ref_oid.as_str() == local_head)
    {
        return Ok(Some(WorkEvidence {
            close_reason: "merged_pr",
            merged_pr_head: Some(exact.head_ref_oid.as_str().to_owned()),
        }));
    }
    Ok(merged
        .into_iter()
        .max_by_key(|pr| pr.number)
        .map(|pr| WorkEvidence {
            close_reason: "merged_pr",
            merged_pr_head: Some(pr.head_ref_oid.as_str().to_owned()),
        }))
}

fn collect_pr_owners(
    repo: &RepositoryId,
    policy: &PlanPolicy,
    config: &CleanupConfig,
) -> BTreeSet<String> {
    let mut owners = BTreeSet::new();
    if let Some(user) = policy
        .repositories
        .get(repo)
        .and_then(|rule| rule.user.as_deref())
    {
        insert_actor(&mut owners, user);
    }
    if let Some(list) = config.repo_owners.get(repo) {
        for owner in list {
            insert_actor(&mut owners, owner);
        }
    }
    owners
}

fn collect_ticket_owners(
    target: &WorkTarget,
    repo: &RepositoryId,
    policy: &PlanPolicy,
    config: &CleanupConfig,
) -> BTreeSet<String> {
    let mut owners = collect_pr_owners(repo, policy, config);
    if matches!(target, WorkTarget::LinearTicket)
        && let Some(assignee) = config.linear_assignee_id.as_deref()
    {
        insert_actor(&mut owners, assignee);
    }
    owners
}

fn insert_actor(set: &mut BTreeSet<String>, raw: &str) {
    let normalized = normalize_actor(raw);
    if !normalized.is_empty() {
        set.insert(normalized);
    }
}

fn normalize_actor(raw: &str) -> String {
    raw.trim().trim_matches(['{', '}']).to_ascii_lowercase()
}

fn check_pr_author(author: Option<&str>, owners: &BTreeSet<String>) -> Result<(), String> {
    let Some(author) = author.filter(|value| !value.trim().is_empty()) else {
        return Err("owned_by_other".to_owned());
    };
    if owners.is_empty() || !owners.contains(&normalize_actor(author)) {
        return Err("owned_by_other".to_owned());
    }
    Ok(())
}

fn check_ticket_ownership(
    assignees: &[String],
    author: Option<&str>,
    owners: &BTreeSet<String>,
    repo_policy: Option<RepositoryPolicy>,
) -> Result<(), String> {
    if owners.is_empty() {
        return Err("owned_by_other".to_owned());
    }
    if !assignees.is_empty() {
        if assignees
            .iter()
            .any(|assignee| !owners.contains(&normalize_actor(assignee)))
        {
            return Err("owned_by_other".to_owned());
        }
        return Ok(());
    }
    if repo_policy == Some(RepositoryPolicy::Trusted)
        && author.is_some_and(|a| owners.contains(&normalize_actor(a)))
    {
        return Ok(());
    }
    Err("owned_by_other".to_owned())
}

fn check_ticket_exclusions(labels: &[String], config: &CleanupConfig) -> Result<(), String> {
    if labels.iter().any(|label| {
        label.eq_ignore_ascii_case("no-agent")
            || config
                .exclude_labels
                .iter()
                .any(|excluded| excluded.eq_ignore_ascii_case(label))
    }) {
        return Err("excluded_item".to_owned());
    }
    Ok(())
}

fn is_completed_ticket_state(state: &TicketState) -> bool {
    matches!(
        state.as_str(),
        "in_review" | "done" | "completed" | "closed"
    )
}

fn pr_mentions(pr: &PullRequest, work_id: &str) -> bool {
    if work_id.starts_with("pr:") {
        return false;
    }
    agent_supervisor_domain::mentions_ticket_key(pr.title().as_str(), work_id)
        || pr.source_branch().is_some_and(|branch| {
            agent_supervisor_domain::mentions_ticket_key(branch.as_str(), work_id)
        })
}
