use agent_supervisor_config::{Action, ResolvedWorkflowConfig};
use agent_supervisor_domain::{AdapterResult, CommitSha, EventId, Forge, NonEmptyText};
use agent_supervisor_forge::dispatch::DispatchForgePort;
use agent_supervisor_planning::{Candidate, CandidateKind};
use agent_supervisor_store::store::{DecisionRecord, MachineState};

use super::{HeadCheck, check_live_pr_head, ci, error};
use crate::run::{RunError, WakeupBatch};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::run) enum PrScopeOutcome {
    Allowed,
    ExcludedByPolicy(&'static str),
    Unavailable,
}

impl PrScopeOutcome {
    const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::ExcludedByPolicy(reason), _) | (_, Self::ExcludedByPolicy(reason)) => {
                Self::ExcludedByPolicy(reason)
            }
            (Self::Unavailable, _) | (_, Self::Unavailable) => Self::Unavailable,
            (Self::Allowed, Self::Allowed) => Self::Allowed,
        }
    }
}

pub(in crate::run) fn direct_review_step(
    resolved: &ResolvedWorkflowConfig,
    candidate: &Candidate,
    decision: &DecisionRecord,
    state: &MachineState,
) -> bool {
    resolved.review.is_none()
        && super::workflow::selected_step(resolved, candidate, Some(decision), state).is_ok_and(
            |(_, _, step)| {
                step.action == Some(Action::Agent)
                    && step
                        .on
                        .iter()
                        .flatten()
                        .any(|event| event == "review_requested")
            },
        )
}

pub(in crate::run) fn target_scope(
    config: &ResolvedWorkflowConfig,
    kind: CandidateKind,
    destination: Option<&str>,
    author: Option<&str>,
) -> PrScopeOutcome {
    if !matches!(kind, CandidateKind::Review | CandidateKind::CiFix) {
        return PrScopeOutcome::Allowed;
    }
    value_scope(
        &config.exclude_destination_branches,
        destination,
        "Excluded by policy: destination branch is excluded",
    )
    .combine(owner_scope(config, kind, author))
}

fn owner_scope(
    config: &ResolvedWorkflowConfig,
    kind: CandidateKind,
    author: Option<&str>,
) -> PrScopeOutcome {
    if kind != CandidateKind::CiFix || !config.ci_fix_only_own_pull_requests {
        return PrScopeOutcome::Allowed;
    }
    let Some(account) = config
        .forge_account
        .as_deref()
        .map(|account| account.trim_matches(['{', '}']))
        .filter(|account| !account.trim().is_empty())
    else {
        return PrScopeOutcome::Unavailable;
    };
    let Some(author) = author
        .map(|author| author.trim_matches(['{', '}']))
        .filter(|author| !author.trim().is_empty())
    else {
        return PrScopeOutcome::Unavailable;
    };
    if account.eq_ignore_ascii_case(author) {
        PrScopeOutcome::Allowed
    } else {
        PrScopeOutcome::ExcludedByPolicy(
            "Excluded by policy: pull request is not authored by configured account",
        )
    }
}

pub(super) fn allows_target(
    config: &ResolvedWorkflowConfig,
    kind: CandidateKind,
    destination: Option<&str>,
    author: Option<&str>,
) -> bool {
    target_scope(config, kind, destination, author) == PrScopeOutcome::Allowed
}

fn check_scope(config: &ResolvedWorkflowConfig, key: Option<&str>) -> PrScopeOutcome {
    value_scope(
        &config.exclude_ci_check_keys,
        key,
        "Excluded by policy: CI check key is excluded",
    )
}

pub(super) fn allows_check(config: &ResolvedWorkflowConfig, key: Option<&str>) -> bool {
    check_scope(config, key) == PrScopeOutcome::Allowed
}

fn value_scope(
    excluded: &[NonEmptyText],
    value: Option<&str>,
    excluded_reason: &'static str,
) -> PrScopeOutcome {
    if excluded.is_empty() {
        return PrScopeOutcome::Allowed;
    }
    let Some(value) = value else {
        return PrScopeOutcome::Unavailable;
    };
    if value.is_empty() || value.trim() != value || value.chars().any(char::is_control) {
        return PrScopeOutcome::Unavailable;
    }
    if excluded.iter().any(|entry| entry.as_str() == value) {
        PrScopeOutcome::ExcludedByPolicy(excluded_reason)
    } else {
        PrScopeOutcome::Allowed
    }
}

pub(in crate::run) fn planning_pr_scope(
    config: &ResolvedWorkflowConfig,
    kind: CandidateKind,
    candidate_id: Option<&str>,
    decision: Option<&DecisionRecord>,
    state: &MachineState,
) -> PrScopeOutcome {
    if !matches!(kind, CandidateKind::Review | CandidateKind::CiFix) {
        return PrScopeOutcome::Allowed;
    }
    let pr = decision
        .and_then(|decision| ci::decision_pull_request(decision, state))
        .or_else(|| {
            candidate_id
                .and_then(|id| id.strip_prefix("review-incomplete:"))
                .and_then(|pr_key| {
                    state
                        .adapters()
                        .values()
                        .flat_map(AdapterResult::pull_requests)
                        .find(|pr| pr.key().to_string() == pr_key)
                })
        });
    let destination = pr.and_then(|pr| pr.destination_branch().map(NonEmptyText::as_str));
    let author = pr.map(|pr| pr.author().as_str());
    let target = target_scope(config, kind, destination, author);
    if kind != CandidateKind::CiFix || config.exclude_ci_check_keys.is_empty() {
        return target;
    }
    let check = decision
        .into_iter()
        .flat_map(DecisionRecord::event_ids)
        .find_map(|event| {
            if let EventId::CiRun { ci_id, attempt, .. } = event {
                Some((ci_id, *attempt))
            } else {
                None
            }
        });
    let key = pr.zip(check).and_then(|(pr, (id, attempt))| {
        let run = pr
            .ci_runs()
            .iter()
            .find(|run| run.id() == id && run.attempt() == attempt)?;
        if pr.forge() == Forge::Bitbucket && id.as_str().starts_with("pipeline/") {
            Some("pipeline")
        } else {
            Some(run.name().as_str())
        }
    });
    target.combine(check_scope(config, key))
}

pub(super) enum PreSubmitVerification {
    Proceed,
    Skip,
    PrHeadChanged(CommitSha),
}

pub(super) fn verify_before_submit(
    forge: &dyn DispatchForgePort,
    batch: &WakeupBatch,
    kind: CandidateKind,
    state: &MachineState,
    config: &ResolvedWorkflowConfig,
) -> Result<PreSubmitVerification, RunError> {
    let Some(pr) = ci::pull_request(batch, state) else {
        return Ok(
            if matches!(kind, CandidateKind::Review | CandidateKind::CiFix) {
                PreSubmitVerification::Skip
            } else {
                PreSubmitVerification::Proceed
            },
        );
    };
    if kind == CandidateKind::Review && config.review_yield.is_enabled() {
        return verify_review_yield_before_submit(forge, batch, pr, state, config);
    }
    if matches!(kind, CandidateKind::Review | CandidateKind::CiFix)
        && (!config.exclude_destination_branches.is_empty()
            || kind == CandidateKind::CiFix && config.ci_fix_only_own_pull_requests)
    {
        let fresh = forge
            .view_pull_request(pr.repository(), pr.number().get())
            .map_err(error)?;
        match check_live_pr_head(pr.head_sha(), fresh.head_ref_oid.as_deref()) {
            HeadCheck::Match => {}
            HeadCheck::Moved(live_head) => {
                return Ok(PreSubmitVerification::PrHeadChanged(live_head));
            }
            HeadCheck::MissingOrInvalid => {
                return Err(error("PR head changed before prompt submission"));
            }
        }
        if !allows_target(
            config,
            kind,
            fresh.base_ref_name.as_deref(),
            fresh.author.as_deref(),
        ) {
            return Ok(PreSubmitVerification::Skip);
        }
    } else if let Some(live_head) = ci::verify_head(forge, batch, state)? {
        return Ok(PreSubmitVerification::PrHeadChanged(live_head));
    }
    if kind == CandidateKind::CiFix && !config.exclude_ci_check_keys.is_empty() {
        let Some(id) = batch.decisions.first().and_then(ci::decision_check_id) else {
            return Ok(PreSubmitVerification::Skip);
        };
        let check = forge
            .view_check_run(pr.repository(), pr.head_sha().as_str(), id.as_str())
            .map_err(error)?;
        return Ok(
            if check.head_sha.as_deref() == Some(pr.head_sha().as_str())
                && ci::is_failing_check(&check)
                && allows_check(config, check.key.as_deref())
            {
                PreSubmitVerification::Proceed
            } else {
                PreSubmitVerification::Skip
            },
        );
    }
    Ok(PreSubmitVerification::Proceed)
}

fn verify_review_yield_before_submit(
    forge: &dyn DispatchForgePort,
    batch: &WakeupBatch,
    pr: &agent_supervisor_domain::PullRequest,
    state: &MachineState,
    config: &ResolvedWorkflowConfig,
) -> Result<PreSubmitVerification, RunError> {
    let Ok(live) = forge.view_pull_request_reviewers(pr.repository(), pr.number().get()) else {
        return Ok(PreSubmitVerification::Skip);
    };
    match check_live_pr_head(pr.head_sha(), live.head_ref_oid.as_deref()) {
        HeadCheck::Match => {}
        HeadCheck::Moved(live_head) => {
            return Ok(PreSubmitVerification::PrHeadChanged(live_head));
        }
        HeadCheck::MissingOrInvalid => {
            return Err(error("PR head changed before prompt submission"));
        }
    }
    if !live.is_open
        || live.is_draft
        || !allows_target(
            config,
            CandidateKind::Review,
            live.base_ref_name.as_deref(),
            live.author.as_deref(),
        )
    {
        return Ok(PreSubmitVerification::Skip);
    }
    let Some(reviewer) = state
        .planning()
        .direct_reviews
        .get(&pr.head_event_id())
        .map(|review| review.reviewer.as_str())
        .or(config.forge_account.as_deref())
    else {
        return Ok(PreSubmitVerification::Skip);
    };
    let allow_approved_unassigned = batch
        .decisions
        .first()
        .is_some_and(super::is_merge_queue_recovery_decision);
    Ok(
        if matches!(
            super::review_yield::evaluate_live_snapshot_with_recovery(
                reviewer,
                &live,
                allow_approved_unassigned,
            ),
            super::review_yield::ReviewYieldEvaluation::SoleReviewer
        ) {
            PreSubmitVerification::Proceed
        } else {
            PreSubmitVerification::Skip
        },
    )
}
