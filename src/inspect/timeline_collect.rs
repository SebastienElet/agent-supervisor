use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{EventId, SafeErrorClass, SessionEventKind};
use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_runtime::{
    observations::{Observations, PassObservation},
    projection::{DecisionRow, HistoryRow, event_source},
    self_update::SelfUpdateStatus,
};
use agent_supervisor_store::store::{DecisionStatus, MachineState, RunMode};

use super::{
    format::normalize_work_key,
    timeline::{EntryCategory, TimelineEntry, TimelineSeverity, repo_from_work_id},
    timeline_advisories,
};

#[derive(Default)]
struct DecisionIndex {
    work_ids: BTreeMap<String, Vec<String>>,
    terminals: BTreeMap<String, String>,
    repositories: BTreeMap<String, String>,
}

impl DecisionIndex {
    fn build(decisions: &[DecisionRow], agents: &[AgentSnapshot]) -> Self {
        let mut index = Self::default();
        for decision in decisions {
            let mut work_ids = BTreeSet::new();
            let mut terminal_id = None;
            let mut repository = None;
            for source in &decision.sources {
                work_ids.insert(source.reference.clone());
                work_ids.insert(normalize_work_key(&source.reference));
                if repository.is_none() {
                    repository.clone_from(&source.repository);
                }
            }
            for event in &decision.event_ids {
                if let EventId::Herdr {
                    terminal_id: id, ..
                } = event
                {
                    let tid = id.to_string();
                    terminal_id = Some(tid.clone());
                    if let Some(agent) = agents.iter().find(|a| a.terminal_id().as_str() == tid)
                        && let Some(issue_key) = agent.issue_key()
                    {
                        let key = issue_key.to_string();
                        if repository.is_none() {
                            repository = repo_from_work_id(&key);
                        }
                        work_ids.insert(key);
                    }
                }
            }
            index
                .work_ids
                .insert(decision.id.clone(), work_ids.into_iter().collect());
            if let Some(tid) = terminal_id {
                index.terminals.insert(decision.id.clone(), tid);
            }
            if let Some(repo) = repository {
                index.repositories.insert(decision.id.clone(), repo);
            }
        }
        index
    }
}

pub(super) fn collect(
    state: Option<&MachineState>,
    observations: &Observations,
    decisions: &[DecisionRow],
    history: &[HistoryRow],
    mode: RunMode,
) -> Vec<TimelineEntry> {
    let index = DecisionIndex::build(decisions, &observations.agents);
    let mut entries = Vec::new();
    if let Some(state) = state {
        collect_session_events(state, observations, &mut entries);
        collect_decisions(state, history, &index, &mut entries);
        timeline_advisories::collect_cleanups(state, &mut entries);
    }
    collect_passes(state, observations, &index, mode, &mut entries);
    timeline_advisories::collect_overlaps(observations, &mut entries);
    timeline_advisories::collect_loop_warnings(observations, &mut entries);
    timeline_advisories::collect_self_update(observations, &mut entries);
    entries.sort_by(|a, b| {
        a.at.cmp(&b.at)
            .then_with(|| b.quiet_pass.cmp(&a.quiet_pass))
            .then_with(|| a.summary.cmp(&b.summary))
    });
    entries
}

fn collect_session_events(
    state: &MachineState,
    observations: &Observations,
    entries: &mut Vec<TimelineEntry>,
) {
    let session_state = &state.planning().session_events;
    for event in &session_state.recent_events {
        let session_obs = session_state.sessions.get(&event.session);
        let terminal_id = event
            .terminal_id
            .as_ref()
            .or_else(|| session_obs.and_then(|obs| obs.terminal_id.as_ref()))
            .map(ToString::to_string);
        let mut work_ids = BTreeSet::new();
        if let Some(work_id) = session_obs.and_then(|obs| obs.work_id.as_ref()) {
            work_ids.insert(work_id.clone());
            work_ids.insert(normalize_work_key(work_id));
        }
        if let Some(tid) = &terminal_id
            && let Some(agent) = observations
                .agents
                .iter()
                .find(|a| a.terminal_id().as_str() == tid)
            && let Some(issue_key) = agent.issue_key()
        {
            work_ids.insert(issue_key.to_string());
        }
        let kind_label = if event.error_class == SafeErrorClass::None {
            event.kind.as_str().to_owned()
        } else {
            format!("{}:{}", event.kind, event.error_class)
        };
        let severity = match event.kind {
            SessionEventKind::ToolFailure | SessionEventKind::ApiError => TimelineSeverity::Error,
            SessionEventKind::PermissionWait => TimelineSeverity::Warning,
            SessionEventKind::Start | SessionEventKind::Stop => TimelineSeverity::Info,
        };
        let mut entry = TimelineEntry::new(
            event.timestamp.to_string(),
            EntryCategory::SessionHook,
            severity,
            "HOOK",
            format!(
                "{} {} ({} a{}) [{}]",
                event.source,
                kind_label,
                event.session,
                event.attempt,
                event.reconciliation.as_str()
            ),
        );
        entry.repository = work_ids.iter().find_map(|id| repo_from_work_id(id));
        entry.work_ids = work_ids.into_iter().collect();
        entry.terminal_id = terminal_id;
        entry.session_id = Some(event.session.to_string());
        entries.push(entry);
    }
}

fn collect_decisions(
    state: &MachineState,
    history: &[HistoryRow],
    index: &DecisionIndex,
    entries: &mut Vec<TimelineEntry>,
) {
    let mut seen = BTreeSet::new();
    for decision in state.decisions().iter().chain(state.history()) {
        let id = decision.id().to_string();
        for transition in decision.transitions() {
            let label = match transition.to() {
                DecisionStatus::Sent => "sent",
                DecisionStatus::Claimed => "claimed",
                DecisionStatus::AwaitingHuman => "awaiting_human",
                DecisionStatus::Handled => "acknowledged",
                DecisionStatus::Pending => "requeued",
                DecisionStatus::Obsolete => "obsolete",
            };
            let at = transition.at().to_string();
            seen.insert((at.clone(), id.clone(), label.to_owned()));
            let reason = transition
                .reason()
                .map_or_else(String::new, |r| format!(" · {r}"));
            let severity = match transition.to() {
                DecisionStatus::AwaitingHuman => TimelineSeverity::Error,
                DecisionStatus::Pending => TimelineSeverity::Warning,
                DecisionStatus::Sent | DecisionStatus::Claimed | DecisionStatus::Handled => {
                    TimelineSeverity::Success
                }
                DecisionStatus::Obsolete => TimelineSeverity::Quiet,
            };
            let mut entry = TimelineEntry::new(
                at,
                EntryCategory::Decision,
                severity,
                "DECISION",
                format!("{label} {id}{reason}"),
            );
            attach_decision(&mut entry, &id, index);
            entries.push(entry);
        }
    }
    for row in history {
        let at = row.at.to_string();
        if !seen.insert((at.clone(), row.decision_id.clone(), row.event.to_owned())) {
            continue;
        }
        let severity = if row.event == "awaiting_human" {
            TimelineSeverity::Error
        } else {
            TimelineSeverity::Success
        };
        let mut entry = TimelineEntry::new(
            at,
            EntryCategory::Decision,
            severity,
            "DECISION",
            format!("{} {}", row.event, row.decision_id),
        );
        attach_decision(&mut entry, &row.decision_id, index);
        entries.push(entry);
    }
}

fn attach_decision(entry: &mut TimelineEntry, id: &str, index: &DecisionIndex) {
    entry.decision_ids = vec![id.to_owned()];
    entry.work_ids = index.work_ids.get(id).cloned().unwrap_or_default();
    entry.terminal_id = index.terminals.get(id).cloned();
    entry.repository = index.repositories.get(id).cloned();
}

fn collect_passes(
    state: Option<&MachineState>,
    observations: &Observations,
    index: &DecisionIndex,
    mode: RunMode,
    entries: &mut Vec<TimelineEntry>,
) {
    for pass in &observations.passes {
        let deliveries = pass.deliveries();
        if is_quiet_pass(pass) {
            let mut entry = TimelineEntry::new(
                pass.at.to_string(),
                EntryCategory::Pass,
                TimelineSeverity::Quiet,
                "PASS",
                format!("pass {}", pass.outcome),
            );
            entry.quiet_pass = true;
            entries.push(entry);
            continue;
        }
        collect_pass_deliveries(pass, &deliveries, index, mode, entries);
        collect_pass_status(pass, index, entries);
        collect_pass_events(pass, state, entries);
    }
}

fn is_quiet_pass(pass: &PassObservation) -> bool {
    pass.outcome != "failed"
        && pass.errors.is_empty()
        && pass.deferred_by.is_none()
        && pass.events.is_empty()
        && pass.sent_decisions.is_empty()
        && pass.deliveries().is_empty()
        && !pass.failed_wakeup
        && pass
            .self_update
            .as_ref()
            .is_none_or(|update| update.status == SelfUpdateStatus::UpToDate)
}

fn collect_pass_deliveries(
    pass: &PassObservation,
    deliveries: &[&agent_supervisor_webhook::WebhookDelivery],
    index: &DecisionIndex,
    mode: RunMode,
    entries: &mut Vec<TimelineEntry>,
) {
    for delivery in deliveries {
        let decision_ids: Vec<String> = if delivery.decisions.is_empty() {
            pass.sent_decisions
                .iter()
                .map(ToString::to_string)
                .collect()
        } else {
            delivery.decisions.iter().map(ToString::to_string).collect()
        };
        let destination = delivery.destination.as_deref().unwrap_or("Grok Bot");
        let summary = if mode == RunMode::DryRun {
            format!("{destination} · simulated ({})", delivery.delivery_id)
        } else {
            format!(
                "{destination} · HTTP {} ({})",
                delivery.status_code, delivery.delivery_id
            )
        };
        let severity = if delivery.status_code >= 400 {
            TimelineSeverity::Error
        } else {
            TimelineSeverity::Success
        };
        let mut entry = TimelineEntry::new(
            pass.at.to_string(),
            EntryCategory::Webhook,
            severity,
            "WEBHOOK",
            summary,
        );
        propagate_into(&mut entry, decision_ids, index);
        entries.push(entry);
    }
}

fn collect_pass_status(
    pass: &PassObservation,
    index: &DecisionIndex,
    entries: &mut Vec<TimelineEntry>,
) {
    if !pass.failed_wakeup && pass.errors.is_empty() && pass.deferred_by.is_none() {
        return;
    }
    let decision_ids: Vec<String> = pass
        .eligible_decisions
        .iter()
        .chain(&pass.sent_decisions)
        .map(ToString::to_string)
        .collect();
    let (category, tag, severity, summary) = if pass.failed_wakeup {
        let status = pass
            .webhook_rejected_status
            .map_or_else(|| pass.errors.join(", "), |code| format!("HTTP {code}"));
        (
            EntryCategory::Webhook,
            "WEBHOOK",
            TimelineSeverity::Error,
            format!("wake-up failed: {status}"),
        )
    } else if !pass.errors.is_empty() {
        (
            EntryCategory::Pass,
            "PASS",
            TimelineSeverity::Error,
            format!("{} · errors: {}", pass.outcome, pass.errors.join(", ")),
        )
    } else {
        let reason = pass.deferred_by.as_deref().unwrap_or("deferred");
        (
            EntryCategory::Pass,
            "DEFER",
            TimelineSeverity::Warning,
            format!("deferred by {reason}"),
        )
    };
    let mut entry = TimelineEntry::new(pass.at.to_string(), category, severity, tag, summary);
    propagate_into(&mut entry, decision_ids, index);
    entries.push(entry);
}

fn collect_pass_events(
    pass: &PassObservation,
    state: Option<&MachineState>,
    entries: &mut Vec<TimelineEntry>,
) {
    for event in &pass.events {
        let reason = pass
            .event_reasons
            .get(event)
            .map_or_else(String::new, |r| format!(" ({r})"));
        let mut entry = TimelineEntry::new(
            pass.at.to_string(),
            EntryCategory::DetectedEvent,
            TimelineSeverity::Info,
            "EVENT",
            format!("detected {event}{reason}"),
        );
        if let Some(state) = state {
            let source = event_source(event, state);
            entry.work_ids = vec![
                source.reference.clone(),
                normalize_work_key(&source.reference),
            ];
            entry.repository = source.repository;
        }
        if let EventId::Herdr {
            terminal_id: id, ..
        } = event
        {
            entry.terminal_id = Some(id.to_string());
        }
        entries.push(entry);
    }
}

fn propagate_into(entry: &mut TimelineEntry, decision_ids: Vec<String>, index: &DecisionIndex) {
    let mut work_ids = BTreeSet::new();
    for id in &decision_ids {
        if let Some(ids) = index.work_ids.get(id) {
            work_ids.extend(ids.iter().cloned());
        }
        if entry.terminal_id.is_none() {
            entry.terminal_id = index.terminals.get(id).cloned();
        }
        if entry.repository.is_none() {
            entry.repository = index.repositories.get(id).cloned();
        }
    }
    entry.decision_ids = decision_ids;
    entry.work_ids = work_ids.into_iter().collect();
}
