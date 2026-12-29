use agent_supervisor_domain::RepositoryId;
use agent_supervisor_runtime::plan::PlannedItem;

use super::super::{Snapshot, pipeline::PipelineRow, tui::View};

pub(in crate::inspect) const MAX_ATTENTION_RECENT: usize = 3;

const ATTENTION_STATUSES: &[&str] = &[
    "ERROR",
    "EXPIRED",
    "ARBITRATION",
    "SUSPENDED",
    "AWAITING_HUMAN",
    "BLOCKED",
    "NEEDS_TRIAGE",
    "DEFERRED",
    "PENDING",
    "PROVIDER_OUTAGE",
];

const AGENTS_AND_QUEUE_STATUSES: &[&str] = &[
    "WATCHING",
    "READY",
    "SELECTED",
    "SENT",
    "CLAIMED",
    "WAITING_FOR_CI",
    "WAIT_DEPENDENCY",
    "DEPENDENCY_OPEN",
    "DEPENDENCY_CONFIRMATION",
    "RUNNING_DEPENDENCY_CONFLICT",
    "ACTIVE_SESSION",
    "REPOSITORY_CAPACITY",
    "OPEN_TASK_CAPACITY",
    "ACTIVE_CAPACITY",
    "PASS_CAPACITY",
    "MANUAL_OVERFLOW",
    "DEBOUNCE",
    "HOURLY_CAP",
    "OUTSIDE_WINDOW",
    "QUOTA_EXCEEDED",
    "QUOTA_UNKNOWN",
    "COOLDOWN",
    "RETRY",
    "RESERVED",
    "PAUSED",
    "DEGRADED",
    "REVIEW_NOT_REQUESTED",
    "REVIEW_YIELDED",
    "REVIEWERS_INCOMPLETE",
    "UNRESOLVED_WORKFLOW_STEP",
    "PROVIDER_CAPACITY",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::inspect) enum Section {
    Attention,
    AgentsAndQueue,
    Recent,
}

impl Section {
    pub(super) const fn title(self) -> &'static str {
        match self {
            Self::Attention => "ATTENTION",
            Self::AgentsAndQueue => "AGENTS & QUEUE",
            Self::Recent => "RECENT",
        }
    }
}

pub(in crate::inspect) fn is_closed_status(status: &str) -> bool {
    matches!(status, "OBSOLETE" | "HANDLED")
}

pub(in crate::inspect) fn is_active_declared_blocked(row: &PipelineRow) -> bool {
    !is_closed_status(&row.status) && row.title.starts_with("No progress · declared blocked")
}

pub(in crate::inspect) fn classify_row(row: &PipelineRow) -> Section {
    if is_closed_status(&row.status)
        || row.status == "CLEANUP"
        || row.observation
        || row.historical_pass
    {
        return Section::Recent;
    }
    if is_active_declared_blocked(row) {
        return Section::Attention;
    }
    if row.status == "PENDING" && row.delivery == "READY" {
        return Section::AgentsAndQueue;
    }
    let status = row.status.as_str();
    if ATTENTION_STATUSES.contains(&status) {
        return Section::Attention;
    }
    if AGENTS_AND_QUEUE_STATUSES.contains(&status) || row.title.starts_with("Agent · ") {
        return Section::AgentsAndQueue;
    }
    Section::Recent
}

pub(in crate::inspect) fn filtered_rows<'a>(
    snapshot: &'a Snapshot,
    view: View,
    filter: &str,
) -> Vec<&'a PipelineRow> {
    let query = filter.trim().to_ascii_lowercase();
    let mut rows = view.rows(snapshot);
    if !query.is_empty() {
        rows.retain(|row| row_matches(row, &query));
    }
    rows
}

pub(in crate::inspect) fn filtered_queue<'a>(
    snapshot: &'a Snapshot,
    filter: &str,
) -> Vec<&'a PlannedItem> {
    let query = filter.trim().to_ascii_lowercase();
    snapshot
        .planned
        .items
        .iter()
        .filter(|item| query.is_empty() || planned_matches(item, &query))
        .collect()
}

fn any_field_matches<'a>(fields: impl IntoIterator<Item = Option<&'a str>>, query: &str) -> bool {
    fields
        .into_iter()
        .flatten()
        .any(|value| value.to_ascii_lowercase().contains(query))
}

fn row_matches(row: &PipelineRow, query: &str) -> bool {
    any_field_matches(
        [
            Some(row.title.as_str()),
            row.short_title.as_deref(),
            Some(row.origin.as_str()),
            Some(row.status.as_str()),
            Some(row.delivery.as_str()),
            row.work_id.as_deref(),
            row.repository.as_deref(),
            row.agent_label.as_deref(),
        ],
        query,
    )
}

fn planned_matches(item: &PlannedItem, query: &str) -> bool {
    any_field_matches(
        [
            Some(item.candidate.work_id.as_str()),
            Some(item.explanation.as_str()),
            Some(item.reason.as_str()),
            item.candidate.repository.as_ref().map(RepositoryId::as_str),
        ],
        query,
    )
}
