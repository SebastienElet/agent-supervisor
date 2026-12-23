use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::fmt::Write as _;

use super::{
    Snapshot,
    action_context::{self, Target},
    tui::TopArgs,
};
use agent_supervisor_config::{WorkflowConfig, WorkflowForge};
use agent_supervisor_domain::now_utc_timestamp;
use agent_supervisor_forge::priority::{CliPriorityAdapter, github_target};
use agent_supervisor_planning::{CandidateKind, Priority, Reason, RepositoryPolicy};
use agent_supervisor_process::herdr::HerdrCliAdapter;
use agent_supervisor_runtime::{
    control, inspection,
    run::dispatch::{CommandRunnerBridge, DispatchCommand},
};
use agent_supervisor_store::store::{DecisionId, StateStore};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Pause,
    Priority,
    Start,
    Join,
    Explain,
    Arbitrate,
    Ignore,
    Relaunch,
    Force,
}

impl Action {
    pub fn key(key: KeyEvent) -> Option<Self> {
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
        let code = if code == 'p' && key.modifiers.contains(KeyModifiers::SHIFT) {
            'P'
        } else {
            code
        };
        match code {
            'p' => Some(Self::Pause),
            'P' => Some(Self::Priority),
            'n' => Some(Self::Start),
            '?' => Some(Self::Explain),
            'a' => Some(Self::Arbitrate),
            'i' => Some(Self::Ignore),
            'r' => Some(Self::Relaunch),
            'f' => Some(Self::Force),
            _ => None,
        }
    }
}

pub(super) enum Outcome {
    Message(String),
    Detail(String),
    Pass(Option<String>),
    Priority,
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
        return explain(store, args, target).map(Outcome::Detail);
    }
    if action == Action::Join {
        let bridge = CommandRunnerBridge(commands);
        let herdr = HerdrCliAdapter { commands: &bridge };
        let work_id = target
            .item
            .as_ref()
            .map(|item| item.candidate.work_id.as_str());
        return inspection::join_session(store, target.terminal_id.as_deref(), work_id, &herdr)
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
            let paused = control::is_paused(store.paths()).map_err(|error| error.to_string())?;
            control::set_paused(store.paths(), !paused).map_err(|error| error.to_string())?;
            Ok(Outcome::Message(format!("Paused: {}", !paused)))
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
        Action::Ignore | Action::Relaunch => {
            let id = target
                .decision_id
                .as_deref()
                .ok_or("Select a retained decision first")?;
            let id = DecisionId::parse(id).map_err(|error| error.to_string())?;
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

fn explain(store: &StateStore, args: &TopArgs, target: &Target) -> Result<String, String> {
    let Some(item) = target.item.as_ref() else {
        return target.detail.as_ref().map(|detail| format!("{detail}\nArbitration: Enter joins the agent; i ignores; r requests a guarded relaunch. Unknown repository identities remain read-only. Inspect ? on a queue item for the winning config rule.")).ok_or_else(|| "Select a planned item or blocked incident first".to_owned());
    };
    let mut text = format!("{}\n{}\n", item.candidate.work_id, item.explanation);
    if let Some(next_retry) = &item.next_retry_at {
        let _ = writeln!(text, "Next retry: {next_retry}");
    }
    if matches!(
        item.reason,
        Reason::NeedsTriage | Reason::Blocked | Reason::RunningDependencyConflict
    ) {
        text.push_str("Arbitration: correct missing metadata or the unique target in the source configuration; resolve dependencies in the forge. Enter joins the agent; i ignores; r requests a guarded relaunch. n never overrides this blocker.\n");
    }
    let snapshot = Snapshot::read_at(store, args.state.at.as_deref())?;
    if let Some(input) = &snapshot.planned.input {
        let rule = target
            .repository
            .as_ref()
            .and_then(|repo| input.policy.repositories.get(repo));
        let _ = writeln!(
            text,
            "Saved winning planning rule: planning.repositories[{}] = {}",
            target
                .repository
                .as_ref()
                .map_or("unresolved", |repo| repo.as_str()),
            serde_json::to_string(&rule).map_err(|error| error.to_string())?
        );
    }
    let sources = action_context::sources(args)?;
    if let (Some(dispatch), Some(repo)) = (&sources.dispatch, &target.repository) {
        let resolution = WorkflowConfig::load(&dispatch.config_dir)
            .and_then(|config| {
                config.resolve_with_origins(
                    &dispatch.context,
                    WorkflowForge::Github,
                    repo.as_str(),
                    dispatch.bot.as_deref(),
                )
            })
            .map_err(|error| error.to_string())?;
        text.push_str("Current workflow rule winners (saved planning decision shown above):\n");
        for (field, resolved) in resolution.fields {
            let _ = writeln!(text, "{field} = {} <- {}", resolved.value, resolved.winner);
        }
    } else {
        text.push_str("Workflow rule winners unavailable: no direct dispatch configuration.\n");
    }
    Ok(text)
}

#[cfg(test)]
mod tests;
