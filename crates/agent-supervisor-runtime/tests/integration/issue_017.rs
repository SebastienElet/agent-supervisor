use std::{
    env,
    error::Error,
    fs,
    io::{self, Write},
    path::PathBuf,
};

use agent_supervisor_domain::AdapterResult;
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, RunError, RunReport, WakeupBatch, WakeupDispatcher, WakeupOutcome,
};
use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};

use crate::{
    runtime_support::{
        adapter::{StaticAdapter, github_adapter},
        codexbar::StubCodexbar,
        fixtures::{PrBuilder, comment},
        herdr::StaticHerdr,
        ts,
    },
    scheduling::run_pass,
};

mod helper;
mod recovery;

const ROOT_ENV: &str = "AGENT_SUPERVISOR_ISSUE_017_ROOT";
const PHASE_ENV: &str = "AGENT_SUPERVISOR_ISSUE_017_PHASE";
const INITIAL_AT: &str = "2026-12-15T14:00:00Z";
const PENDING_AT: &str = "2026-12-15T14:01:00Z";
const INTERRUPTED_AT: &str = "2026-12-15T14:02:00Z";
const RESTART_AT: &str = "2026-12-15T14:04:00Z";
const BEFORE: &[&str] = &["IC_prior"];
const INTERRUPTED: &[&str] = &["IC_prior", "IC_new_1", "IC_new_2"];
const RESTARTED: &[&str] = &["IC_prior", "IC_new_1", "IC_new_2", "IC_downtime"];

fn snapshot(at: &str, comment_ids: &[&str]) -> Result<AdapterResult, Box<dyn Error>> {
    let timestamp = ts(at)?;
    let pending_at = ts(PENDING_AT)?;
    let mut builder = PrBuilder::open(17, 'a', timestamp.clone())
        .title("Restart fixture")
        .author("author");
    for id in comment_ids {
        builder = builder.comment(comment(id, "reviewer", &pending_at)?);
    }
    github_adapter(&timestamp, vec![builder.build()?], Vec::new(), Vec::new())
}

fn pass(
    store: &StateStore,
    at: &str,
    comments: &[&str],
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, Box<dyn Error>> {
    let herdr = StaticHerdr::ok()?;
    let adapter = StaticAdapter::ok(snapshot(at, comments)?);
    let codexbar = StubCodexbar::codex_eligible();
    Ok(run_pass(
        store,
        ts(at)?,
        &herdr,
        &adapter,
        &codexbar,
        dispatcher,
    )?)
}

fn emit(message: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "ISSUE_017:{message}")?;
    stdout.flush()
}

fn pause() -> io::Result<()> {
    emit("READY")?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Err(io::Error::other("helper must be killed at the rendezvous"))
}

struct PausedDispatch;

impl WakeupDispatcher for PausedDispatch {
    fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        pause().map_err(|error| RunError::WakeupDispatch {
            message: error.to_string(),
        })?;
        Ok(WakeupOutcome::Skipped)
    }
}

#[test]
#[ignore = "subprocess entry point invoked with an isolated state root"]
fn restart_subprocess() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(env::var_os(ROOT_ENV).ok_or("missing helper root")?);
    let store = StateStore::new(&root, RunMode::Live);
    match env::var(PHASE_ENV)?.as_str() {
        "staged" | "truncated" => {
            let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
                return Err("helper could not acquire run lock".into());
            };
            let candidate: MachineState =
                serde_json::from_slice(&fs::read(root.join("candidate.json"))?)?;
            let staged = lock.stage_state(&candidate)?;
            let artifact = if env::var(PHASE_ENV)? == "truncated" {
                let stale = store
                    .paths()
                    .state_dir()
                    .join(".state.sqlite3.import.999.0");
                fs::write(&stale, b"truncated-import")?;
                stale
            } else {
                staged.database_path().to_path_buf()
            };
            emit(&format!("TEMP:{}", artifact.display()))?;
            pause()?;
            staged.commit()?;
        }
        "committed" => {
            pass(&store, INTERRUPTED_AT, INTERRUPTED, &PausedDispatch)?;
        }
        "restart" => {
            let report = pass(&store, RESTART_AT, RESTARTED, &DisabledWakeupDispatcher)?;
            emit(&format!("REPORT:{}", serde_json::to_string(&report)?))?;
        }
        phase => return Err(format!("unknown helper phase: {phase}").into()),
    }
    Ok(())
}
