mod passes;

use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::EventId;
use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_runtime::{
    observations::Observations,
    projection::{DecisionRow, HistoryRow},
};
use agent_supervisor_store::store::{DecisionStatus, MachineState, RunMode};

use super::{
    format::{is_human_decision_id, normalize_work_key, short_work_id},
    timeline::{EntryCategory, TimelineEntry, TimelineSeverity, repo_from_work_id},
    timeline_advisories,
};

#[derive(Default)]
pub(super) struct DecisionIndex {
    pub work_ids: BTreeMap<String, Vec<String>>,
    pub terminals: BTreeMap<String, String>,
    pub repositories: BTreeMap<String, String>,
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
        collect_decisions(state, history, &index, &mut entries);
        timeline_advisories::collect_cleanups(state, &mut entries);
    }
    passes::collect_passes(state, observations, &index, mode, &mut entries);
    timeline_advisories::collect_self_update(observations, &mut entries);
    entries.sort_by(|a, b| {
        a.at.cmp(&b.at)
            .then_with(|| category_order(a.category).cmp(&category_order(b.category)))
            .then_with(|| b.quiet_pass.cmp(&a.quiet_pass))
            .then_with(|| a.summary.cmp(&b.summary))
    });
    entries
}

const fn category_order(category: EntryCategory) -> u8 {
    match category {
        EntryCategory::DetectedEvent => 0,
        EntryCategory::Decision => 1,
        EntryCategory::Webhook => 2,
        EntryCategory::Pass => 3,
        EntryCategory::Cleanup => 4,
        EntryCategory::SelfUpdate => 5,
    }
}

const fn transition_meta(status: DecisionStatus) -> (&'static str, TimelineSeverity, bool) {
    match status {
        DecisionStatus::Sent => ("sent", TimelineSeverity::Success, false),
        DecisionStatus::Claimed => ("claimed", TimelineSeverity::Success, false),
        DecisionStatus::AwaitingHuman => ("awaiting_human", TimelineSeverity::Error, false),
        DecisionStatus::Handled => ("acknowledged", TimelineSeverity::Success, true),
        DecisionStatus::Pending => ("requeued", TimelineSeverity::Warning, false),
        DecisionStatus::Obsolete => ("obsolete", TimelineSeverity::Quiet, true),
    }
}

fn format_decision_subject(id: &str, index: &DecisionIndex) -> Option<String> {
    if is_human_decision_id(id) {
        return Some(id.to_owned());
    }
    if let Some(work_id) = index
        .work_ids
        .get(id)
        .and_then(|ids| ids.iter().find(|w| w.contains('#')))
    {
        return Some(short_work_id(work_id, true));
    }
    if let Some(tid) = index.terminals.get(id) {
        return Some(tid.clone());
    }
    index
        .work_ids
        .get(id)
        .and_then(|ids| ids.first())
        .map(|w| short_work_id(w, true))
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
            let (label, severity, burst) = transition_meta(transition.to());
            let at = transition.at().to_string();
            seen.insert((at.clone(), id.clone(), label.to_owned()));
            let reason = transition
                .reason()
                .map_or_else(String::new, |r| format!(" · {r}"));
            let summary = format_decision_subject(&id, index).map_or_else(
                || format!("{label}{reason}"),
                |subject| format!("{label} {subject}{reason}"),
            );
            let mut entry =
                TimelineEntry::new(at, EntryCategory::Decision, severity, "DECISION", summary);
            if burst {
                entry.burst_kind = Some(label);
            }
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
        let summary = format_decision_subject(&row.decision_id, index).map_or_else(
            || row.event.to_owned(),
            |subject| format!("{} {subject}", row.event),
        );
        let mut entry =
            TimelineEntry::new(at, EntryCategory::Decision, severity, "DECISION", summary);
        if matches!(row.event, "obsolete" | "acknowledged") {
            entry.burst_kind = Some(row.event);
        }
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

pub(super) fn propagate_into(
    entry: &mut TimelineEntry,
    decision_ids: Vec<String>,
    index: &DecisionIndex,
) {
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
