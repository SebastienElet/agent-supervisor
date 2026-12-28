use agent_supervisor_config::{Action, ResolvedWorkflowConfig};
use agent_supervisor_domain::{EventId, Forge, NonEmptyText};
use agent_supervisor_forge::dispatch::DispatchForgePort;
use agent_supervisor_planning::{Candidate, CandidateKind};
use agent_supervisor_store::store::{DecisionRecord, MachineState};

use super::{ci, error};
use crate::run::{RunError, WakeupBatch};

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

pub(super) fn allows_target(
    config: &ResolvedWorkflowConfig,
    kind: CandidateKind,
    destination: Option<&str>,
    author: Option<&str>,
) -> bool {
    if !matches!(kind, CandidateKind::Review | CandidateKind::CiFix) {
        return true;
    }
    allows_value(&config.exclude_destination_branches, destination)
        && (kind != CandidateKind::CiFix
            || !config.ci_fix_only_own_pull_requests
            || config
                .forge_account
                .as_deref()
                .zip(author)
                .is_some_and(|(account, author)| {
                    let account = account.trim_matches(['{', '}']);
                    !account.trim().is_empty()
                        && account.eq_ignore_ascii_case(author.trim_matches(['{', '}']))
                }))
}

pub(super) fn allows_check(config: &ResolvedWorkflowConfig, key: Option<&str>) -> bool {
    allows_value(&config.exclude_ci_check_keys, key)
}

fn allows_value(excluded: &[NonEmptyText], value: Option<&str>) -> bool {
    excluded.is_empty()
        || value.is_some_and(|value| {
            !value.is_empty()
                && value.trim() == value
                && !value.chars().any(char::is_control)
                && !excluded.iter().any(|entry| entry.as_str() == value)
        })
}

pub(in crate::run) fn planning_allows_pr(
    config: &ResolvedWorkflowConfig,
    kind: CandidateKind,
    decision: Option<&DecisionRecord>,
    state: &MachineState,
) -> bool {
    if !matches!(kind, CandidateKind::Review | CandidateKind::CiFix) {
        return true;
    }
    let pr = decision.and_then(|decision| ci::decision_pull_request(decision, state));
    let destination = pr.and_then(|pr| pr.destination_branch().map(NonEmptyText::as_str));
    let author = pr.map(|pr| pr.author().as_str());
    if !allows_target(config, kind, destination, author) {
        return false;
    }
    if kind != CandidateKind::CiFix || config.exclude_ci_check_keys.is_empty() {
        return true;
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
    allows_check(config, key)
}

pub(super) fn verify_before_submit(
    forge: &dyn DispatchForgePort,
    batch: &WakeupBatch,
    kind: CandidateKind,
    state: &MachineState,
    config: &ResolvedWorkflowConfig,
) -> Result<bool, RunError> {
    let Some(pr) = ci::pull_request(batch, state) else {
        return Ok(!matches!(
            kind,
            CandidateKind::Review | CandidateKind::CiFix
        ));
    };
    if kind == CandidateKind::Review && config.review_yield.is_enabled() {
        let Ok(live) = forge.view_pull_request_reviewers(pr.repository(), pr.number().get()) else {
            return Ok(false);
        };
        if live.head_ref_oid.as_deref() != Some(pr.head_sha().as_str()) {
            return Err(error("PR head changed before prompt submission"));
        }
        if !live.is_open
            || live.is_draft
            || !allows_target(
                config,
                kind,
                live.base_ref_name.as_deref(),
                live.author.as_deref(),
            )
        {
            return Ok(false);
        }
        let Some(reviewer) = state
            .planning()
            .direct_reviews
            .get(&pr.head_event_id())
            .map(|review| review.reviewer.as_str())
            .or(config.forge_account.as_deref())
        else {
            return Ok(false);
        };
        return Ok(matches!(
            super::review_yield::evaluate_live_snapshot(reviewer, &live),
            super::review_yield::ReviewYieldEvaluation::SoleReviewer
        ));
    }
    if matches!(kind, CandidateKind::Review | CandidateKind::CiFix)
        && (!config.exclude_destination_branches.is_empty()
            || kind == CandidateKind::CiFix && config.ci_fix_only_own_pull_requests)
    {
        let fresh = forge
            .view_pull_request(pr.repository(), pr.number().get())
            .map_err(error)?;
        if fresh.head_ref_oid.as_deref() != Some(pr.head_sha().as_str()) {
            return Err(error("PR head changed before prompt submission"));
        }
        if !allows_target(
            config,
            kind,
            fresh.base_ref_name.as_deref(),
            fresh.author.as_deref(),
        ) {
            return Ok(false);
        }
    } else {
        ci::verify_head(forge, batch, state)?;
    }
    if kind == CandidateKind::CiFix && !config.exclude_ci_check_keys.is_empty() {
        let Some(id) = batch.decisions.first().and_then(ci::decision_check_id) else {
            return Ok(false);
        };
        let check = forge
            .view_check_run(pr.repository(), pr.head_sha().as_str(), id.as_str())
            .map_err(error)?;
        return Ok(check.head_sha.as_deref() == Some(pr.head_sha().as_str())
            && ci::is_failing_check(&check)
            && allows_check(config, check.key.as_deref()));
    }
    Ok(true)
}
