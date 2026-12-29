use agent_supervisor_store::store::{MachineState, StateStore};
use serde_json::{Value, json};

use crate::{
    observations::{Observations, SelfUpdateObservation},
    projection::history_rows,
    self_update::{SelfUpdateReport, SelfUpdateStatus},
};

pub(super) fn collect_events(
    state: Option<&MachineState>,
    observations: &Observations,
    store: &StateStore,
) -> Result<(Vec<String>, Vec<Value>), String> {
    let mut events: Vec<String> = observations
        .passes
        .iter()
        .rev()
        .map(|pass| format!("{} {} {}", pass.at, pass.outcome, pass.errors.join(", ")))
        .collect();
    if let Some(state) = state {
        events.extend(
            history_rows(state, store)?
                .into_iter()
                .map(|row| format!("{} {} {}", row.at, row.event, row.decision_id)),
        );
    }
    events.extend(observations.passes.iter().flat_map(|pass| {
        pass.events
            .iter()
            .map(move |event| format!("{} detected {event}", pass.at))
    }));
    let cleanups = cleanup_events(state, &mut events);
    events.extend(
        observations
            .last_self_update
            .as_ref()
            .map(self_update_event_line),
    );
    events.sort_by(|a, b| b.cmp(a));
    events.truncate(100);
    Ok((events, cleanups))
}

fn self_update_event_line(update: &SelfUpdateObservation) -> String {
    format!(
        "{} self_update {} {}",
        update.at,
        update.report.status,
        self_update_summary(&update.report)
    )
}

#[must_use]
pub fn self_update_summary(report: &SelfUpdateReport) -> String {
    match report.status {
        SelfUpdateStatus::UpToDate => "up_to_date".to_owned(),
        SelfUpdateStatus::Updated => "rebuilt release binary".to_owned(),
        SelfUpdateStatus::Skipped | SelfUpdateStatus::Failed => {
            let reason = report.reason.as_deref().unwrap_or("unknown");
            let detail = report.detail.as_deref().unwrap_or_default();
            if detail.is_empty() {
                reason.to_owned()
            } else {
                format!("{reason}: {detail}")
            }
        }
    }
}

fn cleanup_events(state: Option<&MachineState>, events: &mut Vec<String>) -> Vec<Value> {
    let mut rows = Vec::new();
    for record in state.into_iter().flat_map(MachineState::cleanups) {
        for event in &record.events {
            events.push(format!(
                "{} cleanup {}#{} {}",
                event.at, record.repository, record.number, event.outcome
            ));
            rows.push(json!({"at": event.at, "repository": record.repository, "number": record.number, "outcome": event.outcome}));
        }
    }
    if let Some(state) = state {
        for (terminal, record) in &state.planning().session_cleanups {
            let latest_index = record.events.len().checked_sub(1);
            for (index, event) in record.events.iter().enumerate() {
                let operator_decision = (!record.closed && Some(index) == latest_index)
                    .then(|| {
                        review_cleanup_operator_decision(state, terminal, record, &event.outcome)
                    })
                    .flatten();
                let line = operator_decision.as_ref().map_or_else(
                    || format!("{} cleanup {} {}", event.at, record.work_id, event.outcome),
                    |decision| {
                        format!(
                            "{} cleanup {} {} ({decision})",
                            event.at, record.work_id, event.outcome
                        )
                    },
                );
                events.push(line);
                let mut row = json!({
                    "at": event.at,
                    "work_id": record.work_id,
                    "terminal": terminal,
                    "workspace": record.launch.as_ref().map(|launch| &launch.workspace),
                    "outcome": event.outcome
                });
                if let (Some(decision), Some(object)) = (operator_decision, row.as_object_mut()) {
                    object.insert("operator_decision".to_owned(), json!(decision));
                }
                rows.push(row);
            }
        }
    }
    rows
}

fn review_cleanup_operator_decision(
    state: &MachineState,
    terminal: &str,
    record: &agent_supervisor_store::cleanup::SessionCleanup,
    outcome: &str,
) -> Option<String> {
    let decision_id = state
        .planning()
        .executions
        .get(&record.work_id)
        .filter(|execution| execution.terminal_id == terminal)
        .map(|execution| execution.decision_id.as_str())
        .or_else(|| {
            record
                .retained
                .as_ref()
                .map(|retained| retained.decision_id.as_str())
        })?;
    let parsed_id = agent_supervisor_store::store::DecisionId::parse(decision_id).ok()?;
    let decision = state.find_decision(&parsed_id)?;
    if decision.kind().as_str() != crate::run::REVIEW_REQUESTED
        || decision.delivery_channel()
            != Some(agent_supervisor_store::store::DeliveryChannel::Direct)
    {
        return None;
    }
    let checkout = record.launch.as_ref().map_or_else(
        || "the review checkout".to_owned(),
        |launch| launch.checkout.display().to_string(),
    );
    let dispose_cmd = format!(
        "agent-supervisor events dispose-review-followup --decision {decision_id} --terminal {terminal} --head <HEAD>"
    );
    match outcome {
        "skipped:review_followup_ambiguous" => Some(format!(
            "Follow-up changes differ from or only partially match a merged PR; inspect {checkout} and either deliver them or run `{dispose_cmd}`"
        )),
        "skipped:review_followup_unverified" => Some(format!(
            "Follow-up publication verification was incomplete; retry after forge/git refresh or inspect {checkout} and run `{dispose_cmd}`"
        )),
        "skipped:review_disposition_head_mismatch" => Some(format!(
            "Checkout HEAD changed after the recorded operator disposition; inspect {checkout} and run `{dispose_cmd}` for the current HEAD if appropriate"
        )),
        "skipped:review_disposition_binding_changed" => Some(format!(
            "Review workspace binding changed after the recorded operator disposition; verify workspace ownership for {terminal} before closing"
        )),
        "skipped:work_not_published_or_completed" => Some(format!(
            "Local review checkout commits lack verified publication evidence; inspect {checkout} and either deliver them or run `{dispose_cmd}`"
        )),
        _ => None,
    }
}
