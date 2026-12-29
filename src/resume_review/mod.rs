use std::{
    io::{self, Write as _},
    path::PathBuf,
    process::ExitCode,
};

use agent_supervisor_domain::{NonEmptyText, now_utc_timestamp};
use agent_supervisor_runtime::control;
use agent_supervisor_store::store::{DecisionId, RunMode, StateStore};
use clap::Args;

#[derive(Debug, Clone, Args)]
pub(crate) struct ResumeReviewArgs {
    #[arg(
        long,
        help = "Parked direct review (or surfaced review question) decision identifier"
    )]
    pub decision: String,

    #[arg(
        long,
        help = "Recorded operator answer or unambiguous discussion reference passed to the resumed review"
    )]
    pub answer: String,

    #[arg(long, help = "Override the supervisor state directory")]
    pub state_dir: Option<PathBuf>,

    #[arg(long, help = "Target dry-run state instead of live state")]
    pub dry_run: bool,
}

#[must_use]
pub(crate) fn run_cli(args: &ResumeReviewArgs) -> ExitCode {
    match run(args) {
        Ok(message) => {
            if let Err(err) = writeln!(io::stdout().lock(), "{message}") {
                let _ = writeln!(
                    io::stderr().lock(),
                    "resume-review: failed to write output: {err}"
                );
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(message) => {
            let _ = writeln!(io::stderr().lock(), "resume-review: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &ResumeReviewArgs) -> Result<&'static str, String> {
    let id = DecisionId::parse(&args.decision).map_err(|err| err.to_string())?;
    let answer = NonEmptyText::parse(args.answer.trim()).map_err(|err| err.to_string())?;
    let mode = if args.dry_run {
        RunMode::DryRun
    } else {
        RunMode::Live
    };
    let store = args.state_dir.as_ref().map_or_else(
        || StateStore::default_for_mode(mode).map_err(|err| err.to_string()),
        |root| Ok(StateStore::new(root, mode)),
    )?;
    let now = now_utc_timestamp().map_err(|err| err.to_string())?;
    control::continue_direct_review(&store, &id, &answer, &now).map_err(|err| err.to_string())?;
    Ok("Direct review continuation saved; verdict reconciliation remains enforced")
}
