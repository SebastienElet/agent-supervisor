use std::collections::BTreeSet;

use agent_supervisor_store::{
    control::work_key,
    planning::CompletionConfirmation,
    store::{DecisionId, DecisionRecord, DecisionStatus, MachineState},
};

pub(super) struct CompletionDecisions<'a> {
    state: &'a MachineState,
    work: &'a str,
    launch: Option<&'a DecisionRecord>,
    completion: Option<&'a CompletionConfirmation>,
}

impl<'a> CompletionDecisions<'a> {
    pub(super) fn new(
        state: &'a MachineState,
        work: &'a str,
        terminal: &str,
        completion_seq: Option<u64>,
    ) -> Result<Self, String> {
        let execution = state
            .planning()
            .executions
            .get(work)
            .filter(|execution| execution.terminal_id == terminal);
        let launch = execution
            .and_then(|execution| DecisionId::parse(&execution.decision_id).ok())
            .and_then(|id| state.find_decision(&id));
        if launch.is_some_and(|decision| {
            decision.status().is_active()
                && decision
                    .human_context()
                    .is_some_and(|context| context.question.is_some())
        }) {
            return Err("pending_human_decision".to_owned());
        }
        let completion = execution
            .and_then(|execution| execution.completion.as_ref())
            .filter(|completion| Some(completion.completion_seq) == completion_seq);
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
    ) -> Result<bool, String> {
        let mut delivered_report = false;
        for decision in self
            .state
            .decisions()
            .iter()
            .filter(|decision| blocks_cleanup(decision, keys))
        {
            let Some((completion, text)) = self.completion_and_text(decision) else {
                return Err("pending_human_decision".to_owned());
            };
            match decision.kind().as_str() {
                "agent_question"
                    if publication_verified && decision.created_at() < &completion.observed_at => {}
                crate::run::KIND_FINISHED_WITHOUT_PR
                    if decision.created_at() >= &completion.observed_at
                        && reports_merged_delivery(text) =>
                {
                    delivered_report = true;
                }
                _ => return Err("pending_human_decision".to_owned()),
            }
        }
        Ok(delivered_report)
    }

    fn completion_and_text<'b>(
        &self,
        decision: &'b DecisionRecord,
    ) -> Option<(&'a CompletionConfirmation, &'b str)> {
        let completion = self.completion?;
        let context = decision.human_context()?;
        if decision.status() != DecisionStatus::AwaitingHuman
            || context.work_id.as_str() != self.work
            || self.launch.is_some_and(|launch| {
                launch.created_at() > decision.created_at()
                    || launch.event_ids() != decision.event_ids()
            })
        {
            return None;
        }
        Some((completion, context.question.as_ref()?.as_str()))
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

fn reports_merged_delivery(text: &str) -> bool {
    if text.contains(['?', '¿', '？']) {
        return false;
    }
    let lower = text.to_lowercase().replace(['’', '‘'], "'");
    let words: Vec<_> = lower
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|word| !word.is_empty())
        .collect();
    let prose = format!(" {} ", words.join(" "));
    let contains = |phrase: &str| prose.contains(&format!(" {phrase} "));
    [
        "est entièrement livré",
        "est déjà livré",
        "est déjà entièrement livré",
        "est entièrement livrée",
        "est déjà livrée",
        "est déjà entièrement livrée",
        "est déjà implémenté",
        "est déjà implémentée",
        "is already delivered",
        "is already fully delivered",
        "is fully delivered",
        "was fully delivered",
        "is already implemented",
        "was already implemented",
    ]
    .into_iter()
    .any(contains)
        && (contains("validation post fusion")
            || words.iter().any(|word| {
                matches!(
                    *word,
                    "merged" | "fusionné" | "fusionnée" | "fusionnés" | "fusionnées"
                )
            }))
        && ["pr", "prs", "pull request", "pull requests"]
            .into_iter()
            .any(contains)
        && ![
            "décider",
            "trancher",
            "arbitrer",
            "choisir",
            "confirmer",
            "veuillez",
            "pouvez vous",
            "voulez vous",
            "précisez",
            "indiquez",
            "feu vert",
            "j'ai besoin de",
            "confirmez",
            "validez",
            "merci de",
            "votre accord",
            "votre décision",
            "votre validation",
            "j'attends",
            "à valider",
            "décision requise",
            "decide",
            "choose",
            "confirm",
            "approve",
            "advise",
            "clarify",
            "please",
            "let me know",
            "your call",
            "your decision",
            "your approval",
            "your confirmation",
            "can you",
            "could you",
            "would you",
            "awaiting approval",
            "waiting for",
            "needs approval",
            "decision required",
            "unmerged",
            "not merged",
            "not yet merged",
            "hasn't been merged",
            "has not been merged",
            "pas fusionné",
            "pas fusionnée",
            "pas encore fusionné",
            "pas encore fusionnée",
            "n'a pas été fusionné",
            "n'a pas été fusionnée",
            "unpublished work",
            "travail non livré",
        ]
        .into_iter()
        .any(contains)
}
