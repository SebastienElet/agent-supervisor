use std::{
    env,
    fs::File,
    io::{self, Read as _, Write as _},
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::ExitCode,
};

use agent_supervisor_domain::{
    HerdrId, MAX_SESSION_EVENT_BYTES, NativeEventId, NonEmptyText, SessionEventRecord, SessionId,
    Timestamp, now_utc_timestamp,
};
use agent_supervisor_store::{
    session_events::{
        ClaudeHookContext, HookParseOutcome, MAX_HOOK_INPUT_BYTES, SpoolWriteOutcome,
        parse_claude_hook_bytes, parse_local_record_bytes, write_record,
    },
    store::{DecisionId, RunLockAcquisition, RunMode, StateStore},
};
use clap::{Args, Subcommand, ValueEnum};
use serde::Serialize;

#[derive(Debug, Clone, Args)]
pub struct EventsArgs {
    #[command(subcommand)]
    pub command: EventsCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum EventsCommand {
    #[command(about = "Ingest and redact a native session event into the local spool")]
    Ingest(IngestEventArgs),
    #[command(about = "Record a concrete question for the active workflow from stdin")]
    Question(DecisionEventArgs),
    #[command(about = "Reserve one read-write quota slot for a Linear ticket status update")]
    ReserveLinearUpdate(DecisionEventArgs),
}

#[derive(Debug, Clone, Args)]
pub struct DecisionEventArgs {
    #[arg(long)]
    pub decision: String,

    #[arg(long)]
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EventInputSource {
    ClaudeHook,
    Record,
}

#[derive(Debug, Clone, Args)]
pub struct IngestEventArgs {
    #[arg(long, value_enum, default_value_t = EventInputSource::ClaudeHook)]
    pub source: EventInputSource,

    #[arg(long, value_name = "PATH", help = "Override the state root directory")]
    pub state_dir: Option<PathBuf>,

    #[arg(
        long,
        help = "Read, redact and validate without creating or writing local files"
    )]
    pub dry_run: bool,

    #[arg(long, help = "Emit the redacted ingestion outcome as JSON")]
    pub json: bool,

    #[arg(
        long,
        value_name = "PATH",
        help = "Read event JSON from PATH instead of stdin"
    )]
    pub input: Option<PathBuf>,

    #[arg(long, value_name = "ID", help = "Explicit native event identifier")]
    pub event_id: Option<String>,

    #[arg(long, value_name = "ID", help = "Explicit session identifier")]
    pub session: Option<String>,

    #[arg(
        long,
        value_name = "ID",
        help = "Optional Herdr terminal identifier (defaults to HERDR_TERMINAL_ID if set)"
    )]
    pub terminal_id: Option<String>,

    #[arg(
        long,
        value_name = "N",
        help = "Positive attempt counter (defaults to AGENT_SUPERVISOR_ATTEMPT or 1)"
    )]
    pub attempt: Option<NonZeroU32>,

    #[arg(
        long,
        value_name = "TIMESTAMP",
        help = "Explicit UTC RFC 3339 timestamp for deterministic ingestion"
    )]
    pub at: Option<String>,
}

#[derive(Debug, Serialize)]
struct IngestReport {
    status: &'static str,
    dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    record: Option<SessionEventRecord>,
}

#[must_use]
pub fn run_cli(args: &EventsArgs) -> ExitCode {
    let result = match &args.command {
        EventsCommand::Ingest(ingest) => execute_ingest(ingest),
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
    let raw = read_bounded_input(None, 1024)?;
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

fn execute_ingest(args: &IngestEventArgs) -> Result<String, String> {
    let max_bytes = match args.source {
        EventInputSource::ClaudeHook => MAX_HOOK_INPUT_BYTES,
        EventInputSource::Record => MAX_SESSION_EVENT_BYTES,
    };
    let raw = read_bounded_input(args.input.as_deref(), max_bytes)?;

    let outcome = match args.source {
        EventInputSource::ClaudeHook => {
            let ctx = build_hook_context(args)?;
            parse_claude_hook_bytes(&raw, &ctx).map_err(|err| err.to_string())?
        }
        EventInputSource::Record => {
            let record = parse_local_record_bytes(&raw).map_err(|err| err.to_string())?;
            HookParseOutcome::Record(record)
        }
    };

    let report = match outcome {
        HookParseOutcome::Ignored { reason } => IngestReport {
            status: "ignored",
            dry_run: args.dry_run,
            reason: Some(reason),
            record: None,
        },
        HookParseOutcome::Record(record) => {
            if args.dry_run {
                IngestReport {
                    status: "dry_run",
                    dry_run: true,
                    reason: None,
                    record: Some(record),
                }
            } else {
                let store = resolve_store(args.state_dir.as_deref())?;
                let status =
                    match write_record(store.paths(), &record).map_err(|err| err.to_string())? {
                        SpoolWriteOutcome::Written(_) => "written",
                        SpoolWriteOutcome::Duplicate(_) => "duplicate",
                    };
                IngestReport {
                    status,
                    dry_run: false,
                    reason: None,
                    record: Some(record),
                }
            }
        }
    };

    if args.json {
        serde_json::to_string(&report)
            .map_err(|_| "failed to serialize ingestion report".to_owned())
    } else {
        Ok(format_human(&report))
    }
}

fn build_hook_context(args: &IngestEventArgs) -> Result<ClaudeHookContext, String> {
    let event_id = args
        .event_id
        .as_deref()
        .map(NativeEventId::parse)
        .transpose()
        .map_err(|_| "invalid `--event-id` value".to_owned())?;
    let session = args
        .session
        .as_deref()
        .map(SessionId::parse)
        .transpose()
        .map_err(|_| "invalid `--session` value".to_owned())?;
    let terminal_id = if let Some(raw) = &args.terminal_id {
        Some(HerdrId::parse(raw).map_err(|_| "invalid `--terminal-id` value".to_owned())?)
    } else {
        env::var("HERDR_TERMINAL_ID")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .and_then(|value| HerdrId::parse(value).ok())
    };
    let attempt = if let Some(attempt) = args.attempt {
        attempt
    } else if let Ok(raw) = env::var("AGENT_SUPERVISOR_ATTEMPT")
        && !raw.trim().is_empty()
    {
        raw.trim()
            .parse::<NonZeroU32>()
            .map_err(|_| "invalid `AGENT_SUPERVISOR_ATTEMPT` value".to_owned())?
    } else {
        NonZeroU32::MIN
    };
    let now = match &args.at {
        Some(raw) => Timestamp::parse(raw).map_err(|_| "invalid `--at` timestamp".to_owned())?,
        None => now_utc_timestamp().map_err(|_| "failed to read system UTC clock".to_owned())?,
    };
    Ok(ClaudeHookContext {
        event_id,
        session,
        terminal_id,
        attempt,
        now,
    })
}

fn resolve_store(state_dir: Option<&Path>) -> Result<StateStore, String> {
    state_dir.map_or_else(
        || StateStore::default_for_mode(RunMode::Live).map_err(|err| err.to_string()),
        |root| Ok(StateStore::new(root, RunMode::Live)),
    )
}

fn read_bounded_input(path: Option<&Path>, max_bytes: usize) -> Result<Vec<u8>, String> {
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut buffer = Vec::new();
    match path {
        Some(input_path) => {
            let meta = std::fs::symlink_metadata(input_path)
                .map_err(|_| "cannot inspect input file".to_owned())?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err("input path must be a regular file".to_owned());
            }
            let file = File::open(input_path).map_err(|_| "cannot open input file".to_owned())?;
            file.take(limit)
                .read_to_end(&mut buffer)
                .map_err(|_| "failed to read input file".to_owned())?;
        }
        None => {
            io::stdin()
                .take(limit)
                .read_to_end(&mut buffer)
                .map_err(|_| "failed to read stdin".to_owned())?;
        }
    }
    if buffer.len() > max_bytes {
        return Err(format!("input payload exceeds {max_bytes}-byte bound"));
    }
    Ok(buffer)
}

fn format_human(report: &IngestReport) -> String {
    report.record.as_ref().map_or_else(
        || {
            format!(
                "events ingest [{}]: {}",
                report.status,
                report.reason.unwrap_or("no record")
            )
        },
        |record| {
            format!(
                "events ingest [{}]: event_id={} session={} attempt={} kind={} error_class={}",
                report.status,
                record.event_id(),
                record.session(),
                record.attempt(),
                record.kind(),
                record.error_class()
            )
        },
    )
}
