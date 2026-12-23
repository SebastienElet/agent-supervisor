use std::collections::BTreeSet;

use agent_supervisor_domain::EventId;
use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_runtime::projection::DecisionRow;
use agent_supervisor_store::store::MachineState;
use ratatui::style::Color;

use super::{
    format::{clock_time, normalize_work_key},
    pipeline::PipelineRow,
};

pub(super) use super::timeline_collect::collect;

const BURST_COLLAPSE_THRESHOLD: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActivityFilter {
    All,
    Urgent,
    SessionHooks,
    Webhooks,
}

impl ActivityFilter {
    pub(super) const ALL: [Self; 4] = [Self::All, Self::Urgent, Self::SessionHooks, Self::Webhooks];

    pub(super) const fn next(self) -> Self {
        match self {
            Self::All => Self::Urgent,
            Self::Urgent => Self::SessionHooks,
            Self::SessionHooks => Self::Webhooks,
            Self::Webhooks => Self::All,
        }
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Urgent => "Urgent",
            Self::SessionHooks => "Hooks",
            Self::Webhooks => "Webhooks",
        }
    }

    pub(super) const fn matches(self, entry: &TimelineEntry) -> bool {
        match self {
            Self::All => true,
            Self::Urgent => matches!(
                entry.severity,
                TimelineSeverity::Error | TimelineSeverity::Warning
            ),
            Self::SessionHooks => matches!(entry.category, EntryCategory::SessionHook),
            Self::Webhooks => matches!(entry.category, EntryCategory::Webhook),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryCategory {
    Pass,
    SessionHook,
    Decision,
    Webhook,
    Overlap,
    LoopWarning,
    Cleanup,
    SelfUpdate,
    DetectedEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TimelineSeverity {
    Error,
    Warning,
    Success,
    Info,
    Quiet,
}

impl TimelineSeverity {
    pub(super) const fn color(self) -> Color {
        match self {
            Self::Error => Color::Red,
            Self::Warning => Color::Yellow,
            Self::Success => Color::Green,
            Self::Info => Color::Cyan,
            Self::Quiet => Color::DarkGray,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct TimelineEntry {
    pub at: String,
    pub category: EntryCategory,
    pub severity: TimelineSeverity,
    pub tag: &'static str,
    pub summary: String,
    pub decision_ids: Vec<String>,
    pub work_ids: Vec<String>,
    pub terminal_id: Option<String>,
    pub session_id: Option<String>,
    pub repository: Option<String>,
    pub quiet_pass: bool,
    pub burst_kind: Option<&'static str>,
}

impl TimelineEntry {
    pub(super) const fn new(
        at: String,
        category: EntryCategory,
        severity: TimelineSeverity,
        tag: &'static str,
        summary: String,
    ) -> Self {
        Self {
            at,
            category,
            severity,
            tag,
            summary,
            decision_ids: Vec::new(),
            work_ids: Vec::new(),
            terminal_id: None,
            session_id: None,
            repository: None,
            quiet_pass: false,
            burst_kind: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct ActivityLine {
    pub clock: String,
    pub tag: &'static str,
    pub summary: String,
    pub severity: TimelineSeverity,
}

#[derive(Default)]
pub(super) struct CorrelationKeys {
    pub decision_ids: BTreeSet<String>,
    pub work_ids: BTreeSet<String>,
    pub terminal_ids: BTreeSet<String>,
    pub session_ids: BTreeSet<String>,
    pub overlap_repo: Option<String>,
}

impl CorrelationKeys {
    pub(super) fn for_row(
        row: &PipelineRow,
        decisions: &[DecisionRow],
        agents: &[AgentSnapshot],
        state: Option<&MachineState>,
    ) -> Self {
        let mut keys = Self::default();
        if let Some(id) = &row.decision_id {
            keys.decision_ids.insert(id.clone());
            if let Some(decision) = decisions.iter().find(|d| &d.id == id) {
                for source in &decision.sources {
                    keys.work_ids.insert(source.reference.clone());
                    keys.work_ids.insert(normalize_work_key(&source.reference));
                }
                for event in &decision.event_ids {
                    if let EventId::Herdr { terminal_id, .. } = event {
                        keys.terminal_ids.insert(terminal_id.to_string());
                    }
                }
            }
        }
        if let Some(work_id) = &row.work_id {
            keys.work_ids.insert(work_id.clone());
            keys.work_ids.insert(normalize_work_key(work_id));
        }
        if let Some(tid) = &row.terminal_id {
            keys.terminal_ids.insert(tid.clone());
        }
        for tid in keys.terminal_ids.clone() {
            if let Some(agent) = agents.iter().find(|a| a.terminal_id().as_str() == tid)
                && let Some(issue_key) = agent.issue_key()
            {
                keys.work_ids.insert(issue_key.to_string());
            }
        }
        for work in keys.work_ids.clone() {
            for agent in agents {
                if agent.issue_key().is_some_and(|key| {
                    key.as_str() == work || normalize_work_key(&work) == key.as_str()
                }) {
                    keys.terminal_ids.insert(agent.terminal_id().to_string());
                }
            }
        }
        if let Some(state) = state {
            for (session_id, obs) in &state.planning().session_events.sessions {
                let tid_match = obs
                    .terminal_id
                    .as_ref()
                    .is_some_and(|tid| keys.terminal_ids.contains(tid.as_str()));
                let work_match = obs.work_id.as_deref().is_some_and(|w| {
                    keys.work_ids.contains(w) || keys.work_ids.contains(&normalize_work_key(w))
                });
                if tid_match || work_match {
                    keys.session_ids.insert(session_id.to_string());
                }
            }
        }
        if matches!(row.status.as_str(), "OVERLAP" | "ADVISORY") {
            keys.overlap_repo.clone_from(&row.repository);
        }
        keys
    }

    pub(super) fn matches(&self, entry: &TimelineEntry) -> bool {
        if entry.quiet_pass {
            return false;
        }
        if entry
            .decision_ids
            .iter()
            .any(|id| self.decision_ids.contains(id))
        {
            return true;
        }
        if entry
            .terminal_id
            .as_ref()
            .is_some_and(|tid| self.terminal_ids.contains(tid))
        {
            return true;
        }
        if entry
            .session_id
            .as_ref()
            .is_some_and(|sid| self.session_ids.contains(sid))
        {
            return true;
        }
        if entry.work_ids.iter().any(|w| self.work_ids.contains(w)) {
            return true;
        }
        entry.category == EntryCategory::Overlap
            && self.overlap_repo.is_some()
            && entry.repository == self.overlap_repo
    }
}

pub(super) fn correlate<'a>(
    entries: &'a [TimelineEntry],
    keys: &CorrelationKeys,
) -> Vec<&'a TimelineEntry> {
    entries
        .iter()
        .rev()
        .filter(|entry| keys.matches(entry))
        .collect()
}

fn format_clock_range(start: Option<&str>, end: Option<&str>) -> String {
    match (start, end) {
        (Some(s), Some(e)) if s != e => format!("{}..{}", clock_time(s), clock_time(e)),
        (Some(s), _) => clock_time(s),
        _ => "--:--:--".to_owned(),
    }
}

fn flush_quiet_passes(
    lines: &mut Vec<ActivityLine>,
    start: &mut Option<String>,
    end: &mut Option<String>,
    count: &mut usize,
) {
    if *count == 0 {
        return;
    }
    let clock = format_clock_range(start.as_deref(), end.as_deref());
    *start = None;
    *end = None;
    let plural = if *count == 1 { "pass" } else { "passes" };
    lines.push(ActivityLine {
        clock,
        tag: "PASS",
        summary: format!("{count} quiet {plural} (no changes)"),
        severity: TimelineSeverity::Quiet,
    });
    *count = 0;
}

fn flush_closed_burst(lines: &mut Vec<ActivityLine>, buf: &mut Vec<&TimelineEntry>) {
    if buf.is_empty() {
        return;
    }
    if buf.len() >= BURST_COLLAPSE_THRESHOLD {
        let newest = buf.first().map(|e| e.at.as_str());
        let oldest = buf.last().map(|e| e.at.as_str());
        let clock = format_clock_range(oldest, newest);
        let obsolete = buf
            .iter()
            .filter(|e| e.burst_kind == Some("obsolete"))
            .count();
        let ack = buf
            .iter()
            .filter(|e| e.burst_kind == Some("acknowledged"))
            .count();
        let total = buf.len();
        let summary = match (ack, obsolete) {
            (0, n) => format!("{n} decisions marked obsolete"),
            (n, 0) => format!("{n} decisions acknowledged"),
            (a, o) => format!("{total} decisions closed ({a} acknowledged · {o} obsolete)"),
        };
        lines.push(ActivityLine {
            clock,
            tag: "DECISION",
            summary,
            severity: TimelineSeverity::Quiet,
        });
    } else {
        for entry in buf.iter() {
            lines.push(ActivityLine {
                clock: clock_time(&entry.at),
                tag: entry.tag,
                summary: entry.summary.clone(),
                severity: entry.severity,
            });
        }
    }
    buf.clear();
}

pub(super) fn global_activity(
    entries: &[TimelineEntry],
    filter: ActivityFilter,
    query: &str,
) -> Vec<ActivityLine> {
    let query_lower = query.trim().to_ascii_lowercase();
    let collapse = filter == ActivityFilter::All && query_lower.is_empty();
    let mut lines = Vec::new();
    let mut quiet_start: Option<String> = None;
    let mut quiet_end: Option<String> = None;
    let mut quiet_count: usize = 0;
    let mut burst_buf: Vec<&TimelineEntry> = Vec::new();

    for entry in entries.iter().rev() {
        if entry.quiet_pass && collapse {
            flush_closed_burst(&mut lines, &mut burst_buf);
            if quiet_end.is_none() {
                quiet_end = Some(entry.at.clone());
            }
            quiet_start = Some(entry.at.clone());
            quiet_count = quiet_count.saturating_add(1);
            continue;
        }
        if entry.quiet_pass || !filter.matches(entry) {
            continue;
        }
        if !query_lower.is_empty() && !entry_matches_query(entry, &query_lower) {
            continue;
        }
        flush_quiet_passes(
            &mut lines,
            &mut quiet_start,
            &mut quiet_end,
            &mut quiet_count,
        );
        if collapse && entry.burst_kind.is_some() {
            burst_buf.push(entry);
            continue;
        }
        flush_closed_burst(&mut lines, &mut burst_buf);
        lines.push(ActivityLine {
            clock: clock_time(&entry.at),
            tag: entry.tag,
            summary: entry.summary.clone(),
            severity: entry.severity,
        });
    }
    flush_quiet_passes(
        &mut lines,
        &mut quiet_start,
        &mut quiet_end,
        &mut quiet_count,
    );
    flush_closed_burst(&mut lines, &mut burst_buf);
    lines
}

fn entry_matches_query(entry: &TimelineEntry, query_lower: &str) -> bool {
    entry.summary.to_ascii_lowercase().contains(query_lower)
        || entry.tag.to_ascii_lowercase().contains(query_lower)
        || entry
            .repository
            .as_deref()
            .is_some_and(|r| r.to_ascii_lowercase().contains(query_lower))
        || entry
            .work_ids
            .iter()
            .any(|w| w.to_ascii_lowercase().contains(query_lower))
        || entry
            .session_id
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains(query_lower))
}

pub(super) fn repo_from_work_id(work_id: &str) -> Option<String> {
    let normalized = normalize_work_key(work_id);
    let (repo, _) = normalized.rsplit_once('#')?;
    repo.contains('/').then(|| repo.to_owned())
}
