use agent_supervisor_domain::{AdapterResult, EventId, PullRequest};
use agent_supervisor_store::store::{DecisionRecord, MachineState};
use serde_json::Value;

use super::{DispatchCommand, command::args, error};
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
    commands: &dyn DispatchCommand,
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
    let check = commands.run(
        "gh",
        &args(&[
            "api",
            &format!("repos/{}/check-runs/{event}", pr.repository()),
        ]),
    )?;
    let current = commands.run(
        "gh",
        &args(&[
            "pr",
            "view",
            &pr.number().to_string(),
            "--repo",
            pr.repository().as_str(),
            "--json",
            "headRefOid",
        ]),
    )?;
    if check.get("head_sha").and_then(Value::as_str) != Some(pr.head_sha().as_str())
        || current.get("headRefOid").and_then(Value::as_str) != Some(pr.head_sha().as_str())
        || check.get("status").and_then(Value::as_str) != Some("completed")
        || !matches!(
            check.get("conclusion").and_then(Value::as_str),
            Some("failure" | "timed_out" | "action_required")
        )
    {
        return Err(error(
            "CI failure does not belong to the current failing PR head",
        ));
    }
    let evidence = ["title", "summary", "text"]
        .iter()
        .filter_map(|field| check.get("output")?.get(field)?.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let mut class = classify_failure(&evidence);
    if class == FailureClass::Unknown {
        let prefix = format!("https://github.com/{}/actions/runs/", pr.repository());
        if let Some(job) = check
            .get("details_url")
            .and_then(Value::as_str)
            .and_then(|url| url.strip_prefix(&prefix))
            .and_then(|suffix| suffix.split_once("/job/"))
            .and_then(|(_, job)| job.parse::<u64>().ok())
        {
            let logs = commands.run(
                "gh",
                &args(&[
                    "run",
                    "view",
                    "--repo",
                    pr.repository().as_str(),
                    "--job",
                    &job.to_string(),
                    "--log-failed",
                ]),
            )?;
            class = classify_failure(
                logs.as_str()
                    .ok_or_else(|| error("invalid CI job log response"))?,
            );
        }
    }
    let fingerprint = format!("{}:{}:{}", pr.key(), pr.head_sha(), event);
    Ok((pr.key().to_string(), fingerprint, class))
}

pub(super) enum CiGate {
    Skip,
    Launch(Option<(String, String)>),
}

pub(super) fn verify_head(
    commands: &dyn DispatchCommand,
    batch: &WakeupBatch,
    state: &MachineState,
) -> Result<(), RunError> {
    if let Some(pr) = pull_request(batch, state) {
        let current = commands.run(
            "gh",
            &args(&[
                "pr",
                "view",
                &pr.number().to_string(),
                "--repo",
                pr.repository().as_str(),
                "--json",
                "headRefOid",
            ]),
        )?;
        if current.get("headRefOid").and_then(Value::as_str) != Some(pr.head_sha().as_str()) {
            return Err(error("PR head changed before prompt submission"));
        }
    }
    Ok(())
}
