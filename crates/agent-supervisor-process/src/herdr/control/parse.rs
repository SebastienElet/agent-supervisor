use std::path::PathBuf;

use agent_supervisor_domain::HerdrId;
use serde_json::Value;

use super::{
    DispatchPane, DispatchSession, DispatchSnapshot, DispatchWorkspace, HerdrControlError,
    PreparedWorktree,
};

pub(in crate::herdr) fn is_worktree_collision(failure: &str) -> bool {
    failure.contains("already exists")
        || failure.contains("already checked out at")
        || failure.contains("already used by worktree at")
}

pub(in crate::herdr) fn collision_checkout_path(failure: &str) -> Option<PathBuf> {
    let path = if let Some((_, rest)) = failure
        .split_once("already checked out at '")
        .or_else(|| failure.split_once("already used by worktree at '"))
    {
        rest.lines().next()?.rsplit_once('\'')?.0
    } else {
        let (before, _) = failure.split_once("' already exists")?;
        before.rsplit_once("fatal: '")?.1
    };
    (!path.is_empty()).then(|| PathBuf::from(path))
}

pub(super) fn parse_prepared_worktree(
    response: &Value,
    created_checkout: bool,
) -> Result<PreparedWorktree, HerdrControlError> {
    let expected = if created_checkout {
        "worktree_created"
    } else {
        "worktree_opened"
    };
    if response.pointer("/result/type").and_then(Value::as_str) != Some(expected) {
        return Err(HerdrControlError::InvalidResponse {
            detail: "missing confirmation of a new Herdr workspace".to_owned(),
        });
    }
    let workspace_id = response
        .pointer("/result/workspace/workspace_id")
        .and_then(Value::as_str)
        .filter(|id| !id.starts_with('-'))
        .and_then(|id| HerdrId::parse(id).ok())
        .ok_or_else(|| HerdrControlError::InvalidResponse {
            detail: "missing or invalid created workspace ID".to_owned(),
        })?;
    let root_pane_id = response
        .pointer("/result/root_pane/pane_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(PreparedWorktree {
        workspace_id,
        root_pane_id,
        created_checkout,
        already_open: response
            .pointer("/result/already_open")
            .and_then(Value::as_bool)
            == Some(true),
    })
}

pub(super) fn parse_dispatch_snapshot(
    value: &Value,
) -> Result<DispatchSnapshot, HerdrControlError> {
    let snapshot =
        value
            .pointer("/result/snapshot")
            .ok_or_else(|| HerdrControlError::InvalidResponse {
                detail: "missing Herdr snapshot".to_owned(),
            })?;
    let raw_workspaces = snapshot_array(snapshot, "workspaces")?;
    let raw_panes = snapshot_array(snapshot, "panes")?;
    let raw_agents = snapshot_array(snapshot, "agents")?;

    let workspaces = raw_workspaces
        .iter()
        .map(|workspace| DispatchWorkspace {
            workspace_id: optional_str(workspace, "workspace_id"),
            checkout_path: workspace
                .pointer("/worktree/checkout_path")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
        .collect();
    let panes = raw_panes
        .iter()
        .map(|pane| DispatchPane {
            workspace_id: optional_str(pane, "workspace_id"),
            terminal_id: optional_str(pane, "terminal_id"),
            pane_id: optional_str(pane, "pane_id"),
        })
        .collect();
    let agents = raw_agents
        .iter()
        .filter_map(|agent| {
            Some(DispatchSession {
                name: optional_str(agent, "name").filter(|name| !name.is_empty()),
                terminal_id: agent.get("terminal_id")?.as_str()?.to_owned(),
                pane_id: agent.get("pane_id")?.as_str()?.to_owned(),
                agent: optional_str(agent, "agent"),
                status: agent.get("agent_status")?.as_str()?.to_owned(),
                state_change_seq: agent
                    .get("state_change_seq")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                completion_seq: agent.get("completion_seq").and_then(Value::as_u64),
                managed: true,
            })
        })
        .collect();

    Ok(DispatchSnapshot {
        workspaces,
        panes,
        agents,
    })
}

fn snapshot_array<'a>(snapshot: &'a Value, field: &str) -> Result<&'a [Value], HerdrControlError> {
    snapshot
        .get(field)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| HerdrControlError::InvalidResponse {
            detail: "incomplete Herdr snapshot".to_owned(),
        })
}

fn optional_str(value: &Value, field: &str) -> Option<String> {
    value.get(field).and_then(Value::as_str).map(str::to_owned)
}
