use super::{ReevaluationOutcome, find_pr};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, CiConclusion, CiRun, CiStatus, EventId, ExternalId, PullRequestKey,
    PullRequestState,
};
use std::collections::BTreeMap;
use std::num::NonZeroU32;

pub(super) fn evaluate_ci_failure(
    event_ids: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    for event in event_ids {
        if let EventId::PullRequestHead { pr, head_sha } = event
            && find_pr(adapters, pr).is_none_or(|current| current.head_sha() != head_sha)
        {
            return ReevaluationOutcome::Obsolete {
                reason: "CI failure belongs to an earlier PR head".to_owned(),
            };
        }
    }
    let mut matched_any = false;
    for event in event_ids {
        let EventId::CiRun {
            pr, ci_id, attempt, ..
        } = event
        else {
            continue;
        };
        matched_any = true;
        let Some(pull_request) = find_pr(adapters, pr) else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("pull request {pr} is no longer open"),
            };
        };
        if pull_request.state() != PullRequestState::Open {
            return ReevaluationOutcome::Obsolete {
                reason: format!("pull request {pr} is no longer open"),
            };
        }
        let Some(current_run) = pull_request
            .ci_runs()
            .iter()
            .find(|run| run.id() == ci_id && run.attempt() == *attempt)
        else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("CI run `{ci_id}` attempt {attempt} is no longer present on {pr}"),
            };
        };
        if !is_failing_ci_run(current_run) {
            return ReevaluationOutcome::Obsolete {
                reason: format!("CI run `{ci_id}` attempt {attempt} is no longer failing on {pr}"),
            };
        }
        let superseded_by_id = pull_request
            .ci_runs()
            .iter()
            .any(|run| run.id() == ci_id && run.attempt() > *attempt);
        let superseded_by_name = pull_request.ci_runs().iter().any(|run| {
            run.name() == current_run.name()
                && (run.attempt() > *attempt
                    || (run.conclusion() == Some(CiConclusion::Success)
                        && run.updated_at() > current_run.updated_at()))
        });
        if superseded_by_id || superseded_by_name {
            return ReevaluationOutcome::Obsolete {
                reason: format!(
                    "CI failure `{}` attempt {attempt} was superseded on {pr}",
                    current_run.name()
                ),
            };
        }
    }

    if matched_any {
        ReevaluationOutcome::Justified
    } else {
        ReevaluationOutcome::Obsolete {
            reason: "ci_failure decision lacks a CI run event".to_owned(),
        }
    }
}

pub(super) fn evaluate_ci_passed(
    event_ids: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    let mut pr_key: Option<&PullRequestKey> = None;
    let mut expected_runs: Vec<(&ExternalId, NonZeroU32)> = Vec::new();
    for event in event_ids {
        if let EventId::CiRun {
            pr,
            ci_id,
            attempt,
            conclusion: CiConclusion::Success,
        } = event
        {
            pr_key = Some(pr);
            expected_runs.push((ci_id, *attempt));
        }
    }

    let Some(pr_key) = pr_key else {
        return ReevaluationOutcome::Obsolete {
            reason: "ci_passed decision lacks a passing CI run event".to_owned(),
        };
    };
    let Some(pull_request) = find_pr(adapters, pr_key) else {
        return ReevaluationOutcome::Obsolete {
            reason: format!("pull request {pr_key} is no longer open"),
        };
    };
    if pull_request.state() != PullRequestState::Open {
        return ReevaluationOutcome::Obsolete {
            reason: format!("pull request {pr_key} is no longer open"),
        };
    }
    if pull_request.is_draft() {
        return ReevaluationOutcome::Obsolete {
            reason: format!("pull request {pr_key} is marked as draft"),
        };
    }
    if pull_request.ci_runs().is_empty() {
        return ReevaluationOutcome::Obsolete {
            reason: format!("pull request {pr_key} has no CI runs"),
        };
    }

    let latest_by_name = latest_ci_runs_by_name(pull_request.ci_runs());
    for latest in latest_by_name.values() {
        match latest.status() {
            CiStatus::Queued | CiStatus::InProgress => {
                return ReevaluationOutcome::Obsolete {
                    reason: format!(
                        "pull request {pr_key} has CI check `{}` still running",
                        latest.name()
                    ),
                };
            }
            CiStatus::Completed => {
                if is_failing_ci_run(latest) || latest.conclusion() == Some(CiConclusion::Cancelled)
                {
                    return ReevaluationOutcome::Obsolete {
                        reason: format!(
                            "pull request {pr_key} has failing CI check `{}`",
                            latest.name()
                        ),
                    };
                }
            }
        }
    }

    for (ci_id, attempt) in expected_runs {
        let Some(run) = pull_request
            .ci_runs()
            .iter()
            .find(|r| r.id() == ci_id && r.attempt() == attempt)
        else {
            return ReevaluationOutcome::Obsolete {
                reason: format!(
                    "CI run `{ci_id}` attempt {attempt} is no longer present on {pr_key}"
                ),
            };
        };
        if run.conclusion() != Some(CiConclusion::Success) {
            return ReevaluationOutcome::Obsolete {
                reason: format!("CI run `{ci_id}` attempt {attempt} is not passing on {pr_key}"),
            };
        }
        let superseded = pull_request
            .ci_runs()
            .iter()
            .any(|other| other.id() == ci_id && other.attempt() > attempt);
        if superseded {
            return ReevaluationOutcome::Obsolete {
                reason: format!("CI run `{ci_id}` attempt {attempt} was superseded on {pr_key}"),
            };
        }
    }

    ReevaluationOutcome::Justified
}

fn latest_ci_runs_by_name<'a>(runs: &'a [CiRun]) -> BTreeMap<&'a str, &'a CiRun> {
    let mut latest: BTreeMap<&'a str, &'a CiRun> = BTreeMap::new();
    for run in runs {
        let name = run.name().as_str();
        let should_replace = latest.get(name).is_none_or(|existing| {
            run.attempt() > existing.attempt()
                || (run.attempt() == existing.attempt() && run.updated_at() > existing.updated_at())
        });
        if should_replace {
            latest.insert(name, run);
        }
    }
    latest
}

const fn is_failing_ci_run(run: &CiRun) -> bool {
    matches!(
        run.conclusion(),
        Some(CiConclusion::Failure | CiConclusion::TimedOut | CiConclusion::ActionRequired)
    )
}
