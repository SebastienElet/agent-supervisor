use agent_supervisor_domain::{AdapterResult, EventId, NonEmptyText, PullRequest};
use agent_supervisor_forge::dispatch::DispatchForgePort;
use agent_supervisor_planning::{Candidate, CandidateKind};
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, MachineState};

use super::{error, recovery};
use crate::run::{RunError, WakeupBatch};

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

pub(super) fn inspect(
    forge: &dyn DispatchForgePort,
    batch: &WakeupBatch,
    state: &MachineState,
) -> Result<(String, String, FailureClass), RunError> {
    let pr = pull_request(batch, state).ok_or_else(|| error("CI failure has no current PR"))?;
    let event = batch
        .decisions
        .first()
        .and_then(|decision| {
            decision.event_ids().iter().find_map(|event| {
                if let EventId::CiRun { ci_id, .. } = event {
                    Some(ci_id)
                } else {
                    None
                }
            })
        })
        .ok_or_else(|| error("CI failure has no check ID"))?;
    let check = forge
        .view_check_run(pr.repository(), event.as_str())
        .map_err(error)?;
    let current_head = forge
        .view_pull_request_head(pr.repository(), pr.number().get())
        .map_err(error)?;
    if check.head_sha.as_deref() != Some(pr.head_sha().as_str())
        || current_head.as_deref() != Some(pr.head_sha().as_str())
        || check.status.as_deref() != Some("completed")
        || !matches!(
            check.conclusion.as_deref(),
            Some("failure" | "timed_out" | "action_required")
        )
    {
        return Err(error(
            "CI failure does not belong to the current failing PR head",
        ));
    }
    let mut class = classify_failure(&check.evidence);
    if class == FailureClass::Unknown {
        let prefix = format!("https://github.com/{}/actions/runs/", pr.repository());
        if let Some(job) = check
            .details_url
            .as_deref()
            .and_then(|url| url.strip_prefix(&prefix))
            .and_then(|suffix| suffix.split_once("/job/"))
            .and_then(|(_, job)| job.parse::<u64>().ok())
        {
            let logs = forge
                .view_failed_job_logs(pr.repository(), job)
                .map_err(error)?;
            class = classify_failure(&logs);
        }
    }
    let fingerprint = format!("{}:{}:{}", pr.key(), pr.head_sha(), event);
    Ok((pr.key().to_string(), fingerprint, class))
}

pub(super) enum CiGate {
    Skip,
    Launch(Option<(String, String)>),
}

pub(super) fn gate(
    forge_port: &dyn DispatchForgePort,
    batch: &WakeupBatch,
    candidate: &Candidate,
    state: &mut MachineState,
) -> Result<CiGate, RunError> {
    if candidate.kind != CandidateKind::CiFix {
        return Ok(CiGate::Launch(None));
    }
    let (pr, fingerprint, class) = inspect(forge_port, batch, state)?;
    if state.planning().ci_failures.contains(&fingerprint) {
        return Ok(CiGate::Skip);
    }
    let attempts = state.planning().ci_attempts.get(&pr).copied().unwrap_or(0);
    let message = match class {
        FailureClass::Infrastructure => {
            Some("External outage or transient infrastructure failure; no code fix launched")
        }
        FailureClass::Unknown => Some("CI failure cause is unknown; human diagnosis required"),
        FailureClass::Code if attempts >= 2 => {
            Some("Two CI fix attempts exhausted; human intervention required")
        }
        FailureClass::Code => None,
    };
    if let Some(message) = message {
        recovery::alert(
            state,
            &batch.decisions,
            "ci_intervention",
            message,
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
                        NonEmptyText::parse(message).map_err(RunError::Validation)?,
                    )
                    .map_err(RunError::Store)?;
            }
        }
        return Ok(CiGate::Skip);
    }
    Ok(CiGate::Launch(Some((pr, fingerprint))))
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
