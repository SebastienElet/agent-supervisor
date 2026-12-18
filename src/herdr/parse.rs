use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
};

use serde::Deserialize;
use serde_json::Value;

use crate::state::{NonEmptyText, SCHEMA_VERSION, ValidationError};

use super::{
    AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrError, HerdrId, HerdrSnapshot,
    HerdrSnapshotInput, SnapshotCounters,
};

pub const MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
struct RawEnvelope {
    id: String,
    result: Option<Value>,
    error: Option<RawErrorBody>,
}

#[derive(Deserialize)]
struct RawErrorBody {
    code: String,
    message: String,
}

#[derive(Deserialize)]
struct RawResultHeader {
    #[serde(rename = "type")]
    kind: String,
    snapshot: Option<Value>,
}

#[derive(Deserialize)]
struct RawSessionSnapshot {
    version: String,
    protocol: u32,
    focused_workspace_id: Option<String>,
    focused_tab_id: Option<String>,
    focused_pane_id: Option<String>,
    workspaces: Vec<RawWorkspaceInfo>,
    tabs: Vec<RawTabInfo>,
    panes: Vec<RawPaneInfo>,
    layouts: Vec<Value>,
    agents: Vec<RawAgentInfo>,
}

#[derive(Deserialize)]
struct RawWorkspaceInfo {
    workspace_id: String,
    active_tab_id: String,
    tab_count: u64,
    pane_count: u64,
    agent_status: AgentStatus,
}

#[derive(Deserialize)]
struct RawTabInfo {
    tab_id: String,
    workspace_id: String,
    pane_count: u64,
    agent_status: AgentStatus,
}

#[derive(Deserialize)]
struct RawPaneInfo {
    pane_id: String,
    terminal_id: String,
    workspace_id: String,
    tab_id: String,
    agent_status: AgentStatus,
}

#[derive(Deserialize)]
struct RawAgentInfo {
    terminal_id: String,
    workspace_id: String,
    tab_id: String,
    pane_id: String,
    #[serde(default)]
    agent: Option<String>,
    agent_status: AgentStatus,
    focused: bool,
    revision: u64,
    #[serde(default)]
    state_change_seq: u64,
    #[serde(default)]
    completion_seq: Option<u64>,
}

struct ValidatedWorkspace {
    active_tab_id: String,
    expected_tabs: u64,
    expected_panes: u64,
    actual_tabs: u64,
    actual_panes: u64,
}

struct ValidatedTab {
    workspace_id: HerdrId,
    expected_panes: u64,
    actual_panes: u64,
}

struct ValidatedPane {
    terminal_id: HerdrId,
    workspace_id: HerdrId,
    tab_id: HerdrId,
    status: AgentStatus,
}

struct ValidatedTopology {
    workspaces: BTreeMap<HerdrId, ValidatedWorkspace>,
    tabs: BTreeMap<HerdrId, ValidatedTab>,
    panes: BTreeMap<HerdrId, ValidatedPane>,
}

struct AgentStatusTotals {
    idle: u64,
    working: u64,
    blocked: u64,
    done: u64,
    unknown: u64,
}

/// Parses raw bytes emitted by `herdr api snapshot` into a validated [`HerdrSnapshot`].
///
/// # Errors
/// Returns [`HerdrError`] when the input is empty, oversized, unreadable, malformed, an API
/// error response, or fails strict structural validation.
pub fn parse_snapshot(raw: &[u8]) -> Result<HerdrSnapshot, HerdrError> {
    parse_snapshot_with_limit(raw, MAX_SNAPSHOT_BYTES)
}

/// Parses a UTF-8 JSON payload emitted by `herdr api snapshot` into a validated [`HerdrSnapshot`].
///
/// # Errors
/// Returns [`HerdrError`] when the input is empty, oversized, malformed, an API error response,
/// or fails strict structural validation.
pub fn parse_snapshot_str(raw: &str) -> Result<HerdrSnapshot, HerdrError> {
    parse_snapshot(raw.as_bytes())
}

pub(super) fn try_parse_api_error(raw: &[u8]) -> Option<HerdrError> {
    let text = std::str::from_utf8(raw).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    let envelope: RawEnvelope = serde_json::from_str(text).ok()?;
    let _ = NonEmptyText::parse(envelope.id).ok()?;
    if envelope.result.is_some() {
        return None;
    }
    let err = envelope.error?;
    let code = NonEmptyText::parse(err.code).ok()?.as_str().to_owned();
    let message = NonEmptyText::parse(err.message).ok()?.as_str().to_owned();
    Some(HerdrError::ApiError { code, message })
}

pub(super) fn parse_snapshot_with_limit(
    raw: &[u8],
    limit: usize,
) -> Result<HerdrSnapshot, HerdrError> {
    if raw.len() > limit {
        return Err(HerdrError::OutputTooLarge { limit });
    }
    let text = std::str::from_utf8(raw).map_err(HerdrError::InvalidUtf8)?;
    if text.trim().is_empty() {
        return Err(HerdrError::EmptySnapshot);
    }

    let envelope: RawEnvelope = serde_json::from_str(text).map_err(HerdrError::InvalidJson)?;
    let _ = NonEmptyText::parse(envelope.id)?;

    let result_value = match (envelope.result, envelope.error) {
        (Some(_), Some(_)) => {
            return Err(HerdrError::InvalidSnapshot {
                reason: "envelope contains both `result` and `error`".to_owned(),
            });
        }
        (None, None) => {
            return Err(HerdrError::InvalidSnapshot {
                reason: "envelope contains neither `result` nor `error`".to_owned(),
            });
        }
        (None, Some(err)) => {
            let code = NonEmptyText::parse(err.code)?.as_str().to_owned();
            let message = NonEmptyText::parse(err.message)?.as_str().to_owned();
            return Err(HerdrError::ApiError { code, message });
        }
        (Some(value), None) => value,
    };

    let header: RawResultHeader =
        serde_json::from_value(result_value).map_err(HerdrError::InvalidJson)?;
    if header.kind != "session_snapshot" {
        return Err(HerdrError::UnexpectedResponseType { found: header.kind });
    }
    let Some(snapshot_value) = header.snapshot else {
        return Err(HerdrError::InvalidSnapshot {
            reason: "missing `snapshot` payload in `session_snapshot` response".to_owned(),
        });
    };
    let raw_snapshot: RawSessionSnapshot =
        serde_json::from_value(snapshot_value).map_err(HerdrError::InvalidJson)?;

    validate_raw_snapshot(raw_snapshot)
}

fn index_workspaces(
    raw_workspaces: Vec<RawWorkspaceInfo>,
) -> Result<BTreeMap<HerdrId, ValidatedWorkspace>, HerdrError> {
    let mut workspaces = BTreeMap::new();
    for ws in raw_workspaces {
        let workspace_id = HerdrId::parse(ws.workspace_id)?;
        let _ = ws.agent_status;
        if workspaces
            .insert(
                workspace_id.clone(),
                ValidatedWorkspace {
                    active_tab_id: ws.active_tab_id,
                    expected_tabs: ws.tab_count,
                    expected_panes: ws.pane_count,
                    actual_tabs: 0,
                    actual_panes: 0,
                },
            )
            .is_some()
        {
            return Err(ValidationError::DuplicateIdentifier {
                kind: "workspace",
                id: workspace_id.to_string(),
            }
            .into());
        }
    }
    Ok(workspaces)
}

fn index_tabs(
    raw_tabs: Vec<RawTabInfo>,
    workspaces: &mut BTreeMap<HerdrId, ValidatedWorkspace>,
) -> Result<BTreeMap<HerdrId, ValidatedTab>, HerdrError> {
    let mut tabs = BTreeMap::new();
    for tab in raw_tabs {
        let tab_id = HerdrId::parse(tab.tab_id)?;
        let workspace_id = HerdrId::parse(tab.workspace_id)?;
        let _ = tab.agent_status;
        let Some(ws) = workspaces.get_mut(&workspace_id) else {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!("tab `{tab_id}` references unknown workspace `{workspace_id}`"),
            });
        };
        ws.actual_tabs = ws.actual_tabs.saturating_add(1);
        if tabs
            .insert(
                tab_id.clone(),
                ValidatedTab {
                    workspace_id,
                    expected_panes: tab.pane_count,
                    actual_panes: 0,
                },
            )
            .is_some()
        {
            return Err(ValidationError::DuplicateIdentifier {
                kind: "tab",
                id: tab_id.to_string(),
            }
            .into());
        }
    }
    Ok(tabs)
}

fn index_panes(
    raw_panes: Vec<RawPaneInfo>,
    workspaces: &mut BTreeMap<HerdrId, ValidatedWorkspace>,
    tabs: &mut BTreeMap<HerdrId, ValidatedTab>,
) -> Result<BTreeMap<HerdrId, ValidatedPane>, HerdrError> {
    let mut panes = BTreeMap::new();
    let mut seen_pane_terminals = BTreeSet::new();
    for pane in raw_panes {
        let pane_id = HerdrId::parse(pane.pane_id)?;
        let terminal_id = HerdrId::parse(pane.terminal_id)?;
        let workspace_id = HerdrId::parse(pane.workspace_id)?;
        let tab_id = HerdrId::parse(pane.tab_id)?;

        let Some(ws) = workspaces.get_mut(&workspace_id) else {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!("pane `{pane_id}` references unknown workspace `{workspace_id}`"),
            });
        };
        let Some(tab) = tabs.get_mut(&tab_id) else {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!("pane `{pane_id}` references unknown tab `{tab_id}`"),
            });
        };
        if tab.workspace_id != workspace_id {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!(
                    "pane `{pane_id}` workspace `{workspace_id}` does not match tab `{tab_id}` workspace `{}`",
                    tab.workspace_id
                ),
            });
        }
        ws.actual_panes = ws.actual_panes.saturating_add(1);
        tab.actual_panes = tab.actual_panes.saturating_add(1);

        if !seen_pane_terminals.insert(terminal_id.clone()) {
            return Err(ValidationError::DuplicateIdentifier {
                kind: "terminal",
                id: terminal_id.to_string(),
            }
            .into());
        }
        if panes
            .insert(
                pane_id.clone(),
                ValidatedPane {
                    terminal_id,
                    workspace_id,
                    tab_id,
                    status: pane.agent_status,
                },
            )
            .is_some()
        {
            return Err(ValidationError::DuplicateIdentifier {
                kind: "pane",
                id: pane_id.to_string(),
            }
            .into());
        }
    }
    Ok(panes)
}

fn verify_topology_counts(
    workspaces: &BTreeMap<HerdrId, ValidatedWorkspace>,
    tabs: &BTreeMap<HerdrId, ValidatedTab>,
) -> Result<(), HerdrError> {
    for (workspace_id, ws) in workspaces {
        if ws.actual_tabs != ws.expected_tabs {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!(
                    "workspace `{workspace_id}` tab_count {} does not match actual tab count {}",
                    ws.expected_tabs, ws.actual_tabs
                ),
            });
        }
        if ws.actual_panes != ws.expected_panes {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!(
                    "workspace `{workspace_id}` pane_count {} does not match actual pane count {}",
                    ws.expected_panes, ws.actual_panes
                ),
            });
        }
        if ws.expected_tabs > 0 {
            let active_tab_id = HerdrId::parse(ws.active_tab_id.clone())?;
            let Some(tab) = tabs.get(&active_tab_id) else {
                return Err(HerdrError::InvalidSnapshot {
                    reason: format!(
                        "workspace `{workspace_id}` active_tab_id `{active_tab_id}` does not exist"
                    ),
                });
            };
            if tab.workspace_id != *workspace_id {
                return Err(HerdrError::InvalidSnapshot {
                    reason: format!(
                        "workspace `{workspace_id}` active_tab_id `{active_tab_id}` belongs to `{}`",
                        tab.workspace_id
                    ),
                });
            }
        }
    }

    for (tab_id, tab) in tabs {
        if tab.actual_panes != tab.expected_panes {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!(
                    "tab `{tab_id}` pane_count {} does not match actual pane count {}",
                    tab.expected_panes, tab.actual_panes
                ),
            });
        }
    }
    Ok(())
}

fn validate_topology(
    raw_workspaces: Vec<RawWorkspaceInfo>,
    raw_tabs: Vec<RawTabInfo>,
    raw_panes: Vec<RawPaneInfo>,
) -> Result<ValidatedTopology, HerdrError> {
    let mut workspaces = index_workspaces(raw_workspaces)?;
    let mut tabs = index_tabs(raw_tabs, &mut workspaces)?;
    let panes = index_panes(raw_panes, &mut workspaces, &mut tabs)?;
    verify_topology_counts(&workspaces, &tabs)?;
    Ok(ValidatedTopology {
        workspaces,
        tabs,
        panes,
    })
}

fn validate_focus(
    focused_workspace_id: Option<String>,
    focused_tab_id: Option<String>,
    focused_pane_id: Option<String>,
    topology: &ValidatedTopology,
) -> Result<(), HerdrError> {
    if let Some(raw_ws) = focused_workspace_id {
        let id = HerdrId::parse(raw_ws)?;
        if !topology.workspaces.contains_key(&id) {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!("focused_workspace_id `{id}` does not exist"),
            });
        }
    }
    if let Some(raw_tab) = focused_tab_id {
        let id = HerdrId::parse(raw_tab)?;
        if !topology.tabs.contains_key(&id) {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!("focused_tab_id `{id}` does not exist"),
            });
        }
    }
    if let Some(raw_pane) = focused_pane_id {
        let id = HerdrId::parse(raw_pane)?;
        if !topology.panes.contains_key(&id) {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!("focused_pane_id `{id}` does not exist"),
            });
        }
    }
    Ok(())
}

fn validate_agents(
    raw_agents: Vec<RawAgentInfo>,
    panes: &BTreeMap<HerdrId, ValidatedPane>,
) -> Result<(Vec<AgentSnapshot>, AgentStatusTotals), HerdrError> {
    let mut agents = Vec::with_capacity(raw_agents.len());
    let mut totals = AgentStatusTotals {
        idle: 0,
        working: 0,
        blocked: 0,
        done: 0,
        unknown: 0,
    };

    for raw_agent in raw_agents {
        let terminal_id = HerdrId::parse(raw_agent.terminal_id)?;
        let workspace_id = HerdrId::parse(raw_agent.workspace_id)?;
        let tab_id = HerdrId::parse(raw_agent.tab_id)?;
        let pane_id = HerdrId::parse(raw_agent.pane_id)?;

        let Some(pane) = panes.get(&pane_id) else {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!("agent `{terminal_id}` references unknown pane `{pane_id}`"),
            });
        };
        if pane.terminal_id != terminal_id
            || pane.workspace_id != workspace_id
            || pane.tab_id != tab_id
        {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!(
                    "agent `{terminal_id}` topology ({workspace_id}/{tab_id}/{pane_id}) does not match pane `{pane_id}`"
                ),
            });
        }
        if pane.status != raw_agent.agent_status {
            return Err(HerdrError::InvalidSnapshot {
                reason: format!(
                    "agent `{terminal_id}` status `{}` does not match pane `{pane_id}` status `{}`",
                    raw_agent.agent_status, pane.status
                ),
            });
        }

        let agent_kind = match raw_agent.agent {
            Some(value) => Some(NonEmptyText::parse(value)?),
            None => None,
        };

        match raw_agent.agent_status {
            AgentStatus::Idle => totals.idle = totals.idle.saturating_add(1),
            AgentStatus::Working => totals.working = totals.working.saturating_add(1),
            AgentStatus::Blocked => totals.blocked = totals.blocked.saturating_add(1),
            AgentStatus::Done => totals.done = totals.done.saturating_add(1),
            AgentStatus::Unknown => totals.unknown = totals.unknown.saturating_add(1),
        }

        agents.push(AgentSnapshot::new(AgentSnapshotInput {
            terminal_id,
            issue_key: None,
            workspace_id,
            tab_id,
            pane_id,
            agent: agent_kind,
            status: raw_agent.agent_status,
            focused: raw_agent.focused,
            revision: raw_agent.revision,
            state_change_seq: raw_agent.state_change_seq,
            completion_seq: raw_agent.completion_seq,
        }));
    }

    agents.sort_by(|a, b| {
        (a.workspace_id(), a.tab_id(), a.pane_id(), a.terminal_id()).cmp(&(
            b.workspace_id(),
            b.tab_id(),
            b.pane_id(),
            b.terminal_id(),
        ))
    });

    Ok((agents, totals))
}

fn to_count(len: usize, kind: &'static str) -> Result<u64, HerdrError> {
    u64::try_from(len).map_err(|_| HerdrError::InvalidSnapshot {
        reason: format!("{kind} count overflows u64"),
    })
}

fn validate_raw_snapshot(raw: RawSessionSnapshot) -> Result<HerdrSnapshot, HerdrError> {
    let herdr_version = NonEmptyText::parse(raw.version)?;
    let protocol = NonZeroU32::new(raw.protocol).ok_or(ValidationError::InvalidField {
        field: "protocol",
        reason: "must be >= 1",
    })?;
    let _ = raw.layouts.len();

    let topology = validate_topology(raw.workspaces, raw.tabs, raw.panes)?;
    validate_focus(
        raw.focused_workspace_id,
        raw.focused_tab_id,
        raw.focused_pane_id,
        &topology,
    )?;

    let (agents, totals) = validate_agents(raw.agents, &topology.panes)?;

    let counters = SnapshotCounters {
        workspaces: to_count(topology.workspaces.len(), "workspace")?,
        tabs: to_count(topology.tabs.len(), "tab")?,
        panes: to_count(topology.panes.len(), "pane")?,
        agents: to_count(agents.len(), "agent")?,
        idle: totals.idle,
        working: totals.working,
        blocked: totals.blocked,
        done: totals.done,
        unknown: totals.unknown,
    };

    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version,
        protocol,
        counters,
        agents,
    })?)
}
