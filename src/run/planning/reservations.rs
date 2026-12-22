use crate::{
    herdr::{AgentStatus, HerdrSnapshot},
    run::RunError,
    store::MachineState,
};

pub(super) fn retire_completed(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
) -> Result<(), RunError> {
    let retired: Vec<_> = state
        .planning()
        .reservations
        .values()
        .filter(|reservation| {
            let observed: Vec<_> = herdr
                .agents()
                .iter()
                .filter(|agent| {
                    agent
                        .issue_key()
                        .is_some_and(|key| key.as_str() == reservation.work_id)
                        || state
                            .planning()
                            .executions
                            .get(&reservation.work_id)
                            .is_some_and(|execution| {
                                execution.terminal_id == agent.terminal_id().as_str()
                            })
                })
                .collect();
            if !state.reservation_completed(&reservation.work_id)
                || observed.iter().any(|agent| {
                    matches!(
                        agent.status(),
                        AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown
                    )
                })
                || observed.is_empty()
                    && herdr
                        .active_issue_sessions()
                        .iter()
                        .any(|key| key.as_str() == reservation.work_id)
            {
                return false;
            }
            reservation.work_id.starts_with("pr:")
                || state
                    .adapters()
                    .values()
                    .flat_map(crate::state::AdapterResult::tickets)
                    .any(|ticket| {
                        ticket.key().as_str() == reservation.work_id
                            && (ticket.updated_at().instant() > reservation.reserved_at.instant()
                                || ticket.has_open_pull_request())
                    })
        })
        .map(|reservation| reservation.work_id.clone())
        .collect();
    let now = state.updated_at().clone();
    for work in retired {
        state
            .retire_reservation(&work, &now)
            .map_err(RunError::Store)?;
    }
    Ok(())
}
