use agent_supervisor_domain::{EventId, NonEmptyText};
use serde::{Deserialize, Serialize};

use super::DecisionRecord;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanDecisionContext {
    pub work_id: NonEmptyText,
    pub question: Option<NonEmptyText>,
}

impl DecisionRecord {
    #[must_use]
    pub const fn human_context(&self) -> Option<&HumanDecisionContext> {
        self.human_context.as_ref()
    }

    pub(in crate::store) fn set_human_context(&mut self, context: HumanDecisionContext) {
        self.human_context = Some(context);
    }

    pub(in crate::store) fn take_agent_question(&mut self) -> Option<NonEmptyText> {
        self.human_context.as_mut()?.question.take()
    }

    #[must_use]
    pub fn is_operator_notification(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "agent_question"
                | "workflow_human"
                | "finished_without_pr"
                | "review_requested"
                | "ci_intervention"
                | "dispatch_start_unverified"
        ) || (self.kind.as_str() == "declared_blocked"
            && self
                .event_ids
                .iter()
                .any(|event| matches!(event, EventId::Herdr { .. })))
    }
}
