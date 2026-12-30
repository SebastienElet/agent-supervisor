use std::collections::BTreeSet;

use agent_supervisor_domain::{EventId, PullRequestKey};
use agent_supervisor_store::{
    cleanup::SessionCleanup,
    control::work_key,
    planning::CompletionConfirmation,
    store::{DecisionId, DecisionRecord, DecisionStatus, MachineState},
};

use super::binding;

pub(super) struct PublicationResolution<'a> {
    pub publication_verified: bool,
    pub work_terminal: bool,
    pub review_verdict_published: bool,
    pub review_event: Option<&'a EventId>,
    pub merged_pr: Option<&'a PullRequestKey>,
}

pub(super) struct CompletionDecisions<'a> {
    state: &'a MachineState,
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
    ) -> Self {
        let execution = binding::bound_execution(state, record, work, terminal);
        let launch = execution
            .as_ref()
            .and_then(|execution| DecisionId::parse(execution.decision_id).ok())
            .and_then(|id| state.find_decision(&id));
        let completion =
            execution
                .and_then(|execution| execution.completion)
                .filter(|completion| {
                    completion.confirmed && Some(completion.completion_seq) == completion_seq
                });
        Self {
            state,
            launch,
            completion,
        }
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
        resolution: &PublicationResolution<'_>,
    ) -> Result<Vec<DecisionId>, String> {
        let mut stale = Vec::new();
        for decision in self.state.decisions().iter().filter(|decision| {
            blocks_cleanup(decision, keys)
                || (self.is_launch(decision)
                    && decision
                        .human_context()
                        .is_some_and(|context| context.question.is_some()))
        }) {
            if self.is_unrelated_newer_review_request(decision, resolution)
                || self.is_unrelated_post_merge_validation(decision, resolution)
            {
                continue;
            }
            if !resolution.publication_verified || !self.is_superseded(decision, resolution) {
                return Err("pending_human_decision".to_owned());
            }
            stale.push(decision.id().clone());
        }
        Ok(stale)
    }

    fn is_launch(&self, decision: &DecisionRecord) -> bool {
        self.launch
            .is_some_and(|launch| launch.id() == decision.id())
    }

    fn is_unrelated_newer_review_request(
        &self,
        decision: &DecisionRecord,
        resolution: &PublicationResolution<'_>,
    ) -> bool {
        if resolution.work_terminal {
            return false;
        }
        let Some(review_event) = resolution.review_event else {
            return false;
        };
        decision.kind().as_str() == crate::run::REVIEW_REQUESTED
            && !self.is_launch(decision)
            && decision.event_ids() != std::slice::from_ref(review_event)
            && self
                .launch
                .is_none_or(|launch| decision.created_at() >= launch.created_at())
    }

    fn is_unrelated_post_merge_validation(
        &self,
        decision: &DecisionRecord,
        resolution: &PublicationResolution<'_>,
    ) -> bool {
        !resolution.work_terminal
            && decision.kind().as_str() == crate::run::KIND_POST_MERGE_VALIDATION
            && !self.is_launch(decision)
    }

    fn is_superseded(
        &self,
        decision: &DecisionRecord,
        resolution: &PublicationResolution<'_>,
    ) -> bool {
        let decision_pr_merged = resolution.merged_pr.is_some_and(|merged| {
            decision
                .event_ids()
                .iter()
                .any(|event| event.pull_request() == Some(merged))
        });
        if resolution.work_terminal || resolution.review_verdict_published || decision_pr_merged {
            return true;
        }
        let administrative_wait = decision.kind().as_str() == "cleanup_revision_ambiguous"
            || matches!(
                decision.kind().as_str(),
                "finished_without_pr" | "workflow_human" | "dispatch_start_unverified"
            ) && decision
                .human_context()
                .is_none_or(|context| context.question.is_none());
        if administrative_wait {
            return true;
        }
        if self.is_launch(decision) {
            return decision.status() == DecisionStatus::AwaitingHuman
                && self
                    .completion
                    .is_some_and(|completion| decision.updated_at() < &completion.observed_at);
        }
        self.completion
            .is_some_and(|completion| decision.created_at() < &completion.observed_at)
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
