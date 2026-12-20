use super::*;
use agent_supervisor::{
    claims::{ClaimAcquisition, ClaimStore, ExecutionId, ManualClock},
    run::RunStatus,
};
use std::{
    process::{Command, Stdio},
    sync::{Arc, Barrier, atomic::AtomicUsize, mpsc},
    thread,
    time::{Duration, Instant},
};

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
    h.pass(
        0,
        &Source::new(),
        &agent_supervisor::run::DisabledWakeupDispatcher,
    )?;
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
        run_pass_with_planning(
            &store,
            Timestamp::parse("2026-12-15T14:02:00Z").map_err(|error| error.to_string())?,
            &EmptyHerdr,
            &[&Source::new()],
            &Quota,
            &dispatch,
            &policies,
        )
        .map_err(|error| error.to_string())
    });
    ready_rx.recv_timeout(Duration::from_secs(10))?;
    let concurrent = h.pass(
        2,
        &Source::new(),
        &agent_supervisor::run::DisabledWakeupDispatcher,
    )?;
    assert_eq!(concurrent.status, RunStatus::LockedBusy);
    release_tx.send(())?;
    let sent = worker.join().map_err(|_| "worker failed")??;
    assert_eq!(sent.sent_decisions.len(), 1);
    let restart = StateStore::new(&h.root, RunMode::Live);
    let report = run_pass_with_planning(
        &restart,
        Timestamp::parse("2026-12-15T14:45:00Z")?,
        &EmptyHerdr,
        &[&Source::new()],
        &Quota,
        &agent_supervisor::run::DisabledWakeupDispatcher,
        &h.policies,
    )?;
    assert!(report.sent_decisions.is_empty());
    assert_eq!(launches.load(Ordering::SeqCst), 1);
    assert_eq!(
        restart
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .len(),
        1
    );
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
        let mut value =
            serde_json::to_value(EmptyHerdr.read_snapshot()?).map_err(HerdrError::InvalidJson)?;
        if read >= self.appears_at {
            *value
                .get_mut("active_issue_sessions")
                .ok_or(HerdrError::EmptySnapshot)? = json!(["acme-corp/service#1"]);
        }
        serde_json::from_value(value).map_err(HerdrError::InvalidJson)
    }
}

#[test]
fn killed_sender_keeps_starting_reservation_and_existing_session_blocks_relaunch()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    h.pass(
        0,
        &Source::new(),
        &agent_supervisor::run::DisabledWakeupDispatcher,
    )?;
    let mut child = Command::new(std::env::current_exe()?)
        .args(["--exact", "resilience::cut_after_send_child", "--nocapture"])
        .env("SUPERVISOR_CUT_FIXTURE", &h.root)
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
    let restart = StateStore::new(&h.root, RunMode::Live);
    let state = restart.load_state()?.ok_or("state")?;
    assert_eq!(state.planning().reservations.len(), 1);
    assert!(
        state
            .planning()
            .reservations
            .values()
            .all(|reservation| reservation.delivery == ReservationDelivery::Starting)
    );
    let dispatcher = Dispatcher {
        store: &restart,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    let now = Timestamp::parse("2026-12-15T14:14:00Z")?;
    let held = run_pass_with_planning(
        &restart,
        now,
        &EmptyHerdr,
        &[&Source::new()],
        &Quota,
        &dispatcher,
        &h.policies,
    )?;
    assert!(held.sent_decisions.is_empty());
    let id = state.decisions().first().ok_or("decision")?.id();
    agent_supervisor::control::relaunch(&restart, id, &Timestamp::parse("2026-12-15T14:15:00Z")?)?;
    let herdr = SessionHerdr {
        reads: Cell::new(0),
        appears_at: 1,
    };
    let report = run_pass_with_planning(
        &restart,
        Timestamp::parse("2026-12-15T14:16:00Z")?,
        &herdr,
        &[&Source::new()],
        &Quota,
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
    assert_eq!(
        restart
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .len(),
        1
    );
    Ok(())
}

struct OfflineHerdr;
impl HerdrSource for OfflineHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Err(HerdrError::EmptySnapshot)
    }
}
struct OfflineForge;
impl AdapterSource for OfflineForge {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }
    fn collect(
        &self,
        _previous: Option<&agent_supervisor::state::ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Err(RunError::Digest(
            agent_supervisor::digest::DigestError::HttpStatus {
                status: 503,
                body: "temporarily unavailable".into(),
            },
        ))
    }
}

#[test]
fn transient_disconnects_preserve_state_and_reservations_then_recover() -> Result<(), Box<dyn Error>>
{
    let h = Harness::new()?;
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &Source::new(), &dispatcher)?;
    h.pass(2, &Source::new(), &dispatcher)?;
    let before = fs::read(h.store.paths().state_file())?;
    for (herdr, forge) in [
        (
            &OfflineHerdr as &dyn HerdrSource,
            &Source::new() as &dyn AdapterSource,
        ),
        (&EmptyHerdr, &OfflineForge),
    ] {
        let result = run_pass_with_planning(
            &h.store,
            Timestamp::parse("2026-12-15T14:14:00Z")?,
            herdr,
            &[forge],
            &Quota,
            &dispatcher,
            &h.policies,
        );
        assert!(result.is_err());
        assert_eq!(fs::read(h.store.paths().state_file())?, before);
        assert_eq!(
            h.store
                .load_state()?
                .ok_or("state")?
                .planning()
                .reservations
                .len(),
            1
        );
    }
    h.pass(16, &Source::new(), &dispatcher)?;
    assert_eq!(dispatcher.calls.get(), 1);
    Ok(())
}

#[test]
fn concurrent_verdict_consumers_and_restart_publish_one_verdict() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &Source::new(), &dispatcher)?;
    h.pass(2, &Source::new(), &dispatcher)?;
    let decision = h
        .store
        .load_state()?
        .ok_or("state")?
        .decisions()
        .first()
        .ok_or("decision")?
        .clone();
    let verdicts = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(2));
    let mut workers = Vec::new();
    for index in 0..2 {
        let store = h.store.clone();
        let decision = decision.clone();
        let verdicts = Arc::clone(&verdicts);
        let barrier = Arc::clone(&barrier);
        workers.push(thread::spawn(move || -> Result<(), String> {
            let clock = ManualClock::new(
                Timestamp::parse("2026-12-15T14:03:00Z").map_err(|error| error.to_string())?,
            );
            let execution = ExecutionId::parse(format!("work-bot-{index}"))
                .map_err(|error| error.to_string())?;
            let claims = ClaimStore::from_store(&store);
            barrier.wait();
            if let ClaimAcquisition::Acquired(lease) = claims
                .try_acquire_for_decision(&decision, &execution, &clock)
                .map_err(|error| error.to_string())?
            {
                claims
                    .execute_guarded(&lease.token(), &clock, |_| {
                        verdicts.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, String>(())
                    })
                    .map_err(|error| error.to_string())?;
                claims
                    .complete_lease(&lease.token(), None, &clock)
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        }));
    }
    for worker in workers {
        worker.join().map_err(|_| "verdict consumer failed")??;
    }
    let restart = ClaimStore::from_store(&StateStore::new(&h.root, RunMode::Live));
    assert!(matches!(
        restart.try_acquire_for_decision(
            &decision,
            &ExecutionId::parse("work-bot-restarted")?,
            &ManualClock::new(Timestamp::parse("2026-12-15T14:04:00Z")?)
        )?,
        ClaimAcquisition::AlreadyHandled(_)
    ));
    assert_eq!(verdicts.load(Ordering::SeqCst), 1);
    assert!(h.store.read_handled_record(decision.id())?.is_some());
    Ok(())
}
