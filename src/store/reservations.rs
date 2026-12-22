use crate::{
    plan::ReservationDelivery,
    state::{NonEmptyText, Timestamp},
};

use super::{MachineState, StoreError};

impl MachineState {
    pub(crate) fn reservation_completed(&self, work_id: &str) -> bool {
        self.planning()
            .reservations
            .get(work_id)
            .is_some_and(|reservation| {
                !reservation.active
                    && reservation.delivery == ReservationDelivery::Dispatched
                    && self
                        .planning()
                        .executions
                        .get(work_id)
                        .is_none_or(|execution| !execution.submitted || execution.verified)
            })
    }

    pub(crate) fn retire_reservation(
        &mut self,
        work_id: &str,
        now: &Timestamp,
    ) -> Result<(), StoreError> {
        let Some(reservation) = self.planning().reservations.get(work_id) else {
            return Ok(());
        };
        let decision = self
            .decisions()
            .iter()
            .chain(self.history())
            .find(|decision| decision.id().as_str() == reservation.candidate_id);
        let retire_decision =
            !work_id.starts_with("pr:") || self.planning().executions.contains_key(work_id);
        let obsolete: Vec<_> = self
            .decisions()
            .iter()
            .filter(|candidate| {
                retire_decision
                    && (candidate.id().as_str() == reservation.candidate_id
                        || candidate.kind().as_str() == "finished_without_pr"
                            && decision.is_some_and(|decision| {
                                decision.event_ids() == candidate.event_ids()
                            }))
            })
            .map(|decision| decision.id().clone())
            .collect();
        for id in obsolete {
            self.mark_decision_obsolete(
                &id,
                now.clone(),
                NonEmptyText::parse("Completed reservation retired").map_err(|_| {
                    StoreError::InvalidField {
                        field: "reason",
                        reason: "invalid retirement reason",
                    }
                })?,
            )?;
        }
        self.planning_mut().reservations.remove(work_id);
        self.planning_mut().executions.remove(work_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{plan::Reservation, state::RepositoryId, store::RunMode};

    #[test]
    fn only_completed_dispatches_can_be_released() -> Result<(), Box<dyn std::error::Error>> {
        for (active, delivery, verified, expected) in [
            (false, ReservationDelivery::Dispatched, None, true),
            (false, ReservationDelivery::Dispatched, Some(true), true),
            (true, ReservationDelivery::Dispatched, Some(true), false),
            (false, ReservationDelivery::Starting, Some(true), false),
            (false, ReservationDelivery::Dispatched, Some(false), false),
        ] {
            let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
            let mut state = MachineState::empty(RunMode::Live, now.clone());
            state.planning_mut().reservations.insert(
                "owner/repository#1".into(),
                Reservation {
                    delivery,
                    candidate_id: "start-1".into(),
                    work_id: "owner/repository#1".into(),
                    repository: RepositoryId::parse("owner/repository")?,
                    reserved_at: now,
                    active,
                },
            );
            if let Some(verified) = verified {
                state.planning_mut().executions.insert(
                    "owner/repository#1".into(),
                    crate::run::dispatch::Execution {
                        decision_id: "start-1".into(),
                        workflow: "ticket".into(),
                        step: "start".into(),
                        terminal_id: "terminal-1".into(),
                        before_seq: 0,
                        before_completion: None,
                        submitted: true,
                        verified,
                        expects_pr: true,
                    },
                );
            }
            assert_eq!(state.reservation_completed("owner/repository#1"), expected);
            assert!(!state.reservation_completed("missing"));
        }
        Ok(())
    }
}
