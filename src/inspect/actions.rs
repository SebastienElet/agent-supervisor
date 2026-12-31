mod explain;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::{
    Snapshot,
    action_context::{self, Target},
    tui::TopArgs,
};
use agent_supervisor_domain::{HerdrId, HerdrRuntime, NonEmptyText, now_utc_timestamp};
use agent_supervisor_forge::priority::{CliPriorityAdapter, github_target};
use agent_supervisor_planning::{CandidateKind, Priority, RepositoryPolicy};
use agent_supervisor_process::herdr::{HerdrCliAdapter, HerdrControlPort, HerdrCoreControlAdapter};
use agent_supervisor_runtime::{
    control, inspection,
    run::dispatch::{CommandRunnerBridge, DispatchCommand},
};
use agent_supervisor_store::store::{DecisionId, StateStore};

const ACTION_KEYS: &[(char, Action)] = &[
    ('p', Action::Pause),
    ('P', Action::Priority),
    ('n', Action::Start),
    ('?', Action::Explain),
    ('a', Action::Arbitrate),
    ('A', Action::AnswerReview),
    ('i', Action::Ignore),
    ('r', Action::Relaunch),
    ('f', Action::Force),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Pause,
    Priority,
    Start,
    Join,
    Explain,
    Arbitrate,
    AnswerReview,
    Ignore,
    Relaunch,
    Force,
}

impl Action {
    pub(super) fn key(key: KeyEvent) -> Option<Self> {
        if key.kind != KeyEventKind::Press
            || key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return None;
        }
        if key.code == KeyCode::Enter {
            return Some(Self::Join);
        }
        let KeyCode::Char(code) = key.code else {
            return None;
        };
        let normalized = match (code, key.modifiers.contains(KeyModifiers::SHIFT)) {
            ('p', true) => 'P',
            ('a', true) => 'A',
            _ => code,
        };
        ACTION_KEYS
            .iter()
            .find_map(|&(key_char, action)| (key_char == normalized).then_some(action))
    }
}

pub(super) enum Outcome {
    Message(String),
    Detail(String),
    Pass(Option<String>),
    Priority,
    AnswerReview,
}

fn parse_decision_id(target: &Target, missing_msg: &'static str) -> Result<DecisionId, String> {
    let raw = target.decision_id.as_deref().ok_or(missing_msg)?;
    DecisionId::parse(raw).map_err(|error| error.to_string())
}

pub(super) fn submit_review_answer(
    store: &StateStore,
    args: &TopArgs,
    target: &Target,
    raw_answer: &str,
) -> Result<String, String> {
    let sources = action_context::sources(args)?;
    if !action_context::writable(&sources.planning, target.repository.as_ref()) {
        return Err(
            "DISABLED: observe or unresolved repository; writes and launches blocked".to_owned(),
        );
    }
    let id = parse_decision_id(target, "Select a parked direct review decision first")?;
    let answer = NonEmptyText::parse(raw_answer.trim())
        .map_err(|_| "Enter a non-empty answer or discussion reference".to_owned())?;
    let now = now_utc_timestamp().map_err(|error| error.to_string())?;
    control::continue_direct_review(store, &id, &answer, &now)
        .map_err(|error| error.to_string())?;
    Ok("Direct review continuation saved; verdict reconciliation remains enforced".to_owned())
}

pub(super) fn write_priority(
    args: &TopArgs,
    target: &Target,
    priority: Priority,
    commands: &dyn DispatchCommand,
) -> Result<String, String> {
    let sources = action_context::sources(args)?;
    let candidate = target.candidate()?;
    let bridge = CommandRunnerBridge(commands);
    let writer = CliPriorityAdapter { commands: &bridge };
    inspection::write_priority(
        &sources,
        args.state.dry_run,
        candidate,
        target.repository.as_ref(),
        priority,
        &writer,
    )
}

pub(super) fn perform(
    action: Action,
    store: &StateStore,
    args: &TopArgs,
    target: &Target,
    commands: &dyn DispatchCommand,
) -> Result<Outcome, String> {
    if matches!(action, Action::Explain | Action::Arbitrate) {
        return explain::explain(store, args, target).map(Outcome::Detail);
    }
    if action == Action::Join {
        let bridge = CommandRunnerBridge(commands);
        let work_id = target
            .item
            .as_ref()
            .map(|item| item.candidate.work_id.as_str());
        let runtime = resolve_join_runtime(store, target.terminal_id.as_deref(), work_id);
        let tui_herdr = HerdrCliAdapter { commands: &bridge };
        let core_herdr = HerdrCoreControlAdapter::new(&bridge);
        let herdr: &dyn HerdrControlPort = match runtime {
            HerdrRuntime::Tui => &tui_herdr,
            HerdrRuntime::Core => &core_herdr,
        };
        return inspection::join_session(store, target.terminal_id.as_deref(), work_id, herdr)
            .map(Outcome::Message);
    }
    let snapshot = Snapshot::read_at(store, args.state.at.as_deref())?;
    let sources = action_context::sources(args)?;
    let repository = target.repository.as_ref();
    let any_managed = sources
        .planning
        .repositories
        .values()
        .any(|rule| rule.policy != RepositoryPolicy::Observe);
    if !(action_context::writable(&sources.planning, repository)
        || (repository.is_none()
            && target.is_empty()
            && matches!(action, Action::Pause | Action::Force)
            && any_managed))
    {
        return Err(
            "DISABLED: observe or unresolved repository; writes and launches blocked".to_owned(),
        );
    }
    match action {
        Action::Pause => {
            let next_paused = control::is_paused(store.paths())
                .and_then(|paused| control::set_paused(store.paths(), !paused).map(|()| !paused))
                .map_err(|error| error.to_string())?;
            Ok(Outcome::Message(format!("Paused: {next_paused}")))
        }
        Action::Priority => {
            let candidate = target.candidate()?;
            if candidate.kind != CandidateKind::LinearIssue {
                github_target(candidate)?;
            }
            if args.state.dry_run {
                return Err("DISABLED: dry-run priority writes".to_owned());
            }
            Ok(Outcome::Priority)
        }
        Action::Start => {
            let candidate = target.candidate()?;
            inspection::check_start_candidate(&snapshot.planned, &sources.planning, candidate)?;
            if sources.dispatch.is_none() {
                return Err("Start blocked: configure direct workflow dispatch first".to_owned());
            }
            Ok(Outcome::Pass(Some(candidate.work_id.clone())))
        }
        Action::Force => Ok(Outcome::Pass(None)),
        Action::AnswerReview => {
            let id = parse_decision_id(target, "Select a parked direct review decision first")?;
            control::validate_direct_review_continuation_target(store, &id)
                .map_err(|error| error.to_string())?;
            Ok(Outcome::AnswerReview)
        }
        Action::Ignore | Action::Relaunch => {
            let id = parse_decision_id(target, "Select a retained decision first")?;
            if action == Action::Ignore {
                control::ignore(store, &id)
            } else {
                let now = now_utc_timestamp().map_err(|error| error.to_string())?;
                control::relaunch(store, &id, &now)
            }
            .map_err(|error| error.to_string())?;
            Ok(Outcome::Message(
                "Control saved; leases and delivery guards remain enforced".to_owned(),
            ))
        }
        Action::Join | Action::Explain | Action::Arbitrate => {
            Err("Unsupported mutation".to_owned())
        }
    }
}

fn resolve_join_runtime(
    store: &StateStore,
    terminal_id: Option<&str>,
    work_id: Option<&str>,
) -> HerdrRuntime {
    if let Some(id) = terminal_id.and_then(|raw| HerdrId::parse(raw).ok()) {
        return id.runtime();
    }
    if let Some(work) = work_id
        && let Ok(Some(state)) = store.load_state()
        && let Some(execution) = state.planning().executions.get(work)
    {
        return execution.runtime;
    }
    if let Some(work) = work_id
        && let Ok(observations) =
            agent_supervisor_runtime::observations::Observations::load(store.paths())
        && let Some(agent) = observations
            .agents
            .iter()
            .find(|agent| agent.issue_key().is_some_and(|key| key.as_str() == work))
    {
        return agent.terminal_id().runtime();
    }
    HerdrRuntime::Tui
}

#[cfg(test)]
mod tests;
