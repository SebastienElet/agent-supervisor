use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{
    EventSubject, Forge, NonEmptyText, RepositoryId, Timestamp, Tracker,
};
use agent_supervisor_process::git::GitDispatchPort;
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, MachineState, RunLock,
};

use super::WORKTREE_COLLISION_PREFIX;
use crate::{
    plan::PlanPolicy,
    run::{
        RunError,
        dispatch::{DispatchConfig, herdr::verify_colliding_checkout},
    },
};

const WORKTREE_COLLISION_RESOLVED_REASON: &str = "Colliding worktree checkout resolved";
const COLLISION_REASON_SUFFIX: &str = "; resolve or remove it before relaunch";

struct LegacyCollisionInfo<'a> {
    checkout_path: PathBuf,
    repository: Option<&'a str>,
    expected_branch: Option<&'a str>,
}

pub(in crate::run::dispatch) fn reconcile_worktree_collisions(
    config: &DispatchConfig,
    git_port: &dyn GitDispatchPort,
    lock: &RunLock,
    state: &mut MachineState,
    policy: &PlanPolicy,
    now: &Timestamp,
) -> Result<(), RunError> {
    let parked: Vec<(DecisionId, String)> = state
        .decisions()
        .iter()
        .filter_map(|decision| {
            let reason = collision_wait_reason(decision)?;
            Some((decision.id().clone(), reason.to_owned()))
        })
        .collect();

    let active_collision_ids: BTreeSet<&DecisionId> = parked.iter().map(|(id, _)| id).collect();
    let before_count = state.planning().worktree_collisions.len();
    state
        .planning_mut()
        .worktree_collisions
        .retain(|id, _| active_collision_ids.contains(id));
    let mut changed = state.planning().worktree_collisions.len() != before_count;

    let mut resolved_ids = Vec::new();
    for (id, reason) in &parked {
        let Some(decision) = state.active_decision(id) else {
            continue;
        };
        if is_collision_resolved(config, git_port, state, policy, decision, reason) {
            resolved_ids.push(id.clone());
        }
    }

    if !resolved_ids.is_empty() {
        let cleared_reason = NonEmptyText::parse(WORKTREE_COLLISION_RESOLVED_REASON)
            .map_err(RunError::Validation)?;
        for id in resolved_ids {
            state
                .resume_resolved_human_wait(&id, now.clone(), cleared_reason.clone())
                .map_err(RunError::Store)?;
        }
        changed = true;
    }

    if changed {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    Ok(())
}

fn collision_wait_reason(decision: &DecisionRecord) -> Option<&str> {
    if decision.status() != DecisionStatus::AwaitingHuman {
        return None;
    }
    if decision
        .human_context()
        .is_some_and(|context| context.question.is_some())
    {
        return None;
    }
    decision
        .transitions()
        .last()
        .and_then(|transition| transition.reason())
        .map(NonEmptyText::as_str)
        .filter(|reason| reason.starts_with(WORKTREE_COLLISION_PREFIX))
}

fn is_collision_resolved(
    config: &DispatchConfig,
    git_port: &dyn GitDispatchPort,
    state: &MachineState,
    policy: &PlanPolicy,
    decision: &DecisionRecord,
    reason: &str,
) -> bool {
    if let Some(collision) = state.planning().worktree_collisions.get(decision.id()) {
        return checkout_collision_cleared(
            git_port,
            &collision.checkout_path,
            Some((
                collision.forge,
                collision.repository.as_str(),
                collision.expected_branch.as_str(),
            )),
        );
    }

    let Some(legacy) = parse_legacy_collision_reason(reason) else {
        return false;
    };
    let target = resolve_legacy_target(config, policy, decision, &legacy);
    checkout_collision_cleared(
        git_port,
        &legacy.checkout_path,
        target
            .as_ref()
            .map(|(forge, repo, branch)| (*forge, repo.as_str(), branch.as_str())),
    )
}

fn checkout_collision_cleared(
    git_port: &dyn GitDispatchPort,
    checkout_path: &Path,
    expected: Option<(Forge, &str, &str)>,
) -> bool {
    if !checkout_path.is_absolute() {
        return false;
    }
    match fs::symlink_metadata(checkout_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => true,
        Err(_) => false,
        Ok(_) => expected.is_some_and(|(forge, repository, branch)| {
            verify_colliding_checkout(git_port, checkout_path, forge, repository, branch).is_ok()
        }),
    }
}

fn parse_legacy_collision_reason(reason: &str) -> Option<LegacyCollisionInfo<'_>> {
    let body = reason
        .strip_prefix(WORKTREE_COLLISION_PREFIX)?
        .strip_prefix('\'')?
        .strip_suffix(COLLISION_REASON_SUFFIX)?;

    let (path, repository, expected_branch) = if let Some((path, rest)) =
        body.rsplit_once("' is not an accessible checkout directory for ")
    {
        let (repo, branch) = rest.strip_suffix("')")?.rsplit_once(" ('")?;
        (path, Some(repo), Some(branch))
    } else if let Some((path, repo)) = body.rsplit_once("' does not belong to ") {
        (path, Some(repo), None)
    } else if let Some((path, repo)) = body.rsplit_once("' repository could not be verified for ") {
        (path, Some(repo), None)
    } else if let Some((path, rest)) =
        body.rsplit_once("' branch could not be verified (expected '")
    {
        let branch = rest.strip_suffix("')")?;
        (path, None, Some(branch))
    } else if let Some((path, rest)) =
        body.rsplit_once("' is on a detached HEAD instead of expected branch '")
    {
        let branch = rest.strip_suffix('\'')?;
        (path, None, Some(branch))
    } else if let Some((path, rest)) = body.rsplit_once("' is on branch '") {
        let (_, branch) = rest
            .strip_suffix('\'')?
            .rsplit_once("' instead of expected branch '")?;
        (path, None, Some(branch))
    } else {
        return None;
    };

    let checkout_path = PathBuf::from(path);
    if !checkout_path.is_absolute() {
        return None;
    }
    Some(LegacyCollisionInfo {
        checkout_path,
        repository,
        expected_branch,
    })
}

fn resolve_legacy_target(
    config: &DispatchConfig,
    policy: &PlanPolicy,
    decision: &DecisionRecord,
    legacy: &LegacyCollisionInfo<'_>,
) -> Option<(Forge, RepositoryId, String)> {
    let expected_branch = legacy
        .expected_branch
        .filter(|branch| !branch.is_empty())?
        .to_owned();
    let (event_forge, event_repo) = decision_forge_and_repo(decision, policy);
    let repository = legacy
        .repository
        .and_then(|raw| RepositoryId::parse(raw).ok())
        .or(event_repo)?;
    let forge = config
        .entry(&repository)
        .map(|entry| Forge::from(entry.forge))
        .or_else(|| policy.repository_forges.get(&repository).copied())
        .or(event_forge)?;
    Some((forge, repository, expected_branch))
}

fn decision_forge_and_repo(
    decision: &DecisionRecord,
    policy: &PlanPolicy,
) -> (Option<Forge>, Option<RepositoryId>) {
    for event in decision.event_ids() {
        match event.subject() {
            EventSubject::PullRequest(pr) => {
                return (Some(pr.forge()), Some(pr.repository().clone()));
            }
            EventSubject::Ticket {
                tracker: Tracker::GithubIssues,
                ticket_id,
            } => {
                let repo = ticket_id
                    .as_str()
                    .rsplit_once('#')
                    .and_then(|(raw, _)| RepositoryId::parse(raw).ok());
                return (Some(Forge::Github), repo);
            }
            EventSubject::Ticket {
                tracker: Tracker::Linear,
                ticket_id,
            } => {
                let repo = policy.linear_target(ticket_id.as_str()).cloned();
                let forge = repo
                    .as_ref()
                    .and_then(|r| policy.repository_forges.get(r).copied());
                return (forge, repo);
            }
            EventSubject::Ticket {
                tracker: Tracker::GitlabIssues,
                ..
            }
            | EventSubject::Herdr { .. } => {}
        }
    }
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_six_legacy_collision_reason_formats() -> Result<(), Box<dyn std::error::Error>> {
        let cases = [
            (
                "colliding worktree checkout '/tmp/wt' is not an accessible checkout directory for acme-corp/service ('issue-1-workflow'); resolve or remove it before relaunch",
                "/tmp/wt",
                Some("acme-corp/service"),
                Some("issue-1-workflow"),
            ),
            (
                "colliding worktree checkout '/tmp/wt' does not belong to acme-corp/service; resolve or remove it before relaunch",
                "/tmp/wt",
                Some("acme-corp/service"),
                None,
            ),
            (
                "colliding worktree checkout '/tmp/wt' repository could not be verified for acme-corp/service; resolve or remove it before relaunch",
                "/tmp/wt",
                Some("acme-corp/service"),
                None,
            ),
            (
                "colliding worktree checkout '/tmp/wt' branch could not be verified (expected 'DEMO-1-workflow'); resolve or remove it before relaunch",
                "/tmp/wt",
                None,
                Some("DEMO-1-workflow"),
            ),
            (
                "colliding worktree checkout '/tmp/wt' is on a detached HEAD instead of expected branch 'DEMO-1-workflow'; resolve or remove it before relaunch",
                "/tmp/wt",
                None,
                Some("DEMO-1-workflow"),
            ),
            (
                "colliding worktree checkout '/tmp/wt' is on branch 'fix/other' instead of expected branch 'DEMO-1-workflow'; resolve or remove it before relaunch",
                "/tmp/wt",
                None,
                Some("DEMO-1-workflow"),
            ),
        ];

        for (reason, path, repo, branch) in cases {
            let parsed = parse_legacy_collision_reason(reason)
                .ok_or_else(|| format!("expected to parse: {reason}"))?;
            assert_eq!(parsed.checkout_path, PathBuf::from(path));
            assert_eq!(parsed.repository, repo);
            assert_eq!(parsed.expected_branch, branch);
        }
        Ok(())
    }

    #[test]
    fn rejects_relative_and_unrecognized_legacy_collision_reasons() {
        for invalid in [
            "colliding worktree checkout 'relative/wt' is on branch 'other' instead of expected branch 'DEMO-1-workflow'; resolve or remove it before relaunch",
            "colliding worktree checkout '/tmp/wt' unexpected message; resolve or remove it before relaunch",
            "colliding worktree checkout '/tmp/wt' is on branch 'other' instead of expected branch 'DEMO-1-workflow'",
            "unrelated human wait reason",
        ] {
            assert!(
                parse_legacy_collision_reason(invalid).is_none(),
                "expected fail-closed None for: {invalid}"
            );
        }
    }
}
