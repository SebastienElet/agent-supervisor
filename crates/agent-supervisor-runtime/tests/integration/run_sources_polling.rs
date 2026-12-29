use std::{error::Error, fs, time::Duration};

use agent_supervisor_collect::{
    bitbucket::{BitbucketConfig, BktCliTransport},
    linear::{LinearCliTransport, LinearConfig},
};
use agent_supervisor_domain::{AdapterId, Timestamp};
use agent_supervisor_runtime::run::{
    BitbucketAdapterSource, DisabledWakeupDispatcher, LinearAdapterSource, RunError, RunPolicies,
    run_pass_with_sources,
};
use agent_supervisor_store::store::{RunMode, StateStore};
use serde_json::{Value, json};

use crate::{
    runtime_support::{
        codexbar::StubCodexbar,
        herdr::{HERDR_EMPTY_FIXTURE, StaticHerdr},
        temp_root::TempRoot,
    },
    support,
    tools::{
        bitbucket_cloud_discovery_responses, write_fake_bkt, write_fake_herdr, write_fake_linear,
    },
};

struct Harness(TempRoot);

impl Harness {
    fn new() -> Result<Self, Box<dyn Error>> {
        let root = TempRoot::new("sources", "polling")?;
        let harness = Self(root);
        write_fake_herdr(harness.0.path(), harness.0.path(), HERDR_EMPTY_FIXTURE)?;
        support::write_executable(&harness.0.join("codexbar"), "#!/bin/sh\nexit 1\n")?;
        harness.linear_response(&serde_json::from_str(include_str!(
            "../../../../tests/fixtures/linear/complete.json"
        ))?)?;
        harness.responses(&bitbucket_cloud_discovery_responses()?)?;
        Ok(harness)
    }

    fn linear_response(&self, response: &Value) -> Result<(), Box<dyn Error>> {
        write_fake_linear(self.0.path(), self.0.path(), &response.to_string(), true)?;
        Ok(())
    }

    fn responses(&self, responses: &Value) -> Result<(), Box<dyn Error>> {
        fs::write(self.0.join("responses.json"), responses.to_string())?;
        write_fake_bkt(self.0.path(), self.0.path(), responses, "calls")
    }
}

#[test]
fn linear_keeps_polling_while_bitbucket_waits_until_its_exact_interval()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let store = StateStore::new(harness.0.join("state"), RunMode::DryRun);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::all_unavailable();
    let bitbucket = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(Vec::new(), true)?,
        BktCliTransport::with_binary(harness.0.join("bkt"), Duration::from_secs(5), None),
    );
    let linear = LinearAdapterSource::new(
        LinearConfig::new("ENG".into())?,
        LinearCliTransport::with_binary(harness.0.join("linear"), Duration::from_secs(5)),
    );
    let collect = |at: &str| {
        run_pass_with_sources(
            &store,
            Timestamp::parse(at).map_err(RunError::Validation)?,
            &herdr,
            &[&bitbucket, &linear],
            &codexbar,
            &DisabledWakeupDispatcher,
            &RunPolicies::default(),
        )
    };
    let _ = collect("2026-12-15T14:00:00Z")?;
    let calls = fs::read_to_string(harness.0.join("calls"))?;
    let mut response: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/linear/complete.json"
    ))?;
    response
        .pointer_mut("/data/issues/nodes/0/comments/nodes")
        .and_then(Value::as_array_mut)
        .ok_or("comments")?
        .push(json!({"id":"new-comment","user":{"id":"reviewer"},"createdAt":"2026-12-15T14:01:00Z","updatedAt":"2026-12-15T14:01:00Z"}));
    harness.linear_response(&response)?;
    assert_eq!(collect("2026-12-15T14:01:59Z")?.counters.events_detected, 0);
    let linear_changed = collect("2026-12-15T14:02:00Z")?;
    assert_eq!(linear_changed.counters.events_detected, 1);
    assert!(
        linear_changed
            .new_events
            .iter()
            .all(|event| event.to_string().starts_with("linear:"))
    );
    assert_eq!(collect("2026-12-15T14:09:59Z")?.counters.events_detected, 0);
    assert_eq!(fs::read_to_string(harness.0.join("calls"))?, calls);
    let state = store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .adapter_memory(AdapterId::Bitbucket)
            .ok_or("Bitbucket")?
            .collected_at
            .as_str(),
        "2026-12-15T14:00:00Z"
    );
    assert_eq!(collect("2026-12-15T14:10:00Z")?.counters.events_detected, 0);
    assert_eq!(
        fs::read_to_string(harness.0.join("calls"))?.lines().count(),
        30
    );
    Ok(())
}
