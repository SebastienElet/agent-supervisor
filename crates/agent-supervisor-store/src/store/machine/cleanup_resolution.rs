use agent_supervisor_domain::{EventId, NonEmptyText, Timestamp};

use super::MachineState;
use crate::{
    cleanup::{CleanupRevisionResolution, CleanupRevisionResolutionKind},
    store::{DecisionId, DecisionRecord, DecisionStatus, StoreError},
};

const CLEANUP_REVISION_AMBIGUOUS_KIND: &str = "cleanup_revision_ambiguous";

impl MachineState {
    /// Records an explicit operator resolution (`rerun` or `delivered`) for a
    /// `cleanup_revision_ambiguous` decision.
    ///
    /// Repeating the same resolution for the same decision is idempotent. Recording a different
    /// resolution for an already resolved decision fails closed.
    ///
    /// # Errors
    /// Returns [`StoreError`] when the decision is missing, has a different kind, lacks a ticket
    /// event or work identity, is already resolved with a conflicting outcome, is no longer
    /// active, has a regressing timestamp, or has no matching unresolved legacy closed cleanup.
    pub fn resolve_cleanup_revision_ambiguity(
        &mut self,
        id: &DecisionId,
        resolution: CleanupRevisionResolutionKind,
        resolved_at: Timestamp,
    ) -> Result<(), StoreError> {
        let decision = self
            .find_decision(id)
            .ok_or_else(|| StoreError::DecisionNotFound { id: id.to_string() })?
            .clone();
        let (ticket_event, work_id) = validate_cleanup_ambiguity_decision(&decision)?;
        if self.existing_cleanup_resolution_matches(id, resolution, decision.status())? {
            return Ok(());
        }
        if !decision.status().is_active() {
            return Err(StoreError::InvalidCombination {
                reason: "cleanup_revision_ambiguous decision is no longer active",
            });
        }
        if &resolved_at < decision.updated_at() {
            return Err(StoreError::InvalidCombination {
                reason: "cleanup revision resolution timestamp precedes decision timestamp",
            });
        }
        let matched_terminals = self.unresolved_legacy_cleanup_terminals(&work_id);
        if matched_terminals.is_empty() {
            return Err(StoreError::InvalidCombination {
                reason: "no unresolved legacy closed cleanup record matches this decision",
            });
        }

        let note = resolution_note(resolution)?;
        let was_sent = decision
            .transitions()
            .iter()
            .any(|transition| transition.to() == DecisionStatus::Sent);
        if was_sent {
            self.mark_decision_handled(id, resolved_at.clone(), None, Some(note))?;
        } else {
            self.mark_decision_obsolete(id, resolved_at.clone(), note)?;
        }

        let event_outcome = match resolution {
            CleanupRevisionResolutionKind::Rerun => "resolved:rerun",
            CleanupRevisionResolutionKind::Delivered => "resolved:delivered",
        };
        let recorded = CleanupRevisionResolution {
            decision_id: id.clone(),
            resolution,
            resolved_at,
        };
        for terminal in matched_terminals {
            if let Some(record) = self.planning.session_cleanups.get_mut(&terminal) {
                record.revision_resolution = Some(recorded.clone());
                if resolution == CleanupRevisionResolutionKind::Delivered {
                    record.delivered_event = Some(ticket_event.clone());
                }
                record.event(&recorded.resolved_at, event_outcome.to_owned());
            }
        }
        Ok(())
    }

    fn existing_cleanup_resolution_matches(
        &self,
        id: &DecisionId,
        resolution: CleanupRevisionResolutionKind,
        status: DecisionStatus,
    ) -> Result<bool, StoreError> {
        let mut saw_existing = false;
        let mut all_match = true;
        for record in self.planning.session_cleanups.values() {
            if let Some(existing) = record
                .revision_resolution
                .as_ref()
                .filter(|existing| existing.decision_id == *id)
            {
                saw_existing = true;
                all_match &= existing.resolution == resolution;
            }
        }
        if !saw_existing {
            return Ok(false);
        }
        if all_match && !status.is_active() {
            return Ok(true);
        }
        Err(StoreError::InvalidCombination {
            reason: "a conflicting cleanup revision resolution is already recorded for this decision",
        })
    }

    fn unresolved_legacy_cleanup_terminals(&self, work_id: &str) -> Vec<String> {
        self.planning
            .session_cleanups
            .iter()
            .filter(|(_, record)| {
                record.work_id == work_id
                    && record.closed
                    && record.blocks_ticket_start()
                    && !record.requires_publication_check()
                    && record.delivered_event.is_none()
                    && record.revision_resolution.is_none()
            })
            .map(|(terminal, _)| terminal.clone())
            .collect()
    }
}

fn validate_cleanup_ambiguity_decision(
    decision: &DecisionRecord,
) -> Result<(EventId, String), StoreError> {
    if decision.kind().as_str() != CLEANUP_REVISION_AMBIGUOUS_KIND {
        return Err(StoreError::InvalidCombination {
            reason: "cleanup revision resolution requires a cleanup_revision_ambiguous decision",
        });
    }
    let ticket_event = decision
        .event_ids()
        .iter()
        .find(|event| matches!(event, EventId::Ticket { .. }))
        .cloned()
        .ok_or(StoreError::InvalidCombination {
            reason: "cleanup_revision_ambiguous decision lacks a ticket event",
        })?;
    let work_id = decision
        .human_context()
        .map(|context| context.work_id.as_str().to_owned())
        .ok_or(StoreError::InvalidCombination {
            reason: "cleanup_revision_ambiguous decision lacks a work identity",
        })?;
    Ok((ticket_event, work_id))
}

fn resolution_note(resolution: CleanupRevisionResolutionKind) -> Result<NonEmptyText, StoreError> {
    let text = match resolution {
        CleanupRevisionResolutionKind::Rerun => {
            "Operator confirmed this ticket revision needs a new run"
        }
        CleanupRevisionResolutionKind::Delivered => {
            "Operator confirmed this ticket revision is already delivered"
        }
    };
    NonEmptyText::parse(text).map_err(|_| StoreError::InvalidField {
        field: "reason",
        reason: "invalid cleanup revision resolution reason",
    })
}
