use std::collections::BTreeSet;

use agent_supervisor_store::{
    cleanup::SessionCleanup,
    control::work_key,
    planning::CompletionConfirmation,
    store::{DecisionId, DecisionRecord, DecisionStatus, MachineState},
};

use super::binding;

pub(super) struct CompletionDecisions<'a> {
    state: &'a MachineState,
    work: &'a str,
    launch: Option<&'a DecisionRecord>,
    completion: Option<&'a CompletionConfirmation>,
}

impl<'a> CompletionDecisions<'a> {
    pub(super) fn new(
        state: &'a MachineState,
        record: &'a SessionCleanup,
        work: &'a str,
        terminal: &str,
        completion_seq: Option<u64>,
    ) -> Result<Self, String> {
        let execution = binding::bound_execution(state, record, work, terminal);
        let launch = execution
            .as_ref()
            .and_then(|execution| DecisionId::parse(execution.decision_id).ok())
            .and_then(|id| state.find_decision(&id));
        if launch.is_some_and(|decision| {
            decision.status().is_active()
                && decision
                    .human_context()
                    .is_some_and(|context| context.question.is_some())
        }) {
            return Err("pending_human_decision".to_owned());
        }
        let completion =
            execution
                .and_then(|execution| execution.completion)
                .filter(|completion| {
                    completion.confirmed && Some(completion.completion_seq) == completion_seq
                });
        Ok(Self {
            state,
            work,
            launch,
            completion,
        })
    }

    pub(super) fn check_exclusions(
        &self,
        keys: &BTreeSet<String>,
        ignored: &BTreeSet<String>,
    ) -> Result<(), String> {
        if keys
            .iter()
            .any(|key| ignored.contains(key) || self.state.planning().ignored_work.contains(key))
        {
            return Err("work_excluded".to_owned());
        }
        Ok(())
    }

    pub(super) fn check(
        &self,
        keys: &BTreeSet<String>,
        publication_verified: bool,
    ) -> Result<Vec<agent_supervisor_store::store::DecisionId>, String> {
        let mut stale = Vec::new();
        for decision in self
            .state
            .decisions()
            .iter()
            .filter(|decision| blocks_cleanup(decision, keys))
        {
            let from_this_launch = self.launch.is_none_or(|launch| {
                launch.created_at() <= decision.created_at()
                    && launch.event_ids() == decision.event_ids()
            });
            let superseded_question = decision.human_context().is_some_and(|context| {
                context.work_id.as_str() == self.work
                    && from_this_launch
                    && self
                        .completion
                        .is_some_and(|completion| decision.created_at() < &completion.observed_at)
            });
            let administrative_wait = matches!(
                decision.kind().as_str(),
                "finished_without_pr" | "workflow_human" | "dispatch_start_unverified"
            ) && decision
                .human_context()
                .is_none_or(|context| context.question.is_none());
            if !publication_verified || !(superseded_question || administrative_wait) {
                return Err("pending_human_decision".to_owned());
            }
            stale.push(decision.id().clone());
        }
        Ok(stale)
    }
}

fn blocks_cleanup(decision: &DecisionRecord, keys: &BTreeSet<String>) -> bool {
    (decision.status() == DecisionStatus::AwaitingHuman
        || decision.status().is_active()
            && (decision.human_context().is_some() || decision.is_operator_notification()))
        && (decision
            .human_context()
            .is_some_and(|context| keys.contains(context.work_id.as_str()))
            || decision
                .event_ids()
                .iter()
                .any(|event| keys.contains(&work_key(event))))
}
