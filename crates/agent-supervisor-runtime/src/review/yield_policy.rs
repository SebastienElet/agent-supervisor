use agent_supervisor_config::{Permission, ReviewYieldPolicy};
use agent_supervisor_forge::{Evaluation, ForgePort, Snapshot, Target, WithdrawReviewOutcome};

use super::{Outcome, Progress, Result};

pub(super) fn same_account(first: &str, second: &str) -> bool {
    first
        .trim_matches(['{', '}'])
        .eq_ignore_ascii_case(second.trim_matches(['{', '}']))
}

pub(super) fn other_reviewers(snapshot: &Snapshot, reviewer: &str) -> Vec<String> {
    snapshot
        .requested_reviewers
        .iter()
        .filter(|assigned| !same_account(assigned, reviewer))
        .cloned()
        .collect()
}

pub(super) fn check_before_start(
    target: &Target,
    forge: &dyn ForgePort,
    reviewer: &str,
    yield_policy: ReviewYieldPolicy,
    snapshot: &Snapshot,
) -> Option<Outcome> {
    if yield_policy.is_disabled() {
        return None;
    }
    let others = other_reviewers(snapshot, reviewer);
    if others.is_empty() {
        return None;
    }
    let list = others.join(", ");
    if yield_policy.allows_withdrawal() {
        let login = snapshot
            .reviewer_logins
            .get(reviewer)
            .map_or(reviewer, String::as_str);
        return Some(match forge.withdraw_review_request(target, login) {
            Ok(WithdrawReviewOutcome::Withdrawn) => Outcome::Yielded(format!(
                "Yielded review to other assigned reviewer(s) ({list}) and withdrew configured review request"
            )),
            Ok(WithdrawReviewOutcome::Unsupported) => Outcome::Yielded(format!(
                "Yielded review to other assigned reviewer(s) ({list}); forge does not support concurrency-safe withdrawal, leaving assignment in place"
            )),
            Err(err) => Outcome::Yielded(format!(
                "Yielded review to other assigned reviewer(s) ({list}); deferred withdrawal ({err})"
            )),
        });
    }
    Some(Outcome::Yielded(format!(
        "Yielded review to other assigned reviewer(s) ({list})"
    )))
}

pub(super) fn check_in_flight_overlap(
    reviewer: &str,
    yield_policy: ReviewYieldPolicy,
    snapshot: &Snapshot,
) -> Option<Outcome> {
    if yield_policy.is_disabled() {
        return None;
    }
    let others = other_reviewers(snapshot, reviewer);
    if others.is_empty() {
        return None;
    }
    Some(Outcome::Human(format!(
        "Reviewer overlap detected while review was running (other reviewer(s): {}); automated submissions and retries paused",
        others.join(", ")
    )))
}

#[expect(
    clippy::too_many_arguments,
    reason = "verifies live snapshot, permissions and yield overlap before each forge write"
)]
pub(super) fn publish(
    target: &Target,
    forge: &dyn ForgePort,
    permissions: &[Permission],
    reviewer: &str,
    yield_policy: ReviewYieldPolicy,
    evaluation: &Evaluation,
    progress: &mut Progress,
    checkpoint: &mut dyn FnMut(&Progress) -> Result<()>,
) -> Result<Outcome> {
    for permission in [Permission::Publish, Permission::Approve, Permission::Merge] {
        if progress.completed.contains(&permission) {
            continue;
        }
        if !permissions.contains(&permission) {
            return Ok(Outcome::Human(format!("Missing {permission:?} permission")));
        }
        if permission != Permission::Publish && target.context != "work" {
            return Ok(Outcome::Human(
                "Automatic approval and merge require the work context".into(),
            ));
        }
        let current = match forge.snapshot(target) {
            Ok(s) => s,
            Err(e) => return Ok(Outcome::Human(e)),
        };
        if let Some(outcome) = check_in_flight_overlap(reviewer, yield_policy, &current) {
            return Ok(outcome);
        }
        if current.head != evaluation.head {
            return Ok(Outcome::Reverify);
        }
        if current.bot != target.bot || !current.open {
            return Ok(Outcome::Human("Bot identity mismatch or closed PR".into()));
        }
        let allowed = match permission {
            Permission::Publish => current.can_publish,
            Permission::Approve => current.can_approve,
            Permission::Merge => current.can_merge,
        };
        if !allowed {
            return Ok(Outcome::Human(format!("Forge denies {permission:?}")));
        }
        if permission != Permission::Publish {
            if evaluation.needs_fix {
                return Ok(Outcome::Human("Review still requires changes".into()));
            }
            if !current.ci_green {
                return Ok(Outcome::WaitingForCi);
            }
            if !current.protections_satisfied || current.additional_approver {
                return Ok(Outcome::Human(
                    "Branch protections or another approver require a human".into(),
                ));
            }
        }
        progress.intent = Some(format!("{permission:?} on {}", evaluation.head));
        checkpoint(progress)?;
        if let Err(failure) = forge.write(target, permission, evaluation) {
            return Ok(Outcome::Human(failure));
        }
        progress.completed.push(permission);
        progress.intent = None;
        checkpoint(progress)?;
    }
    Ok(Outcome::Done)
}
