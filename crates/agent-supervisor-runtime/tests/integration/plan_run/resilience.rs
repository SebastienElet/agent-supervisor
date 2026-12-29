use std::{
    cell::Cell,
    error::Error,
    fs,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use agent_supervisor_domain::AdapterId;
use agent_supervisor_planning::Reason;
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot};
use agent_supervisor_runtime::{
    control,
    run::{
        AdapterSource, DisabledWakeupDispatcher, HerdrSource, RunError, RunStatus, WakeupBatch,
        WakeupDispatcher, WakeupOutcome, run_pass_with_planning,
    },
};
use agent_supervisor_store::store::{RunMode, StateStore};
use serde_json::json;

use crate::runtime_support::{
    adapter::StaticAdapter,
    codexbar::StubCodexbar,
    herdr::{StaticHerdr, empty_herdr},
    ts,
};

use super::{Dispatcher, Harness, Source};

struct BlockingDispatch {
    ready: mpsc::SyncSender<()>,
    release: mpsc::Receiver<()>,
    launches: Arc<AtomicUsize>,
}

impl WakeupDispatcher for BlockingDispatch {
    fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.launches.fetch_add(1, Ordering::SeqCst);
        self.ready
            .send(())
            .map_err(|error| RunError::WakeupDispatch {
                message: error.to_string(),
            })?;
        self.release
            .recv_timeout(Duration::from_secs(10))
            .map_err(|error| RunError::WakeupDispatch {
                message: error.to_string(),
            })?;
        Ok(WakeupOutcome::Sent)
    }
}

#[test]
fn overlapping_passes_launch_once_and_restart_does_not_repeat_delivery()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    h.pass(0, &Source::new(), &DisabledWakeupDispatcher)?;
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let launches = Arc::new(AtomicUsize::new(0));
    let dispatch = BlockingDispatch {
        ready: ready_tx,
        release: release_rx,
        launches: Arc::clone(&launches),
    };
    let store = h.store.clone();
    let policies = h.policies.clone();
    let worker = thread::spawn(move || {
        let herdr = StaticHerdr::ok().map_err(|error| error.to_string())?;
        let codexbar = StubCodexbar::codex_eligible();
        run_pass_with_planning(
            &store,
            ts("2026-12-15T14:02:00Z").map_err(|error| error.to_string())?,
            &herdr,
            &[&Source::new()],
            &codexbar,
            &dispatch,
            &policies,
        )
        .map_err(|error| error.to_string())
    });
    ready_rx.recv_timeout(Duration::from_secs(10))?;
    let concurrent = h.pass(2, &Source::new(), &DisabledWakeupDispatcher)?;
    assert_eq!(concurrent.status, RunStatus::LockedBusy);
    release_tx.send(())?;
    let sent = worker.join().map_err(|_| "worker failed")??;
    assert_eq!(sent.sent_decisions.len(), 1);
    let restart = StateStore::new(h.root.path(), RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let report = run_pass_with_planning(
        &restart,
        ts("2026-12-15T14:45:00Z")?,
        &herdr,
        &[&Source::new()],
        &codexbar,
        &DisabledWakeupDispatcher,
        &h.policies,
    )?;
    assert!(report.sent_decisions.is_empty());
    assert_eq!(launches.load(Ordering::SeqCst), 1);
    Ok(())
}

struct CutDispatch(PathBuf);

impl WakeupDispatcher for CutDispatch {
    fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        fs::write(self.0.join("accepting"), b"launch")
            .and_then(|()| fs::rename(self.0.join("accepting"), self.0.join("accepted")))
            .map_err(|error| RunError::WakeupDispatch {
                message: error.to_string(),
            })?;
        let (_sender, receiver) = mpsc::channel::<()>();
        let _ = receiver.recv_timeout(Duration::from_secs(20));
        Err(RunError::WakeupDispatch {
            message: "interrupted delivery".into(),
        })
    }
}

#[test]
fn cut_after_send_child() -> Result<(), Box<dyn Error>> {
    let Some(root) = std::env::var_os("SUPERVISOR_CUT_FIXTURE") else {
        return Ok(());
    };
    let mut h = Harness::new()?;
    h.store = StateStore::new(PathBuf::from(&root), RunMode::Live);
    let dispatch = CutDispatch(PathBuf::from(root));
    let result = h.pass(2, &Source::new(), &dispatch);
    assert!(result.is_err());
    Ok(())
}

struct SessionHerdr {
    reads: Cell<usize>,
    appears_at: usize,
}

impl HerdrSource for SessionHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let read = self.reads.get();
        self.reads.set(read + 1);
        let base = empty_herdr().map_err(|_| HerdrError::EmptySnapshot)?;
        let mut value = serde_json::to_value(base).map_err(HerdrError::InvalidJson)?;
        if read >= self.appears_at {
            *value
                .get_mut("active_issue_sessions")
                .ok_or(HerdrError::EmptySnapshot)? = json!(["acme-corp/service#1"]);
        }
        serde_json::from_value(value).map_err(HerdrError::InvalidJson)
    }
}

#[test]
fn killed_sender_keeps_retry_guard_and_existing_session_blocks_relaunch()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    h.pass(0, &Source::new(), &DisabledWakeupDispatcher)?;
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "plan_run::resilience::cut_after_send_child",
            "--nocapture",
        ])
        .env("SUPERVISOR_CUT_FIXTURE", h.root.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !h.root.join("accepted").exists() && Instant::now() < deadline {
        if child.try_wait()?.is_some() {
            return Err("sender exited before acceptance".into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    let accepted = h.root.join("accepted").exists();
    child.kill()?;
    child.wait()?;
    assert!(accepted, "delivery was not accepted before the deadline");
    let restart = StateStore::new(h.root.path(), RunMode::Live);
    let state = restart.load_state()?.ok_or("state")?;
    assert_eq!(state.planning().retry_after.len(), 1);
    let dispatcher = Dispatcher {
        store: &restart,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    let empty = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let held = run_pass_with_planning(
        &restart,
        ts("2026-12-15T14:14:00Z")?,
        &empty,
        &[&Source::new()],
        &codexbar,
        &dispatcher,
        &h.policies,
    )?;
    assert!(held.sent_decisions.is_empty());
    let id = state.decisions().first().ok_or("decision")?.id();
    control::relaunch(&restart, id, &ts("2026-12-15T14:15:00Z")?)?;
    let herdr = SessionHerdr {
        reads: Cell::new(0),
        appears_at: 1,
    };
    let report = run_pass_with_planning(
        &restart,
        ts("2026-12-15T14:16:00Z")?,
        &herdr,
        &[&Source::new()],
        &codexbar,
        &dispatcher,
        &h.policies,
    )?;
    assert!(report.sent_decisions.is_empty());
    assert!(
        report
            .plan
            .ok_or("plan")?
            .items
            .iter()
            .any(|item| item.reason == Reason::ActiveSession)
    );
    assert!(herdr.reads.get() >= 2);
    assert_eq!(dispatcher.calls.get(), 0);
    assert_eq!(fs::read(h.root.join("accepted"))?, b"launch");
    Ok(())
}

#[test]
fn transient_disconnects_preserve_state_then_recover() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &Source::new(), &dispatcher)?;
    h.pass(2, &Source::new(), &dispatcher)?;
    let before = h.store.load_state()?.ok_or("state before")?;
    let offline_herdr = StaticHerdr::failing("empty snapshot");
    let ok_herdr = StaticHerdr::ok()?;
    let ok_source = Source::new();
    let offline_forge = StaticAdapter::failing(AdapterId::Github, "temporarily unavailable");
    let codexbar = StubCodexbar::codex_eligible();
    for (herdr, forge) in [
        (
            &offline_herdr as &dyn HerdrSource,
            &ok_source as &dyn AdapterSource,
        ),
        (&ok_herdr, &offline_forge),
    ] {
        let result = run_pass_with_planning(
            &h.store,
            ts("2026-12-15T14:14:00Z")?,
            herdr,
            &[forge],
            &codexbar,
            &dispatcher,
            &h.policies,
        );
        assert!(result.is_err());
        assert_eq!(h.store.load_state()?.as_ref(), Some(&before));
    }
    h.pass(16, &Source::new(), &dispatcher)?;
    assert_eq!(dispatcher.calls.get(), 1);
    Ok(())
}
