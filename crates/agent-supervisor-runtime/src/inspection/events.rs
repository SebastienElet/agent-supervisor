use agent_supervisor_store::store::{MachineState, StateStore};
use serde_json::{Value, json};

use crate::{
    observations::{Observations, SelfUpdateObservation},
    projection::history_rows,
    self_update::{SelfUpdateReport, SelfUpdateStatus},
};

pub(super) struct CollectedEvents {
    pub events: Vec<String>,
    pub cleanups: Vec<Value>,
    pub tab_closes: Vec<Value>,
}

pub(super) fn collect_events(
    state: Option<&MachineState>,
    observations: &Observations,
    store: &StateStore,
) -> Result<CollectedEvents, String> {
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
        append_session_events(state, &mut events);
    }
    events.extend(observations.passes.iter().flat_map(|pass| {
        pass.events
            .iter()
            .map(move |event| format!("{} detected {event}", pass.at))
    }));
    let cleanups = cleanup_events(state, &mut events);
    let tab_closes = tab_close_events(state, &mut events);
    append_loop_warnings(observations, &mut events);
    events.extend(
        observations
            .last_self_update
            .as_ref()
            .map(self_update_event_line),
    );
    events.sort_by(|a, b| b.cmp(a));
    events.truncate(100);
    Ok(CollectedEvents {
        events,
        cleanups,
        tab_closes,
    })
}

fn append_session_events(state: &MachineState, events: &mut Vec<String>) {
    events.extend(
        state
            .planning()
            .session_events
            .recent_events
            .iter()
            .map(|event| {
                format!(
                    "{} session {} {} attempt={} {} error={} [{}]",
                    event.timestamp,
                    event.source,
                    event.session,
                    event.attempt,
                    event.kind,
                    event.error_class,
                    event.reconciliation.as_str()
                )
            }),
    );
}

fn append_loop_warnings(observations: &Observations, events: &mut Vec<String>) {
    let Some(report) = observations
        .loop_warnings
        .as_ref()
        .filter(|report| report.enabled)
    else {
        return;
    };
    events.extend(report.active_warnings.iter().map(|warning| {
        let target = warning
            .task
            .as_deref()
            .unwrap_or(warning.subject_key.as_str());
        let detail = warning.error_class.map_or_else(
            || format!("cycles={}/{}", warning.count, warning.threshold),
            |class| {
                format!(
                    "error={} count={}/{}",
                    class, warning.count, warning.threshold
                )
            },
        );
        format!(
            "{} loop_warning {} attempt={} {} {}",
            warning.last_seen,
            target,
            warning.attempt,
            warning.kind.as_str(),
            detail
        )
    }));
}

fn self_update_event_line(update: &SelfUpdateObservation) -> String {
    format!(
        "{} self_update {} {}",
        update.at,
        update.report.status,
        self_update_summary(&update.report)
    )
}

fn self_update_summary(report: &SelfUpdateReport) -> String {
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
    rows
}

fn tab_close_events(state: Option<&MachineState>, events: &mut Vec<String>) -> Vec<Value> {
    let mut rows = Vec::new();
    for record in state.into_iter().flat_map(MachineState::tab_closes) {
        for event in &record.events {
            events.push(format!(
                "{} tab_close {} {}",
                event.at, record.work_id, event.outcome
            ));
            rows.push(json!({
                "at": event.at,
                "work_id": record.work_id,
                "decision_id": record.decision_id,
                "terminal_id": record.terminal_id,
                "workspace_id": record.workspace_id,
                "repository": record.repository,
                "outcome": event.outcome
            }));
        }
    }
    rows
}
