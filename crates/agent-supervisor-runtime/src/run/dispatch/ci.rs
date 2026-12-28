use agent_supervisor_domain::{
    AdapterResult, CommitSha, EventId, ExternalId, Forge, NonEmptyText, PullRequest,
};
use agent_supervisor_forge::dispatch::{CheckRunEvidence, DispatchForgePort};
use agent_supervisor_planning::{Candidate, CandidateKind};
use agent_supervisor_process::{
    git::GitDispatchPort,
    herdr::{AgentStatus, HerdrControlPort, HerdrSnapshot},
};
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, MachineState};

use super::{
    DispatchConfig,
    ci_logs::{CheckClassification, check_fingerprint, classify_check_run},
    error, recovery,
};
use crate::{
    plan::PlanPolicy,
    run::{CiInterventionAction, KIND_CI_FAILURE, KIND_CI_INTERVENTION, RunError, WakeupBatch},
};

const MAX_CI_FIX_ATTEMPTS: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    Code,
    Infrastructure,
    Unknown,
}

#[must_use]
pub fn classify_failure(text: &str) -> FailureClass {
    let text = text.to_ascii_lowercase();
    if [
        "service unavailable",
        "internal server error",
        "502 bad gateway",
        "503",
        "runner lost",
        "runner has lost",
        "failed to download",
        "connection reset",
        "rate limit",
        "no space left",
        "infrastructure",
        "outage",
        "temporary failure in name resolution",
    ]
    .iter()
    .any(|pattern| text.contains(pattern))
    {
        FailureClass::Infrastructure
    } else if [
        "test failed",
        "tests failed",
        "test result: failed",
        "assertion",
        "error[e",
        "compilation failed",
        "could not compile",
        "clippy",
        "formatting",
        "lint error",
        "type error",
        "syntaxerror",
    ]
    .iter()
    .any(|pattern| text.contains(pattern))
    {
        FailureClass::Code
    } else {
        FailureClass::Unknown
    }
}

pub(super) fn pull_request<'a>(
    batch: &WakeupBatch,
    state: &'a MachineState,
) -> Option<&'a PullRequest> {
    decision_pull_request(batch.decisions.first()?, state)
}

pub(super) fn decision_pull_request<'a>(
    decision: &DecisionRecord,
    state: &'a MachineState,
) -> Option<&'a PullRequest> {
    let key = decision.event_ids().iter().find_map(|event| match event {
        EventId::CiRun { pr, .. }
        | EventId::PullRequestHead { pr, .. }
        | EventId::Review { pr, .. }
        | EventId::Comment { pr, .. }
        | EventId::Task { pr, .. } => Some(pr),
        EventId::Ticket { .. } | EventId::TicketComment { .. } | EventId::Herdr { .. } => None,
    })?;
    state
        .adapters()
        .values()
        .flat_map(AdapterResult::pull_requests)
        .find(|pr| &pr.key() == key)
}

pub(super) fn decision_check_id(decision: &DecisionRecord) -> Option<&ExternalId> {
    decision.event_ids().iter().find_map(|event| {
        if let EventId::CiRun { ci_id, .. } = event {
            Some(ci_id)
        } else {
            None
        }
    })
}

fn decision_recorded_head(decision: &DecisionRecord) -> Option<&str> {
    decision.event_ids().iter().find_map(|event| {
        if let EventId::PullRequestHead { head_sha, .. } = event {
            Some(head_sha.as_str())
        } else {
            None
        }
    })
}

pub(super) fn is_failing_check(check: &CheckRunEvidence) -> bool {
    check.status.as_deref() == Some("completed")
        && matches!(
            check.conclusion.as_deref(),
            Some("failure" | "timed_out" | "action_required")
        )
}

struct CheckInspection {
    pr_key: String,
    fingerprint: String,
    expected_head: CommitSha,
    classification: CheckClassification,
}

fn inspect(
    forge: &dyn DispatchForgePort,
    batch: &WakeupBatch,
    state: &MachineState,
    config: &agent_supervisor_config::ResolvedWorkflowConfig,
) -> Result<Option<CheckInspection>, RunError> {
    let pr = pull_request(batch, state).ok_or_else(|| error("CI failure has no current PR"))?;
    let decision = batch
        .decisions
        .first()
        .ok_or_else(|| error("CI failure has no decision"))?;
    let event = decision_check_id(decision).ok_or_else(|| error("CI failure has no check ID"))?;
    let recorded_head = decision_recorded_head(decision);
    let expected_head = pr.head_sha();
    let check = forge
        .view_check_run(pr.repository(), expected_head.as_str(), event.as_str())
        .map_err(error)?;
    let current_head = forge
        .view_pull_request_head(pr.repository(), pr.number().get())
        .map_err(error)?;
    if recorded_head.is_some_and(|head| head != expected_head.as_str())
        || check.head_sha.as_deref() != Some(expected_head.as_str())
        || current_head.as_deref() != Some(expected_head.as_str())
        || !is_failing_check(&check)
    {
        return Err(error(
            "CI failure does not belong to the current failing PR head",
        ));
    }
    if !super::scope::allows_check(config, check.key.as_deref()) {
        return Ok(None);
    }
    let fingerprint = check_fingerprint(pr, expected_head.as_str(), event.as_str());
    if state.planning().ci_failures.contains(&fingerprint) {
        return Ok(None);
    }
    let cached_diagnostic = state
        .planning()
        .ci_log_diagnostics
        .get(&fingerprint)
        .map(String::as_str);
    let classification = classify_check_run(forge, pr, event.as_str(), &check, cached_diagnostic);
    Ok(Some(CheckInspection {
        pr_key: pr.key().to_string(),
        fingerprint,
        expected_head: expected_head.clone(),
        classification,
    }))
}

pub(super) fn evaluate_intervention(
    config: &DispatchConfig,
    forge: &dyn DispatchForgePort,
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
    eligible: &[DecisionRecord],
) -> Result<CiInterventionAction, RunError> {
    let Some(pr) = decision_pull_request(decision, state) else {
        return Ok(CiInterventionAction::Obsolete {
            reason: "pull request is no longer open".to_owned(),
        });
    };
    let Some(ci_id) = decision_check_id(decision) else {
        return Ok(CiInterventionAction::Obsolete {
            reason: "ci_intervention decision lacks a CI run event".to_owned(),
        });
    };
    let expected_head = pr.head_sha().as_str();
    let check = forge
        .view_check_run(pr.repository(), expected_head, ci_id.as_str())
        .map_err(error)?;
    let current_head = forge
        .view_pull_request_head(pr.repository(), pr.number().get())
        .map_err(error)?;
    if decision_recorded_head(decision).is_some_and(|head| head != expected_head)
        || current_head.as_deref() != Some(expected_head)
        || check.head_sha.as_deref() != Some(expected_head)
    {
        return Ok(CiInterventionAction::Obsolete {
            reason: "CI failure belongs to an earlier PR head".to_owned(),
        });
    }
    if !is_failing_check(&check) {
        return Ok(CiInterventionAction::Obsolete {
            reason: "CI failure is no longer failing on the current PR head".to_owned(),
        });
    }
    let attempts = state
        .planning()
        .ci_attempts
        .get(&pr.key().to_string())
        .copied()
        .unwrap_or(0);
    if attempts >= MAX_CI_FIX_ATTEMPTS {
        return Ok(CiInterventionAction::Deliver);
    }
    if !super::workflow::can_locally_handle_ci_failed(config, policy, pr, state)? {
        return Ok(CiInterventionAction::Deliver);
    }
    let work_id = crate::run::planning::pr_work_id(&pr.key().to_string(), state);
    let active_local_execution =
        state
            .planning()
            .executions
            .get(&work_id)
            .is_some_and(|execution| {
                herdr.agents().iter().any(|agent| {
                    agent.terminal_id().as_str() == execution.terminal_id
                        && (!execution.verified
                            || matches!(
                                agent.status(),
                                AgentStatus::Working | AgentStatus::Unknown
                            ))
                })
            });
    let pending_local_ci_failure = eligible.iter().any(|other| {
        other.id() != decision.id()
            && other.status() == DecisionStatus::Pending
            && other.kind().as_str() == KIND_CI_FAILURE
            && decision_pull_request(other, state)
                .is_some_and(|other_pr| other_pr.key() == pr.key())
    });
    if active_local_execution || pending_local_ci_failure {
        return Ok(CiInterventionAction::SuppressLocallyHandled);
    }
    let fingerprint = check_fingerprint(pr, expected_head, ci_id.as_str());
    let cached_diagnostic = state
        .planning()
        .ci_log_diagnostics
        .get(&fingerprint)
        .map(String::as_str);
    let classification = classify_check_run(forge, pr, ci_id.as_str(), &check, cached_diagnostic);
    match classification.class {
        FailureClass::Code => Ok(CiInterventionAction::SuppressLocallyHandled),
        FailureClass::Infrastructure | FailureClass::Unknown => {
            if classification.newly_recorded
                && let Some(diagnostic) = classification.log_diagnostic
            {
                Ok(CiInterventionAction::DeliverLogUnavailable {
                    fingerprint,
                    diagnostic,
                })
            } else {
                Ok(CiInterventionAction::Deliver)
            }
        }
    }
}

pub(super) struct CiFixContext {
    pub pr_key: String,
    pub fingerprint: String,
    pub expected_head: CommitSha,
}

pub(super) enum CiGate {
    Skip,
    Launch(Option<CiFixContext>),
}

pub(super) fn gate(
    forge_port: &dyn DispatchForgePort,
    batch: &WakeupBatch,
    candidate: &Candidate,
    state: &mut MachineState,
    config: &agent_supervisor_config::ResolvedWorkflowConfig,
) -> Result<CiGate, RunError> {
    if candidate.kind != CandidateKind::CiFix {
        return Ok(CiGate::Launch(None));
    }
    let Some(CheckInspection {
        pr_key,
        fingerprint,
        expected_head,
        classification,
    }) = inspect(forge_port, batch, state, config)?
    else {
        return Ok(CiGate::Skip);
    };
    if let Some(diagnostic) = &classification.log_diagnostic {
        state
            .planning_mut()
            .ci_log_diagnostics
            .insert(fingerprint.clone(), diagnostic.clone());
    }
    let attempts = state
        .planning()
        .ci_attempts
        .get(&pr_key)
        .copied()
        .unwrap_or(0);
    let message = match classification.class {
        FailureClass::Infrastructure => Some(
            "External outage or transient infrastructure failure; no code fix launched".to_owned(),
        ),
        FailureClass::Unknown => Some(classification.log_diagnostic.as_deref().map_or_else(
            || "CI failure cause is unknown; human diagnosis required".to_owned(),
            |diagnostic| {
                format!("CI failure cause is unknown; human diagnosis required ({diagnostic})")
            },
        )),
        FailureClass::Code if attempts >= MAX_CI_FIX_ATTEMPTS => {
            Some("Two CI fix attempts exhausted; human intervention required".to_owned())
        }
        FailureClass::Code => None,
    };
    if let Some(message) = message {
        recovery::alert(
            state,
            &batch.decisions,
            KIND_CI_INTERVENTION,
            &message,
            &batch.evaluated_at,
        )?;
        state.planning_mut().ci_failures.insert(fingerprint);
        for decision in &batch.decisions {
            if state
                .active_decision(decision.id())
                .is_some_and(|decision| decision.status() == DecisionStatus::Pending)
            {
                state
                    .mark_decision_obsolete(
                        decision.id(),
                        batch.evaluated_at.clone(),
                        NonEmptyText::parse(message.as_str()).map_err(RunError::Validation)?,
                    )
                    .map_err(RunError::Store)?;
            }
        }
        return Ok(CiGate::Skip);
    }
    Ok(CiGate::Launch(Some(CiFixContext {
        pr_key,
        fingerprint,
        expected_head,
    })))
}

pub(super) fn verify_head(
    forge: &dyn DispatchForgePort,
    batch: &WakeupBatch,
    state: &MachineState,
) -> Result<(), RunError> {
    if let Some(pr) = pull_request(batch, state) {
        let current_head = forge
            .view_pull_request_head(pr.repository(), pr.number().get())
            .map_err(error)?;
        if current_head.as_deref() != Some(pr.head_sha().as_str()) {
            return Err(error("PR head changed before prompt submission"));
        }
    }
    Ok(())
}

pub(super) enum LocalCheckoutCheck {
    Verified(super::Session),
    TransientSkip,
    Mismatch(String),
}

pub(super) fn verify_local_checkout(
    herdr: &dyn HerdrControlPort,
    git: &dyn GitDispatchPort,
    session: &super::Session,
    forge: Forge,
    repository: &str,
    branch: &str,
    expected_head: &CommitSha,
) -> LocalCheckoutCheck {
    let Ok(snapshot) = herdr.snapshot() else {
        return LocalCheckoutCheck::TransientSkip;
    };
    let prefix = recovery::STALE_CHECKOUT_PREFIX;
    let expected = super::herdr::sanitize_reason_value(branch);
    let verified = match super::herdr::terminal_checkout(&snapshot, session) {
        super::herdr::TerminalCheckoutLookup::Ready(verified) => verified,
        super::herdr::TerminalCheckoutLookup::Busy => return LocalCheckoutCheck::TransientSkip,
        super::herdr::TerminalCheckoutLookup::Unverifiable => {
            return LocalCheckoutCheck::Mismatch(format!(
                "{prefix}session '{}' checkout could not be verified for {repository} ('{expected}'); inspect before relaunch",
                super::herdr::sanitize_reason_value(&session.terminal_id)
            ));
        }
    };
    let display = super::herdr::sanitize_reason_value(&verified.checkout_path);
    match git.repository_matches(&verified.checkout_path, forge, repository) {
        Ok(true) => {}
        Ok(false) => {
            return LocalCheckoutCheck::Mismatch(format!(
                "{prefix}'{display}' does not belong to {repository}; inspect before relaunch"
            ));
        }
        Err(_) => {
            return LocalCheckoutCheck::Mismatch(format!(
                "{prefix}'{display}' repository could not be verified for {repository}; inspect before relaunch"
            ));
        }
    }
    match git.current_branch(&verified.checkout_path) {
        Ok(current) if current.trim() == branch => {}
        Ok(current) if current.trim().is_empty() => {
            return LocalCheckoutCheck::Mismatch(format!(
                "{prefix}'{display}' is on a detached HEAD instead of expected branch '{expected}'; inspect before relaunch"
            ));
        }
        Ok(current) => {
            return LocalCheckoutCheck::Mismatch(format!(
                "{prefix}'{display}' is on branch '{}' instead of expected branch '{expected}'; inspect before relaunch",
                super::herdr::sanitize_reason_value(&current)
            ));
        }
        Err(_) => {
            return LocalCheckoutCheck::Mismatch(format!(
                "{prefix}'{display}' branch could not be verified (expected '{expected}'); inspect before relaunch"
            ));
        }
    }
    match git.head_commit(&verified.checkout_path) {
        Ok(local_head) if local_head == *expected_head => {
            LocalCheckoutCheck::Verified(verified.session)
        }
        Ok(local_head) => LocalCheckoutCheck::Mismatch(format!(
            "{prefix}'{display}' is at commit '{local_head}' instead of expected PR head '{expected_head}'; align or clean checkout before relaunch"
        )),
        Err(_) => LocalCheckoutCheck::Mismatch(format!(
            "{prefix}'{display}' HEAD commit could not be verified against expected PR head '{expected_head}'; inspect before relaunch"
        )),
    }
}
