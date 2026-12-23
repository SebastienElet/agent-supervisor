#[path = "../../../tests/support/mod.rs"]
mod support;

use agent_supervisor_domain::AdapterId;
use agent_supervisor_store::store::{RunMode, StateStore};
use serde_json::{Value, json};
use std::{
    error::Error,
    fmt::Write,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

struct Harness(PathBuf);

impl Harness {
    fn new() -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "supervisor-sources-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root)?;
        let harness = Self(root);
        support::write_executable(
            &harness.0.join("herdr"),
            &format!(
                "#!/bin/sh\ncat <<'JSON'\n{}\nJSON\n",
                include_str!("../../../tests/fixtures/herdr/snapshot_no_agents.json")
            ),
        )?;
        support::write_executable(&harness.0.join("codexbar"), "#!/bin/sh\nexit 1\n")?;
        harness.linear_response(&serde_json::from_str(include_str!(
            "../../../tests/fixtures/linear/complete.json"
        ))?)?;
        let original: Value = serde_json::from_str(
            &include_str!("../../../tests/fixtures/bitbucket_cloud.json")
                .replace("acme/", "acme-corp/"),
        )?;
        let mut responses = original.as_object().ok_or("fixture object")?.clone();
        for (path, response) in original.as_object().ok_or("fixture object")? {
            responses.insert(path.replace("/service/", "/web/"), response.clone());
        }
        responses.insert("/user".into(), json!({"uuid":"{user-id}"}));
        responses.insert(
            "/user/workspaces?pagelen=100".into(),
            json!({"values":[{"workspace":{"slug":"acme-corp"}}]}),
        );
        responses.insert("/workspaces/acme-corp/pullrequests/%7Buser-id%7D?state=OPEN&pagelen=100".into(), json!({"values":[
            {"state":"OPEN","author":{"uuid":"{user-id}"},"destination":{"repository":{"full_name":"acme-corp/service"}}},
            {"state":"OPEN","author":{"uuid":"{user-id}"},"destination":{"repository":{"full_name":"acme-corp/service"}}},
            {"state":"OPEN","author":{"uuid":"{user-id}"},"destination":{"repository":{"full_name":"acme-corp/web"}}}
        ]}));
        harness.responses(&Value::Object(responses))?;
        Ok(harness)
    }

    fn linear_response(&self, response: &Value) -> Result<(), Box<dyn Error>> {
        fs::write(self.0.join("linear.json"), response.to_string())?;
        support::write_executable(
            &self.0.join("linear"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$4\" > '{}/linear-variables.json'\nprintf '%s\\n' \"$*\" > '{}/linear-call'\ncat '{}/linear.json'\n",
                self.0.display(),
                self.0.display(),
                self.0.display()
            ),
        )?;
        Ok(())
    }

    fn responses(&self, responses: &Value) -> Result<(), Box<dyn Error>> {
        fs::write(self.0.join("responses.json"), responses.to_string())?;
        let mut script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}/calls'\ncase \"$2\" in\n",
            self.0.display()
        );
        for (index, (path, response)) in responses
            .as_object()
            .ok_or("responses object")?
            .iter()
            .enumerate()
        {
            let file = self.0.join(format!("response-{index}.json"));
            fs::write(&file, response.to_string())?;
            writeln!(script, "'{path}') cat '{}' ;;", file.display())?;
        }
        script.push_str("*) exit 1 ;;\nesac\n");
        support::write_executable(&self.0.join("bkt"), &script)?;
        Ok(())
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn linear_keeps_polling_while_bitbucket_waits_until_its_exact_interval()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_collect::bitbucket::{BitbucketConfig, BktCliTransport};
    use agent_supervisor_collect::linear::{LinearCliTransport, LinearConfig};
    use agent_supervisor_domain::Timestamp;
    use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
    use agent_supervisor_process::route::{
        CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
    };
    use agent_supervisor_runtime::run::{
        BitbucketAdapterSource, DisabledWakeupDispatcher, HerdrSource, LinearAdapterSource,
        RunPolicies, run_pass_with_sources,
    };
    struct Herdr;
    impl HerdrSource for Herdr {
        fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
            parse_snapshot_str(include_str!(
                "../../../tests/fixtures/herdr/snapshot_no_agents.json"
            ))
        }
    }
    struct Codexbar;
    impl CodexbarRunner for Codexbar {
        fn run_usage(&self, _: Provider) -> Result<CommandOutput, RunnerError> {
            Err(RunnerError::SpawnFailed("unavailable".into()))
        }
        fn run_guard(&self, _: Provider, _: GuardWindow) -> Result<CommandOutput, RunnerError> {
            Err(RunnerError::SpawnFailed("unavailable".into()))
        }
    }
    let harness = Harness::new()?;
    let store = StateStore::new(harness.0.join("state"), RunMode::DryRun);
    let bitbucket = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(Vec::new(), true)?,
        BktCliTransport::with_binary(
            harness.0.join("bkt"),
            std::time::Duration::from_secs(5),
            None,
        ),
    );
    let linear = LinearAdapterSource::new(
        LinearConfig::new("ENG".into())?,
        LinearCliTransport::with_binary(
            harness.0.join("linear"),
            std::time::Duration::from_secs(5),
        ),
    );
    let collect = |at: &str| {
        run_pass_with_sources(
            &store,
            Timestamp::parse(at).map_err(agent_supervisor_runtime::run::RunError::Validation)?,
            &Herdr,
            &[&bitbucket, &linear],
            &Codexbar,
            &DisabledWakeupDispatcher,
            &RunPolicies::default(),
        )
    };
    let _ = collect("2026-12-15T14:00:00Z")?;
    let calls = fs::read_to_string(harness.0.join("calls"))?;
    let mut response: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/linear/complete.json"))?;
    response.pointer_mut("/data/issues/nodes/0/comments/nodes").and_then(Value::as_array_mut).ok_or("comments")?.push(json!({"id":"new-comment","user":{"id":"reviewer"},"createdAt":"2026-12-15T14:01:00Z","updatedAt":"2026-12-15T14:01:00Z"}));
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
