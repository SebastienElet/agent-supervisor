use super::{
    HerdrError, HerdrId, RawPaneInfo, RawTabInfo, RawWorkspaceInfo, ValidatedPane, ValidatedTab,
    ValidatedTopology, ValidatedWorkspace,
};
use agent_supervisor_domain::ValidationError;
use std::collections::{BTreeMap, BTreeSet};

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

pub(super) fn validate_topology(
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

pub(super) fn validate_focus(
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
