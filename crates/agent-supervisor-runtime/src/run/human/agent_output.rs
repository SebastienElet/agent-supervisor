mod redact;

use std::collections::BTreeMap;

use agent_supervisor_domain::{AgentStatus, EventId, NonEmptyText};
use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_store::{
    planning::Execution,
    store::{DecisionId, DecisionRecord, DecisionStatus, MachineState},
};

use crate::run::{HerdrSource, KIND_FINISHED_WITHOUT_PR, PassInputs, RunError};

pub(in crate::run) fn backfill_questions(
    state: &mut MachineState,
    inputs: &PassInputs,
    herdr: &dyn HerdrSource,
) -> Result<(), RunError> {
    let mut messages = BTreeMap::new();
    let mut updates = Vec::new();
    for decision in state.decisions() {
        if !decision.is_operator_notification()
            || decision.kind().as_str() == super::REVIEW_REQUESTED
            || !matches!(
                decision.status(),
                DecisionStatus::Pending | DecisionStatus::Sent | DecisionStatus::AwaitingHuman
            )
        {
            continue;
        }
        let Some(context) = decision
            .human_context()
            .filter(|context| context.question.is_none())
        else {
            continue;
        };
        let Some(agent) = linked_agent(state, &inputs.herdr_snapshot, decision) else {
            continue;
        };
        let Some(kind) = agent
            .agent()
            .and_then(|kind| AgentKind::from_name(kind.as_str()))
        else {
            continue;
        };
        let cached = state
            .planning()
            .executions
            .values()
            .find(|exec| exec.terminal_id == agent.terminal_id().as_str())
            .and_then(|exec| DecisionId::parse(&exec.decision_id).ok())
            .and_then(|id| state.find_decision(&id))
            .and_then(DecisionRecord::human_context)
            .and_then(|context| context.question.clone());
        let question = messages.entry(agent.pane_id()).or_insert_with(|| {
            if cached.is_some() {
                return cached;
            }
            let output = herdr.read_recent_agent_output(agent)?;
            extract_message(kind, &output).filter(|question| asks_for_input(question.as_str()))
        });
        if let Some(question) = question.as_ref().filter(|question| {
            !super::is_known_prerequisite_wait_question(
                state,
                context.work_id.as_str(),
                question.as_str(),
            )
        }) {
            let mut context = context.clone();
            context.question = Some(question.clone());
            updates.push((decision.id().clone(), context));
        }
    }
    for (id, context) in updates {
        state
            .set_decision_human_context(&id, context)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(in crate::run) fn linked_agent<'a>(
    state: &MachineState,
    snapshot: &'a agent_supervisor_process::herdr::HerdrSnapshot,
    decision: &DecisionRecord,
) -> Option<&'a AgentSnapshot> {
    let matches = |agent: &&AgentSnapshot| {
        matches!(
            agent.status(),
            AgentStatus::Idle | AgentStatus::Done | AgentStatus::Blocked
        ) && !snapshot.is_workspace_unresolved(agent.workspace_id())
    };
    let mut anchors = decision.event_ids().iter().filter_map(|event| match event {
        EventId::Herdr {
            terminal_id,
            state_change_seq,
            ..
        } => Some((terminal_id, *state_change_seq)),
        EventId::PullRequestHead { .. }
        | EventId::CiRun { .. }
        | EventId::Review { .. }
        | EventId::Comment { .. }
        | EventId::Task { .. }
        | EventId::Ticket { .. }
        | EventId::TicketComment { .. } => None,
    });
    let agents = snapshot.agents().iter().filter(matches);
    if let Some((terminal, sequence)) = anchors.next() {
        if anchors.any(|anchor| anchor != (terminal, sequence)) {
            return None;
        }
        return agents
            .into_iter()
            .find(|agent| agent.terminal_id() == terminal && agent.state_change_seq() == sequence);
    }
    let mut bindings = state
        .planning()
        .executions
        .values()
        .filter(|execution| matches_execution(state, execution, decision));
    let execution = bindings.next()?;
    if bindings.next().is_some() {
        return None;
    }
    agents.into_iter().find(|agent| {
        agent.terminal_id().as_str() == execution.terminal_id
            && (decision.kind().as_str() != KIND_FINISHED_WITHOUT_PR
                || matches!(agent.status(), AgentStatus::Idle | AgentStatus::Done)
                    && execution.completion.as_ref().is_some_and(|completion| {
                        Some(completion.completion_seq) == agent.completion_seq()
                    }))
    })
}

fn matches_execution(
    state: &MachineState,
    execution: &Execution,
    decision: &DecisionRecord,
) -> bool {
    if !execution.submitted || !execution.verified {
        return false;
    }
    let origin = DecisionId::parse(&execution.decision_id)
        .ok()
        .and_then(|id| state.find_decision(&id));
    origin.is_some_and(|origin| {
        origin.created_at() <= decision.created_at()
            && origin.event_ids() == decision.event_ids()
            && (decision.kind().as_str() != KIND_FINISHED_WITHOUT_PR
                || execution.completion.as_ref().is_some_and(|completion| {
                    completion.confirmed && &completion.observed_at <= decision.created_at()
                }))
    })
}

pub(in crate::run) fn observe_questions(
    state: &mut MachineState,
    inputs: &PassInputs,
    herdr: &dyn HerdrSource,
) -> Result<(), RunError> {
    let questions: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter_map(|(work, execution)| {
            if !execution.verified || !execution.submitted {
                return None;
            }
            let id = DecisionId::parse(&execution.decision_id).ok()?;
            if state
                .find_decision(&id)?
                .human_context()
                .is_some_and(|context| context.question.is_some())
            {
                return None;
            }
            let agent = inputs.herdr_snapshot.agents().iter().find(|agent| {
                agent.terminal_id().as_str() == execution.terminal_id
                    && !inputs
                        .herdr_snapshot
                        .is_workspace_unresolved(agent.workspace_id())
                    && (agent.status() == AgentStatus::Blocked
                        || matches!(agent.status(), AgentStatus::Idle | AgentStatus::Done)
                            && agent.completion_seq() > execution.before_completion)
            })?;
            let kind = AgentKind::from_name(agent.agent()?.as_str())?;
            let question = extract_message(kind, &herdr.read_recent_agent_output(agent)?)?;
            (asks_for_input(question.as_str())
                && !super::is_known_prerequisite_wait_question(state, work, question.as_str()))
            .then_some((id, question))
        })
        .collect();
    for (id, question) in questions {
        state
            .record_agent_question(&id, question)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(in crate::run) fn can_resume_stopped_agent(
    state: &MachineState,
    snapshot: &agent_supervisor_process::herdr::HerdrSnapshot,
    source: &dyn HerdrSource,
    candidate: &agent_supervisor_planning::Candidate,
) -> bool {
    if !candidate.issue || candidate.resume_authorized {
        return true;
    }
    let execution = state.planning().executions.get(&candidate.work_id);
    let Some(agent) = snapshot.agents().iter().find(|agent| {
        execution.is_some_and(|execution| agent.terminal_id().as_str() == execution.terminal_id)
            || agent
                .issue_key()
                .is_some_and(|key| key.as_str() == candidate.work_id)
                && (agent.completion_seq().is_some() || agent.status() == AgentStatus::Blocked)
    }) else {
        return true;
    };
    let resolved_blockers: Vec<String> = if candidate.dependencies.is_empty()
        || candidate
            .dependencies
            .iter()
            .any(|dep| dep.resolution != agent_supervisor_domain::DependencyResolution::Completed)
    {
        Vec::new()
    } else {
        candidate
            .dependencies
            .iter()
            .map(|dep| dep.key.clone())
            .collect()
    };
    matches!(agent.status(), AgentStatus::Idle | AgentStatus::Done)
        && agent
            .agent()
            .and_then(|kind| AgentKind::from_name(kind.as_str()))
            .and_then(|kind| extract_message(kind, &source.read_recent_agent_output(agent)?))
            .is_some_and(|message| {
                !asks_for_input(message.as_str())
                    || super::is_prerequisite_wait_question(message.as_str(), &resolved_blockers)
            })
}

fn asks_for_input(message: &str) -> bool {
    message.trim_end().ends_with(['?', '¿', '？'])
        || [
            "waiting for your",
            "need your input",
            "let me know",
            "please confirm",
            "j'attends votre",
            "j’ai besoin de votre",
            "pouvez-vous",
            "merci de confirmer",
        ]
        .iter()
        .any(|phrase| message.to_lowercase().contains(phrase))
}

pub fn redact_question(question: &str) -> String {
    redact::message(&question.lines().collect::<Vec<_>>())
}

#[derive(Clone, Copy)]
enum AgentKind {
    Codex,
    Claude,
}

impl AgentKind {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "codex" => Some(Self::Codex),
            "claude" | "claude-code" => Some(Self::Claude),
            _ => None,
        }
    }

    const fn marker(self) -> char {
        match self {
            Self::Codex => '•',
            Self::Claude => '⏺',
        }
    }
}

fn extract_message(kind: AgentKind, output: &str) -> Option<NonEmptyText> {
    if output.chars().any(|c| {
        (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
    }) {
        return None;
    }
    let mut message = Vec::new();
    let mut collecting = false;
    for row in output.lines() {
        let line = row.trim();
        if matches!(kind, AgentKind::Claude) && row.starts_with("  ") && line.starts_with(is_frame)
        {
            continue;
        }
        if let Some(start) = line
            .strip_prefix(kind.marker())
            .filter(|rest| rest.starts_with(char::is_whitespace))
        {
            message.clear();
            let start = start.trim();
            collecting = !tool_activity(start) && !interface_line(start);
            if collecting {
                message.push(start);
            }
        } else if interface_line(line) {
            collecting = false;
        } else if collecting && !line.is_empty() {
            message.push(line);
        }
    }
    let safe = redact::message(&message);
    if safe.split_whitespace().all(|word| {
        matches!(word, "[redacted]" | "[redacted]?") || !word.chars().any(char::is_alphabetic)
    }) {
        return None;
    }
    NonEmptyText::parse(safe.trim()).ok()
}

fn interface_line(line: &str) -> bool {
    line.starts_with(is_frame)
        || line.starts_with(['›', '❯', '>', '✻', '✽', '✦', '⏎', '⊷', '⎿'])
        || line.contains("context left")
        || line.starts_with("Tip: ")
        || line.starts_with("Shortcuts:")
        || [
            "Context:",
            "? for shortcuts",
            "⏵",
            "$ ",
            "ctrl+",
            "esc to interrupt",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
}

const fn is_frame(c: char) -> bool {
    matches!(c, '\u{2500}'..='\u{257f}')
}

fn tool_activity(line: &str) -> bool {
    [
        "Ran ",
        "Explored ",
        "Searched ",
        "Called ",
        "Working (",
        "Thinking (",
        "Reading ",
        "Edited ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
        || line.split_once('(').is_some_and(|(name, _)| {
            matches!(
                name,
                "Bash"
                    | "Read"
                    | "Edit"
                    | "Write"
                    | "Grep"
                    | "Glob"
                    | "Agent"
                    | "WebFetch"
                    | "WebSearch"
            ) || name.starts_with("mcp__")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_a_claude_question_after_rendered_table_rows() {
        let output = concat!(
            "⏺ I compared the choices.\n",
            "  ┌────────┐\n",
            "  │ Option │\n",
            "  ├────────┤\n",
            "  │ A      │\n",
            "  └────────┘\n",
            "  Which option should I use?\n",
            "✻ Finished\n",
            "──────────\n",
            "❯ Suggested prompt\n",
        );
        assert_eq!(
            extract_message(AgentKind::Claude, output)
                .as_ref()
                .map(NonEmptyText::as_str),
            Some("I compared the choices. Which option should I use?")
        );
    }

    #[test]
    fn extracts_the_last_agent_message_without_interface_or_credentials() {
        let output = concat!(
            "› Initial user prompt\n",
            "• An earlier answer.\n",
            "• Ran example-tool\n",
            "  command output\n",
            "• The next step is ready.\n",
            "  Authorization: Bearer generic-example-value\n",
            "  Password = \"example password\"\n",
            "  apiKey: smallvalue\n",
            "  -----BEGIN PRIVATE KEY-----\n",
            "  mockmaterial\n",
            "  -----END PRIVATE KEY-----\n",
            "  Should I use https://example.invalid/path?q=example or keep the current option?\n",
            "╭───────────────────╮\n",
            "› Suggested prompt\n",
            "context left: 80%\n",
        );
        assert_eq!(
            extract_message(AgentKind::Codex, output)
                .as_ref()
                .map(NonEmptyText::as_str),
            Some(
                "The next step is ready. [redacted] [redacted] [redacted] [redacted] Should I use [redacted] or keep the current option?"
            )
        );
    }

    #[test]
    fn preserves_the_full_claude_response_after_redaction() {
        let text = format!(
            "⏺ {}\nAccess token: generic-example-value\nWhich environment should I use?\n✻ Finished in 2s",
            "réponse ".repeat(300)
        );
        let message = extract_message(AgentKind::Claude, &text);
        let value = message.as_ref().map_or("", NonEmptyText::as_str);
        assert!(value.ends_with("Which environment should I use?"));
        assert!(!value.contains("generic-example-value"));
        assert!(value.starts_with(&"réponse ".repeat(300)));
    }

    #[test]
    fn rejects_output_without_an_identifiable_agent_response() {
        for text in [
            "› Input only\n──\ncontext left: 50%",
            "• Earlier answer\n• Ran example-tool\ncommand output",
            "• Password = generic-example-value",
            "• Invalid \u{1b}[0m response",
        ] {
            assert_eq!(extract_message(AgentKind::Codex, text), None, "{text}");
        }
    }

    #[test]
    fn masks_tokens_in_prose_and_schemeless_urls() {
        let text = "• Should I rotate ghp_demo for [example](/protected/example)?";
        assert_eq!(
            extract_message(AgentKind::Codex, text)
                .as_ref()
                .map(NonEmptyText::as_str),
            Some("Should I rotate [redacted] for [redacted]?")
        );
    }
}
