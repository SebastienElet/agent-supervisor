#[path = "../../../tests/support/planning.rs"]
#[expect(
    dead_code,
    reason = "integration suites use different scheduling entry points"
)]
mod scheduling;
use scheduling::run_pass;
use std::{
    cell::RefCell,
    env,
    error::Error,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_collect::github::{DigestConfig, DigestError, GhCliTransport, GithubRepo};
use agent_supervisor_domain::{EventId, Timestamp};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
use agent_supervisor_process::route::{Agent, CandidateStatus, SystemCodexbarRunner};
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, GithubAdapterSource, HerdrSource, RunError, RunReport, RunStatus,
    WakeupBatch, WakeupDispatcher, WakeupOutcome, blocked_state_path,
};
use agent_supervisor_store::store::{DecisionStatus, RunMode, StateStore};
use serde_json::{Value, json};

#[path = "../../../tests/support/mod.rs"]
mod support;

use support::write_executable;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const GH_SCRIPT: &str = r#"#!/bin/sh
/bin/cat > /dev/null
if [ -f "${0%/*}/gh-down" ]; then
    printf 'network unreachable\n' >&2
    exit 1
fi
printf 'HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n'
/bin/cat "${0%/*}/github.json"
"#;

const CODEXBAR_SCRIPT: &str = r#"#!/bin/sh
if [ -f "${0%/*}/codexbar-down" ]; then
    printf 'network unreachable\n' >&2
    exit 1
fi
case "$1" in
    usage) /bin/cat "${0%/*}/usage.json" ;;
    guard) /bin/cat "${0%/*}/guard.json" ;;
    *) exit 1 ;;
esac
"#;

struct StaticHerdr(HerdrSnapshot);

impl HerdrSource for StaticHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.0.clone())
    }
}

#[derive(Default)]
struct RecordingDispatcher {
    batches: RefCell<Vec<WakeupBatch>>,
}

impl WakeupDispatcher for RecordingDispatcher {
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.batches.borrow_mut().push(batch.clone());
        Ok(WakeupOutcome::Sent)
    }
}

struct Scenario {
    root: PathBuf,
    store: StateStore,
    github: GithubAdapterSource<GhCliTransport>,
    codexbar: SystemCodexbarRunner,
    herdr: StaticHerdr,
}

impl Scenario {
    fn new() -> Result<Self, Box<dyn Error>> {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "agent-supervisor-issue-016-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&root)?;
        let scenario = Self {
            store: StateStore::new(root.join("state"), RunMode::Live),
            github: GithubAdapterSource::new(
                DigestConfig::new(vec![
                    GithubRepo::parse("acme/service")?,
                    GithubRepo::parse("acme/docs")?,
                ])?,
                GhCliTransport::with_binary(root.join("gh"), Duration::from_secs(2)),
            ),
            codexbar: SystemCodexbarRunner::with_program(root.join("codexbar"))
                .with_timeout(Duration::from_secs(2)),
            herdr: StaticHerdr(parse_snapshot_str(include_str!(
                "../../../tests/fixtures/herdr/snapshot_no_agents.json"
            ))?),
            root,
        };
        let mut response: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/github_graphql_complete.json"
        ))?;
        for repository in response
            .get_mut("data")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("data")?
            .values_mut()
        {
            if let Some(repository) = repository.as_object_mut() {
                repository.remove("issues");
            }
        }
        fs::write(
            scenario.root.join("github.json"),
            serde_json::to_vec(&response)?,
        )?;
        fs::write(
            scenario.root.join("usage.json"),
            include_str!("../../../tests/fixtures/codexbar/codex_usage_ok.json"),
        )?;
        fs::write(
            scenario.root.join("guard.json"),
            include_str!("../../../tests/fixtures/codexbar/codex_guard_ok.json"),
        )?;
        write_executable(&scenario.root.join("gh"), GH_SCRIPT)?;
        write_executable(&scenario.root.join("codexbar"), CODEXBAR_SCRIPT)?;
        Ok(scenario)
    }

    fn pass(&self, minute: u8, dispatcher: &dyn WakeupDispatcher) -> Result<RunReport, RunError> {
        run_pass(
            &self.store,
            timestamp(minute).map_err(RunError::Validation)?,
            &self.herdr,
            &self.github,
            &self.codexbar,
            dispatcher,
        )
    }

    fn add_comment(&self, id: &str, minute: u8) -> Result<EventId, Box<dyn Error>> {
        let path = self.root.join("github.json");
        let mut response: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let comments = response
            .pointer_mut("/data/r0/pullRequests/nodes/0/comments/nodes")
            .and_then(Value::as_array_mut)
            .ok_or("expected fixture comments")?;
        comments.push(json!({
            "id": id,
            "author": { "login": "reviewer" },
            "createdAt": timestamp(minute)?,
            "updatedAt": timestamp(minute)?
        }));
        fs::write(path, serde_json::to_vec(&response)?)?;
        Ok(format!("github:acme/service#41:comment={id}").parse()?)
    }
}

impl Drop for Scenario {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn timestamp(minute: u8) -> Result<Timestamp, agent_supervisor_domain::ValidationError> {
    Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))
}

fn assert_delivered_once(
    scenario: &Scenario,
    dispatcher: &RecordingDispatcher,
    expected: &[EventId],
) -> Result<(), Box<dyn Error>> {
    let batches = dispatcher.batches.borrow();
    assert_eq!(batches.len(), 1);
    let batch = batches.first().ok_or("expected one wakeup")?;
    assert_eq!(batch.route.agent, Agent::Codex);
    let mut delivered: Vec<_> = batch
        .decisions
        .iter()
        .flat_map(|decision| decision.event_ids().iter().cloned())
        .collect();
    delivered.sort();
    let mut expected = expected.to_vec();
    expected.sort();
    assert_eq!(delivered, expected);
    let state = scenario.store.load_state()?.ok_or("expected state")?;
    assert_eq!(state.decisions().len(), expected.len());
    assert!(state.history().is_empty());
    for decision in &batch.decisions {
        let stored = state
            .active_decision(decision.id())
            .ok_or("lost delivered decision")?;
        assert_eq!(stored.status(), DecisionStatus::Sent);
        assert_eq!(stored.event_ids(), decision.event_ids());
    }
    Ok(())
}

#[test]
fn three_gh_and_codexbar_outages_preserve_state_and_recover_all_events()
-> Result<(), Box<dyn Error>> {
    let scenario = Scenario::new()?;
    let dispatcher = RecordingDispatcher::default();
    let baseline = scenario.pass(0, &dispatcher)?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert!(baseline.new_events.is_empty());
    let mut expected = vec![scenario.add_comment("before-outage", 1)?];
    let seeded = scenario.pass(2, &DisabledWakeupDispatcher)?;
    assert_eq!(seeded.new_events, expected);
    assert_eq!(seeded.pending_decisions.len(), 1);
    let state_before = fs::read(scenario.store.paths().state_file())?;
    let blocked_path = blocked_state_path(scenario.store.paths());
    let blocked_before = fs::read(&blocked_path)?;
    fs::write(scenario.root.join("gh-down"), [])?;
    fs::write(scenario.root.join("codexbar-down"), [])?;

    for minute in [4, 6, 8] {
        expected.push(scenario.add_comment(&format!("during-outage-{minute}"), minute - 1)?);
        assert!(matches!(
            scenario.pass(minute, &dispatcher),
            Err(RunError::Digest(DigestError::CommandFailed {
                exit_code: Some(1),
                stderr,
            })) if stderr == "network unreachable"
        ));
        assert_eq!(fs::read(scenario.store.paths().state_file())?, state_before);
        assert_eq!(fs::read(&blocked_path)?, blocked_before);
        assert!(dispatcher.batches.borrow().is_empty());
    }

    fs::remove_file(scenario.root.join("gh-down"))?;
    fs::remove_file(scenario.root.join("codexbar-down"))?;
    let recovered = scenario.pass(10, &dispatcher)?;
    assert_eq!(recovered.status, RunStatus::Evaluated);
    assert_eq!(
        recovered.new_events,
        expected.get(1..).ok_or("expected outage events")?
    );
    assert_eq!(recovered.counters.events_detected, 3);
    assert_eq!(recovered.counters.decisions_created, 3);
    assert_eq!(recovered.counters.wakeups, 1);
    assert!(recovered.pending_decisions.is_empty());
    assert!(recovered.obsoleted_decisions.is_empty());
    assert_eq!(recovered.sent_decisions.len(), 4);
    assert!(
        seeded
            .pending_decisions
            .iter()
            .all(|id| recovered.sent_decisions.contains(id))
    );
    let repeated = scenario.pass(12, &dispatcher)?;
    assert!(repeated.new_events.is_empty());
    assert_eq!(repeated.counters.decisions_created, 0);
    assert_eq!(repeated.counters.wakeups, 0);
    assert_delivered_once(&scenario, &dispatcher, &expected)
}

#[test]
fn three_codexbar_outages_keep_collecting_events_and_defer_delivery_until_recovery()
-> Result<(), Box<dyn Error>> {
    let scenario = Scenario::new()?;
    let dispatcher = RecordingDispatcher::default();
    let baseline = scenario.pass(0, &dispatcher)?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    fs::write(scenario.root.join("codexbar-down"), [])?;
    let mut expected = Vec::new();
    let mut pending = Vec::new();

    for minute in [2, 4, 6] {
        let event = scenario.add_comment(&format!("quota-outage-{minute}"), minute - 1)?;
        let report = scenario.pass(minute, &dispatcher)?;
        assert_eq!(report.new_events, vec![event.clone()]);
        expected.push(event);
        pending.extend(report.created_decisions);
        assert_eq!(report.counters.events_detected, 1);
        assert_eq!(report.counters.decisions_created, 1);
        assert_eq!(report.counters.wakeups, 0);
        assert_eq!(report.pending_decisions, pending);
        assert!(report.obsoleted_decisions.is_empty());
        let route = report.route.ok_or("expected quota result")?;
        assert_eq!(route.agent, Agent::None);
        assert_eq!(route.evaluations.len(), 3);
        assert!(
            route
                .evaluations
                .iter()
                .all(|candidate| candidate.status == CandidateStatus::Unavailable)
        );
        assert!(dispatcher.batches.borrow().is_empty());
        let stored = scenario
            .store
            .load_state()?
            .ok_or("expected pending state")?;
        assert_eq!(stored.decisions().len(), expected.len());
        assert!(
            stored
                .decisions()
                .iter()
                .all(|decision| decision.status() == DecisionStatus::Pending)
        );
        assert!(stored.history().is_empty());
    }

    fs::remove_file(scenario.root.join("codexbar-down"))?;
    let recovered = scenario.pass(8, &dispatcher)?;
    assert_eq!(recovered.status, RunStatus::Evaluated);
    assert!(recovered.new_events.is_empty());
    assert_eq!(recovered.counters.decisions_created, 0);
    assert_eq!(recovered.counters.wakeups, 1);
    assert_eq!(recovered.sent_decisions, pending);
    assert!(recovered.pending_decisions.is_empty());
    let repeated = scenario.pass(10, &dispatcher)?;
    assert!(repeated.new_events.is_empty());
    assert_eq!(repeated.counters.decisions_created, 0);
    assert_eq!(repeated.counters.wakeups, 0);
    assert_delivered_once(&scenario, &dispatcher, &expected)
}
