use agent_supervisor_domain::Timestamp;
use agent_supervisor_process::git::GitDispatchPort;
use agent_supervisor_store::store::{MachineState, RunLock};

use crate::{
    plan::PlanPolicy,
    run::{RunError, dispatch::DispatchConfig},
};

pub(in crate::run::dispatch) fn reconcile_worktree_collisions(
    _config: &DispatchConfig,
    _git_port: &dyn GitDispatchPort,
    lock: &RunLock,
    state: &mut MachineState,
    _policy: &PlanPolicy,
    now: &Timestamp,
) -> Result<(), RunError> {
    let before = state.clone();
    let _ = crate::run::human::retire_legacy_ticket_decisions(state, now)?;
    if *state != before {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    Ok(())
}
