use std::{
    io::{self, Read as _, Write as _},
    path::PathBuf,
    process::ExitCode,
};

use agent_supervisor_domain::{
    CommitSha, Forge, HerdrId, NonEmptyText, PullRequestKey, PullRequestNumber, RepositoryId,
    now_utc_timestamp,
};
use agent_supervisor_store::{
    cleanup::CleanupRevisionResolutionKind,
    store::{DecisionId, DirectReviewDispositionInput, RunLockAcquisition, RunMode, StateStore},
};
use clap::{Args, Subcommand, ValueEnum};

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
    #[command(about = "Record an explicit stop for a bound direct review session")]
    StopReview(StopReviewArgs),
    #[command(
        about = "Record an explicit operator disposition for local follow-up commit(s) on a finished review checkout"
    )]
    DisposeReviewFollowup(DisposeReviewFollowupArgs),
    #[command(about = "Resolve a legacy cleanup_revision_ambiguous decision as rerun or delivered")]
    ResolveCleanupAmbiguity(ResolveCleanupAmbiguityArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum CleanupAmbiguityChoice {
    Rerun,
    Delivered,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ResolveCleanupAmbiguityArgs {
    #[arg(long)]
    pub decision: String,

    #[arg(
        long,
        value_enum,
        help = "Operator resolution for the ambiguous legacy cleanup (`rerun` or `delivered`)"
    )]
    pub resolution: CleanupAmbiguityChoice,

    #[arg(long)]
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct DecisionEventArgs {
    #[arg(long)]
    pub decision: String,

    #[arg(long)]
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct StopReviewArgs {
    #[arg(long)]
    pub decision: String,

    #[arg(
        long,
        help = "Verify the bound Herdr terminal identifier for the stopped session"
    )]
    pub terminal: Option<String>,

    #[arg(long)]
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct DisposeReviewFollowupArgs {
    #[arg(long)]
    pub decision: String,

    #[arg(
        long,
        help = "Exact 40-character commit SHA currently checked out in the finished review worktree"
    )]
    pub head: String,

    #[arg(
        long,
        help = "Verify the bound Herdr terminal identifier for the review session"
    )]
    pub terminal: Option<String>,

    #[arg(
        long,
        help = "Optional separate pull request key (forge:owner/repo#number) that delivered the follow-up"
    )]
    pub delivered_pr: Option<String>,

    #[arg(
        long,
        help = "Optional operator note explaining why the local follow-up commit(s) may be closed over"
    )]
    pub reason: Option<String>,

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
        EventsCommand::StopReview(stop) => record_review_stop(stop),
        EventsCommand::DisposeReviewFollowup(dispose) => record_review_disposition(dispose),
        EventsCommand::ResolveCleanupAmbiguity(resolve) => {
            record_cleanup_ambiguity_resolution(resolve)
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

fn record_cleanup_ambiguity_resolution(
    args: &ResolveCleanupAmbiguityArgs,
) -> Result<String, String> {
    let (resolution, outcome) = match args.resolution {
        CleanupAmbiguityChoice::Rerun => (
            CleanupRevisionResolutionKind::Rerun,
            "Cleanup revision ambiguity resolved: rerun",
        ),
        CleanupAmbiguityChoice::Delivered => (
            CleanupRevisionResolutionKind::Delivered,
            "Cleanup revision ambiguity resolved: delivered",
        ),
    };
    let decision_args = DecisionEventArgs {
        decision: args.decision.clone(),
        state_dir: args.state_dir.clone(),
    };
    update_state(&decision_args, outcome, |state, id| {
        let at = now_utc_timestamp().map_err(|err| err.to_string())?;
        state
            .resolve_cleanup_revision_ambiguity(id, resolution, at)
            .map_err(|err| err.to_string())
    })
}

fn record_review_stop(args: &StopReviewArgs) -> Result<String, String> {
    let terminal = args
        .terminal
        .as_deref()
        .map(HerdrId::parse)
        .transpose()
        .map_err(|err| err.to_string())?;
    let decision_args = DecisionEventArgs {
        decision: args.decision.clone(),
        state_dir: args.state_dir.clone(),
    };
    update_state(
        &decision_args,
        "Direct review stop recorded",
        |state, id| {
            let at = now_utc_timestamp().map_err(|err| err.to_string())?;
            state
                .record_direct_review_stop(id, terminal.as_ref(), at)
                .map_err(|err| err.to_string())
        },
    )
}

fn record_review_disposition(args: &DisposeReviewFollowupArgs) -> Result<String, String> {
    let terminal_id = args
        .terminal
        .as_deref()
        .map(HerdrId::parse)
        .transpose()
        .map_err(|err| err.to_string())?;
    let checkout_head = CommitSha::parse(args.head.trim()).map_err(|err| err.to_string())?;
    let delivered_pr = args
        .delivered_pr
        .as_deref()
        .map(parse_pull_request_key)
        .transpose()?;
    let reason = args
        .reason
        .as_deref()
        .map(|raw| NonEmptyText::parse(raw.trim()))
        .transpose()
        .map_err(|err| err.to_string())?;
    let decision_args = DecisionEventArgs {
        decision: args.decision.clone(),
        state_dir: args.state_dir.clone(),
    };
    update_state(
        &decision_args,
        "Direct review follow-up disposition recorded",
        |state, id| {
            let disposed_at = now_utc_timestamp().map_err(|err| err.to_string())?;
            state
                .record_direct_review_disposition(DirectReviewDispositionInput {
                    decision_id: id.clone(),
                    terminal_id,
                    checkout_head,
                    delivered_pr,
                    reason,
                    disposed_at,
                })
                .map_err(|err| err.to_string())
        },
    )
}

fn parse_pull_request_key(raw: &str) -> Result<PullRequestKey, String> {
    let trimmed = raw.trim();
    let (forge_raw, rest) = trimmed.split_once(':').ok_or_else(|| {
        "delivered_pr must have the form <forge>:<owner/repo>#<number>".to_owned()
    })?;
    let (repo_raw, num_raw) = rest.rsplit_once('#').ok_or_else(|| {
        "delivered_pr must have the form <forge>:<owner/repo>#<number>".to_owned()
    })?;
    let forge = forge_raw.parse::<Forge>().map_err(|err| err.to_string())?;
    let repository = RepositoryId::parse(repo_raw).map_err(|err| err.to_string())?;
    let number = num_raw
        .parse::<u64>()
        .ok()
        .and_then(|n| PullRequestNumber::new(n).ok())
        .ok_or_else(|| "delivered_pr number must be a positive integer".to_owned())?;
    Ok(PullRequestKey::new(forge, repository, number))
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
