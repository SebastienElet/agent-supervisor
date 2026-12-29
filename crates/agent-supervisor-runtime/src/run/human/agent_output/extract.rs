use agent_supervisor_domain::{AgentStatus, DependencyResolution, NonEmptyText};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::store::MachineState;

use crate::run::HerdrSource;

use super::redact;

pub(in crate::run) fn can_resume_stopped_agent(
    state: &MachineState,
    snapshot: &HerdrSnapshot,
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
    let all_deps_completed = !candidate.dependencies.is_empty()
        && candidate
            .dependencies
            .iter()
            .all(|dep| dep.resolution == DependencyResolution::Completed);
    let resolved_blockers: Vec<String> = if all_deps_completed {
        candidate
            .dependencies
            .iter()
            .map(|dep| dep.key.clone())
            .collect()
    } else {
        Vec::new()
    };
    matches!(agent.status(), AgentStatus::Idle | AgentStatus::Done)
        && agent
            .agent()
            .and_then(|kind| AgentKind::from_name(kind.as_str()))
            .and_then(|kind| extract_message(kind, &source.read_recent_agent_output(agent)?))
            .is_some_and(|message| {
                !asks_for_input(message.as_str())
                    || super::super::is_prerequisite_wait_question(
                        message.as_str(),
                        &resolved_blockers,
                    )
            })
}

pub(super) fn asks_for_input(message: &str) -> bool {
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

pub(crate) fn redact_question(question: &str) -> String {
    redact::message(&question.lines().collect::<Vec<_>>())
}

#[derive(Clone, Copy)]
pub(super) enum AgentKind {
    Codex,
    Claude,
}

impl AgentKind {
    pub(super) fn from_name(name: &str) -> Option<Self> {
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

pub(super) fn extract_message(kind: AgentKind, output: &str) -> Option<NonEmptyText> {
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
