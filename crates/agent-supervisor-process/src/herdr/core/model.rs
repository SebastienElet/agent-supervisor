use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{AgentStatus, HerdrId, ValidationError};
use serde::Deserialize;

pub(super) const LABEL_MANAGED: &str = "agent-supervisor.managed";
pub(super) const LABEL_HARNESS: &str = "agent-supervisor.harness";
pub(super) const LABEL_NAME: &str = "agent-supervisor.name";
pub(super) const LABEL_CHECKOUT: &str = "agent-supervisor.checkout";
pub(super) const LABEL_REPO_ROOT: &str = "agent-supervisor.repo-root";

#[derive(Debug, Clone, Deserialize)]
pub(super) struct CoreLsSummaryList {
    #[serde(default)]
    pub terminals: Vec<CoreLsSummary>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct CoreLsSummary {
    pub address: String,
    #[serde(default)]
    pub state: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct CoreListResult {
    pub terminals: Vec<CoreTerminal>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct CoreTerminal {
    pub address: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub status: Option<CoreStatus>,
    #[serde(default)]
    pub status_ms: Option<u64>,
    #[serde(default)]
    pub reported: bool,
    #[serde(default)]
    pub turn: u64,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub foreground: Option<CoreForeground>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct CoreStatus {
    pub state: String,
    #[serde(default)]
    pub app: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct CoreForeground {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct CoreWaitResult {
    pub ended: bool,
    pub reason: String,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct AppWorld {
    #[serde(default)]
    pub spaces: Vec<AppSpace>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct AppSpace {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub folder: String,
    #[serde(default)]
    pub machine: Option<String>,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub tabs: Vec<AppTab>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct AppTab {
    pub id: String,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub terminals: Vec<AppTerminal>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct AppTerminal {
    pub terminal: String,
    pub pane: String,
}

#[derive(Debug, Clone)]
pub(super) struct AppTerminalLocation {
    pub space_id: String,
    pub space_name: String,
    pub space_folder: String,
    pub tab_id: String,
    pub pane_id: String,
    pub focused: bool,
    pub space_tab_count: usize,
    pub space_pane_count: usize,
}

pub(super) fn index_app_terminals(world: &AppWorld) -> BTreeMap<String, AppTerminalLocation> {
    let mut index = BTreeMap::new();
    for space in &world.spaces {
        if space
            .machine
            .as_deref()
            .is_some_and(|machine| !machine.is_empty())
        {
            continue;
        }
        let space_tab_count = space.tabs.len();
        let space_pane_count: usize = space.tabs.iter().map(|tab| tab.terminals.len()).sum();
        for tab in &space.tabs {
            for terminal in &tab.terminals {
                if terminal.terminal.contains('/') {
                    continue;
                }
                index.insert(
                    terminal.terminal.clone(),
                    AppTerminalLocation {
                        space_id: space.id.clone(),
                        space_name: space.name.clone(),
                        space_folder: space.folder.clone(),
                        tab_id: tab.id.clone(),
                        pane_id: terminal.pane.clone(),
                        focused: space.active && tab.active,
                        space_tab_count,
                        space_pane_count,
                    },
                );
            }
        }
    }
    index
}

pub(super) fn is_managed_terminal(terminal: &CoreTerminal) -> bool {
    terminal.labels.get(LABEL_MANAGED).map(String::as_str) == Some("1")
}

pub(super) fn is_local_live_terminal(terminal: &CoreTerminal) -> bool {
    terminal.state == "live" && !terminal.address.is_empty() && !terminal.address.contains('/')
}

pub(super) fn is_active_session_terminal(terminal: &CoreTerminal) -> bool {
    let status = map_terminal_status(terminal);
    if matches!(status, AgentStatus::Working | AgentStatus::Blocked) {
        return true;
    }
    if status == AgentStatus::Unknown
        && (infer_harness(terminal).is_some() || terminal.status.is_some())
    {
        return true;
    }
    false
}

pub(super) fn is_local_observable_terminal(
    terminal: &CoreTerminal,
    app_index: &BTreeMap<String, AppTerminalLocation>,
) -> bool {
    if !is_local_live_terminal(terminal) {
        return false;
    }
    let managed = is_managed_terminal(terminal);
    let has_space_label = terminal
        .labels
        .get("herdr.space")
        .is_some_and(|space| !space.is_empty());
    let in_app = app_index.contains_key(&terminal.address);
    if terminal.parent.is_some() && !managed && !has_space_label && !in_app {
        return false;
    }
    managed || has_space_label || in_app
}

pub(super) fn map_terminal_status(terminal: &CoreTerminal) -> AgentStatus {
    if terminal.reason.as_deref() == Some("spawn_pending") {
        return AgentStatus::Unknown;
    }
    match terminal.status.as_ref().map(|status| status.state.as_str()) {
        Some("working") => AgentStatus::Working,
        Some("blocked" | "error") => AgentStatus::Blocked,
        Some("done") => AgentStatus::Done,
        Some("idle") => AgentStatus::Idle,
        Some(_) | None => AgentStatus::Unknown,
    }
}

pub(super) fn map_completion_seq(terminal: &CoreTerminal) -> Option<u64> {
    if terminal.reason.as_deref() == Some("spawn_pending") {
        return None;
    }
    (terminal.reported && terminal.turn > 0 && terminal.status.is_some()).then_some(terminal.turn)
}

pub(super) fn map_state_change_seq(terminal: &CoreTerminal) -> u64 {
    if terminal.reason.as_deref() == Some("spawn_pending") || terminal.status.is_none() {
        return 0;
    }
    terminal.status_ms.unwrap_or(0)
}

fn normalize_harness_token(raw: &str) -> Option<&'static str> {
    let base = Path::new(raw)
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or(raw);
    match base {
        "claude" | "claude-code" => Some("claude"),
        "codex" => Some("codex"),
        "agy" | "antigravity" => Some("agy"),
        "cursor" | "cursor-agent" | "grok" => Some("cursor"),
        _ => None,
    }
}

fn infer_harness_from_argv(argv: &[String]) -> Option<String> {
    argv.iter()
        .find_map(|arg| normalize_harness_token(arg).map(str::to_owned))
}

pub(super) fn infer_harness(terminal: &CoreTerminal) -> Option<String> {
    if let Some(harness) = terminal
        .labels
        .get(LABEL_HARNESS)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        return Some(harness.to_owned());
    }
    if let Some(app) = terminal
        .status
        .as_ref()
        .and_then(|status| status.app.as_deref())
        && let Some(kind) = normalize_harness_token(app)
    {
        return Some(kind.to_owned());
    }
    if let Some(kind) = infer_harness_from_argv(&terminal.argv) {
        return Some(kind);
    }
    terminal.foreground.as_ref().and_then(|fg| {
        infer_harness_from_argv(&fg.argv)
            .or_else(|| normalize_harness_token(&fg.name).map(str::to_owned))
    })
}

pub(super) fn terminal_checkout_path(
    terminal: &CoreTerminal,
    location: Option<&AppTerminalLocation>,
) -> Option<PathBuf> {
    let candidates = [
        terminal.labels.get(LABEL_CHECKOUT).map(String::as_str),
        (!terminal.cwd.is_empty()).then_some(terminal.cwd.as_str()),
        location
            .map(|loc| loc.space_folder.as_str())
            .filter(|folder| !folder.is_empty()),
        terminal
            .foreground
            .as_ref()
            .map(|fg| fg.cwd.as_str())
            .filter(|cwd| !cwd.is_empty()),
    ];
    candidates
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .find(|path| path.is_absolute())
}

pub(super) fn terminal_topology_ids(
    terminal: &CoreTerminal,
    location: Option<&AppTerminalLocation>,
) -> Result<(HerdrId, HerdrId, HerdrId, HerdrId), ValidationError> {
    let terminal_id = HerdrId::core_terminal(&terminal.address)?;
    let workspace_id = if let Some(loc) = location {
        HerdrId::core_space(&loc.space_id)?
    } else if let Some(space) = terminal
        .labels
        .get("herdr.space")
        .filter(|value| !value.is_empty() && !value.contains('/'))
    {
        HerdrId::core_space(space)?
    } else {
        HerdrId::core_detached_space(&terminal.address)?
    };
    let tab_id = if let Some(loc) = location {
        HerdrId::core_tab(&loc.tab_id)?
    } else if let Some(tab) = terminal
        .labels
        .get("herdr.tab")
        .filter(|value| !value.is_empty() && !value.contains('/'))
    {
        HerdrId::core_tab(tab)?
    } else {
        HerdrId::core_tab(&terminal.address)?
    };
    let raw_pane = location.map_or(terminal.address.as_str(), |loc| loc.pane_id.as_str());
    let pane_id = HerdrId::core_pane(raw_pane, &terminal.address)?;
    Ok((workspace_id, tab_id, pane_id, terminal_id))
}
