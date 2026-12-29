use std::{
    io::{self, Read as _, Write as _},
    path::PathBuf,
    process::ExitCode,
};

use agent_supervisor_domain::{NonEmptyText, now_utc_timestamp};
use agent_supervisor_store::store::{DecisionId, RunLockAcquisition, RunMode, StateStore};
use clap::{Args, Subcommand};

#[derive(Debug, Clone, Args)]
pub(crate) struct EventsArgs {
    #[command(subcommand)]
    pub command: EventsCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum EventsCommand {
    #[command(about = "Record a concrete question for the active workflow from stdin")]
    Question(DecisionEventArgs),
    #[command(about = "Reserve one read-write quota slot for a Linear ticket status update")]
    ReserveLinearUpdate(DecisionEventArgs),
}

#[derive(Debug, Clone, Args)]
pub(crate) struct DecisionEventArgs {
    #[arg(long)]
    pub decision: String,

    #[arg(long)]
    pub state_dir: Option<PathBuf>,
}

#[must_use]
pub(crate) fn run_cli(args: &EventsArgs) -> ExitCode {
    let result = match &args.command {
        EventsCommand::Question(question) => record_question(question),
        EventsCommand::ReserveLinearUpdate(update) => {
            update_state(update, "Linear update slot reserved", |state, id| {
                let at = now_utc_timestamp().map_err(|err| err.to_string())?;
                state
                    .reserve_linear_status_update(id, at)
                    .map_err(|err| err.to_string())
            })
        }
    };
    match result {
        Ok(output) => {
            if let Err(err) = writeln!(io::stdout().lock(), "{output}") {
                let _ = writeln!(io::stderr().lock(), "events: failed to write output: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(message) => {
            let _ = writeln!(io::stderr().lock(), "events: {message}");
            ExitCode::FAILURE
        }
    }
}

fn record_question(args: &DecisionEventArgs) -> Result<String, String> {
    let raw = read_bounded_stdin(1024)?;
    let raw = std::str::from_utf8(&raw).map_err(|_| "question must be UTF-8".to_owned())?;
    let question = NonEmptyText::parse(raw.trim()).map_err(|err| err.to_string())?;
    update_state(args, "Question recorded", |state, id| {
        state
            .record_agent_question(id, question)
            .map_err(|err| err.to_string())
    })
}

fn update_state(
    args: &DecisionEventArgs,
    outcome: &str,
    update: impl FnOnce(
        &mut agent_supervisor_store::store::MachineState,
        &DecisionId,
    ) -> Result<(), String>,
) -> Result<String, String> {
    let id = DecisionId::parse(&args.decision).map_err(|err| err.to_string())?;
    let store = args.state_dir.as_ref().map_or_else(
        || StateStore::default_for_mode(RunMode::Live).map_err(|err| err.to_string()),
        |root| Ok(StateStore::new(root, RunMode::Live)),
    )?;
    let RunLockAcquisition::Acquired(lock) = store
        .try_acquire_run_lock()
        .map_err(|err| err.to_string())?
    else {
        return Err("supervisor state is busy; retry the local operation".to_owned());
    };
    let mut state = lock
        .load_state()
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "supervisor state is unavailable".to_owned())?;
    update(&mut state, &id)?;
    lock.save_state(&state).map_err(|err| err.to_string())?;
    Ok(outcome.to_owned())
}

fn read_bounded_stdin(max_bytes: usize) -> Result<Vec<u8>, String> {
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut buffer = Vec::new();
    io::stdin()
        .take(limit)
        .read_to_end(&mut buffer)
        .map_err(|_| "failed to read stdin".to_owned())?;
    if buffer.len() > max_bytes {
        return Err(format!("input payload exceeds {max_bytes}-byte bound"));
    }
    Ok(buffer)
}
