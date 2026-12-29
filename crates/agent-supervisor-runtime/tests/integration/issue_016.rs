use std::{error::Error, fs, time::Duration};

use agent_supervisor_collect::github::{DigestConfig, GhCliTransport, GithubRepo};
use agent_supervisor_domain::{EventId, Timestamp};
use agent_supervisor_process::route::{Agent, SystemCodexbarRunner};
use agent_supervisor_runtime::run::{GithubAdapterSource, RunError, RunReport, WakeupDispatcher};
use agent_supervisor_store::store::{DecisionStatus, RunMode, StateStore};
use serde_json::{Value, json};

use crate::{
    runtime_support::{
        adapter::RecordingDispatcher,
        codexbar::{CODEX_GUARD_OK, CODEX_USAGE_OK},
        herdr::StaticHerdr,
        temp_root::TempRoot,
    },
    scheduling::run_pass,
    support::write_executable,
};

mod scenarios;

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

struct Scenario {
    root: TempRoot,
    store: StateStore,
    github: GithubAdapterSource<GhCliTransport>,
    codexbar: SystemCodexbarRunner,
    herdr: StaticHerdr,
}

impl Scenario {
    fn new() -> Result<Self, Box<dyn Error>> {
        let root = TempRoot::new("issue-016", "scenario")?;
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
            herdr: StaticHerdr::ok()?,
            root,
        };
        let mut response: Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/github_graphql_complete.json"
        ))?;
        for repository in response
            .get_mut("data")
            .and_then(Value::as_object_mut)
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
        fs::write(scenario.root.join("usage.json"), CODEX_USAGE_OK)?;
        fs::write(scenario.root.join("guard.json"), CODEX_GUARD_OK)?;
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

fn timestamp(minute: u8) -> Result<Timestamp, agent_supervisor_domain::ValidationError> {
    Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))
}

fn assert_delivered_once(
    scenario: &Scenario,
    dispatcher: &RecordingDispatcher,
    expected: &[EventId],
) -> Result<(), Box<dyn Error>> {
    let batches = dispatcher.batches();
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
