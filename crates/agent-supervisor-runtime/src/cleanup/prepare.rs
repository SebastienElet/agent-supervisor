use std::collections::BTreeSet;

use agent_supervisor_domain::HerdrId;
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup},
    store::{DecisionId, MachineState},
};

use super::{
    CleanupInputs, CleanupPorts, binding, legacy, publication, squash,
    workspace::{eligible_workspace, require_done, verify_checkout},
};

pub(super) fn prepare(
    state: &MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
    work: &str,
    terminal: &str,
    record: &mut SessionCleanup,
    ignored: &BTreeSet<String>,
) -> Result<(HerdrId, CloseRequest, Vec<DecisionId>), String> {
    if record.work_id != work {
        return Err("workspace_ownership_unverified".to_owned());
    }
    let Some(agent) = inputs
        .snapshot
        .agents()
        .iter()
        .find(|agent| agent.terminal_id().as_str() == terminal)
    else {
        return Err("agent_unknown".to_owned());
    };
    if inputs
        .snapshot
        .is_workspace_unresolved(agent.workspace_id())
        || record.launch.as_ref().is_some_and(|launch| {
            agent.workspace_id() != &launch.workspace || agent.pane_id() != &launch.root_pane
        })
    {
        return Err("workspace_unknown".to_owned());
    }
    require_done(agent.status())?;
    let confirmed_seq =
        confirmed_completion_seq(state, record, work, terminal, agent.completion_seq())?;
    if agent.issue_key().is_some_and(|key| key.as_str() != work) && !work.starts_with("pr:") {
        return Err("work_item_changed".to_owned());
    }
    let workspaces = ports.herdr.list_workspaces()?;
    let workspace = eligible_workspace(&workspaces, agent.workspace_id(), terminal)?;
    if workspace.completion_seq != Some(confirmed_seq) {
        return Err("completion_unconfirmed".to_owned());
    }
    if workspace.pane_id.as_ref() != Some(agent.pane_id()) {
        return Err("workspace_unknown".to_owned());
    }
    let reused_launch = legacy::reused_launch(state, record, agent, workspace);
    let legacy_name = if reused_launch.is_none()
        && record
            .launch
            .as_ref()
            .is_none_or(|launch| launch.legacy_agent_name.is_some())
    {
        Some(legacy::verify_identity(state, record, terminal, workspace)?)
    } else {
        None
    };
    let checkout = verify_checkout(
        ports.git,
        inputs.policy,
        workspace,
        record,
        reused_launch,
        legacy_name,
    )?;
    let head = ports.git.head(&checkout)?;
    let (mut request, mut stale_decisions) =
        publication::completion(state, inputs, ports.github, record, agent, ignored, &head)?;
    if ports.git.head(&checkout)? != head {
        return Err("checkout_head_changed".to_owned());
    }
    if !ports.git.is_worktree_clean(&checkout)? {
        return Err("dirty_worktree".to_owned());
    }
    if request.merged_pull_request.is_none() && !ports.git.remote_contains(&checkout, &head)? {
        if request.reason != "ticket_completed" {
            return Err("unpushed_commits".to_owned());
        }
        let (merged, superseded) = squash::publication(
            state,
            inputs,
            ports,
            record,
            agent,
            ignored,
            (&checkout, &head),
        )?;
        request = merged;
        stale_decisions.extend(superseded);
        stale_decisions.sort_unstable();
        stale_decisions.dedup();
        if ports.git.head(&checkout)? != head {
            return Err("checkout_head_changed".to_owned());
        }
        if !ports.git.is_worktree_clean(&checkout)? {
            return Err("dirty_worktree".to_owned());
        }
    }
    let fresh = ports.herdr.list_workspaces()?;
    let fresh_workspace = eligible_workspace(&fresh, &workspace.id, terminal)?;
    if fresh_workspace.completion_seq != Some(confirmed_seq) {
        return Err("completion_unconfirmed".to_owned());
    }
    if fresh_workspace != workspace {
        return Err("workspace_changed".to_owned());
    }
    Ok((workspace.id.clone(), request, stale_decisions))
}

fn confirmed_completion_seq(
    state: &MachineState,
    record: &SessionCleanup,
    work: &str,
    terminal: &str,
    live_completion_seq: Option<u64>,
) -> Result<u64, String> {
    let Some(execution) = binding::bound_execution(state, record, work, terminal) else {
        return Err("workspace_ownership_unverified".to_owned());
    };
    let Some(completion) = execution
        .completion
        .filter(|completion| completion.confirmed)
    else {
        return Err("completion_unconfirmed".to_owned());
    };
    if live_completion_seq <= execution.before_completion
        || live_completion_seq != Some(completion.completion_seq)
    {
        return Err("completion_unconfirmed".to_owned());
    }
    Ok(completion.completion_seq)
}
