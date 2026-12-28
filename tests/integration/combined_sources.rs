use crate::support;

use std::{
    error::Error,
    fmt::Write,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::AdapterId;
use agent_supervisor_planning::CandidateKind;
use agent_supervisor_runtime::run::{RunReport, RunStatus};
use agent_supervisor_store::store::{RunMode, StateStore};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

struct Harness(PathBuf);

impl Harness {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "supervisor-combined-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root)?;
        let harness = Self(root);
        support::write_executable(
            &harness.0.join("herdr"),
            &format!(
                "#!/bin/sh\ncat <<'JSON'\n{}\nJSON\n",
                include_str!("../fixtures/herdr/snapshot_no_agents.json")
            ),
        )?;
        support::write_executable(&harness.0.join("codexbar"), "#!/bin/sh\nexit 1\n")?;
        harness.github_response(&Self::default_github_fixture()?)?;
        harness.linear_response(&serde_json::from_str(include_str!(
            "../fixtures/linear/complete.json"
        ))?)?;
        harness.bitbucket_responses(&Self::default_bitbucket_fixture()?)?;
        Ok(harness)
    }

    fn default_github_fixture() -> Result<Value, Box<dyn Error>> {
        let mut graphql: Value =
            serde_json::from_str(include_str!("../fixtures/github_graphql_complete.json"))?;
        let data = graphql
            .get_mut("data")
            .and_then(Value::as_object_mut)
            .ok_or("github data object")?;
        data.remove("r1");
        if let Some(name) = graphql.pointer_mut("/data/r0/nameWithOwner") {
            *name = json!("acme-corp/gh-service");
        }
        Ok(graphql)
    }

    fn default_bitbucket_fixture() -> Result<Value, Box<dyn Error>> {
        Ok(serde_json::from_str(
            &include_str!("../fixtures/bitbucket_cloud.json").replace("acme/", "acme-corp/"),
        )?)
    }

    fn github_response(&self, response: &Value) -> TestResult {
        let payload = self.0.join("github.json");
        fs::write(&payload, response.to_string())?;
        support::write_executable(
            &self.0.join("gh"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}/gh-calls'\nprintf 'HTTP/2.0 200 OK\\n\\n'\ncat '{}'\n",
                self.0.display(),
                payload.display(),
            ),
        )?;
        Ok(())
    }

    fn linear_response(&self, response: &Value) -> TestResult {
        let payload = self.0.join("linear.json");
        fs::write(&payload, response.to_string())?;
        support::write_executable(
            &self.0.join("linear"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}/linear-calls'\ncat '{}'\n",
                self.0.display(),
                payload.display(),
            ),
        )?;
        Ok(())
    }

    fn bitbucket_responses(&self, responses: &Value) -> TestResult {
        let mut script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}/bkt-calls'\ncase \"$2\" in\n",
            self.0.display()
        );
        for (index, (path, response)) in responses
            .as_object()
            .ok_or("bitbucket responses object")?
            .iter()
            .enumerate()
        {
            let file = self.0.join(format!("bkt-response-{index}.json"));
            fs::write(&file, response.to_string())?;
            writeln!(script, "'{path}') cat '{}' ;;", file.display())?;
        }
        script.push_str("*) exit 1 ;;\nesac\n");
        support::write_executable(&self.0.join("bkt"), &script)?;
        Ok(())
    }

    fn run_bin(&self, args: &[&str]) -> Result<Output, Box<dyn Error>> {
        Ok(Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .env_clear()
            .args(args)
            .env("HOME", &self.0)
            .env("PATH", format!("{}:/usr/bin:/bin", self.0.display()))
            .output()?)
    }

    fn run_pass(&self, extra_args: &[&str]) -> Result<RunReport, Box<dyn Error>> {
        let state_dir = self.0.join("state");
        let state_str = state_dir.to_str().ok_or("state path")?;
        let mut args = vec!["run", "--dry-run", "--json", "--state-dir", state_str];
        args.extend_from_slice(extra_args);
        let output = self.run_bin(&args)?;
        assert!(
            output.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn make_due(&self) -> TestResult {
        let store = agent_supervisor_store::store::StateStore::new(
            self.0.join("state"),
            agent_supervisor_store::store::RunMode::DryRun,
        );
        let agent_supervisor_store::store::RunLockAcquisition::Acquired(lock) =
            store.try_acquire_run_lock()?
        else {
            return Err("busy".into());
        };
        let mut state: Value = serde_json::to_value(lock.load_state()?.ok_or("dry-run state")?)?;
        for adapter in state
            .get_mut("adapter_memory")
            .and_then(Value::as_object_mut)
            .ok_or("adapter_memory")?
            .values_mut()
        {
            adapter["collected_at"] = "2000-01-01T00:00:00Z".into();
            if let Some(consumption) = adapter
                .get_mut("api_consumption")
                .and_then(Value::as_object_mut)
                && consumption.contains_key("next_poll_at")
            {
                consumption.insert("next_poll_at".to_owned(), "2000-01-01T00:00:00Z".into());
            }
        }
        let updated: agent_supervisor_store::store::MachineState = serde_json::from_value(state)?;
        lock.save_state(&updated)?;
        lock.release()?;
        Ok(())
    }

    fn write_config(dir: &Path, body: &str) -> Result<PathBuf, Box<dyn Error>> {
        fs::create_dir_all(dir)?;
        let path = dir.join("config.toml");
        fs::write(&path, body)?;
        Ok(path)
    }

    fn add_events_on_all_sources(&self) -> Result<Value, Box<dyn Error>> {
        let mut github = Self::default_github_fixture()?;
        github
            .pointer_mut("/data/r0/issues/nodes/0/comments/nodes")
            .and_then(Value::as_array_mut)
            .ok_or("github issue comments")?
            .push(json!({
                "id": "IC_kwDO_issue_101_2",
                "createdAt": "2026-12-15T14:10:00Z",
                "updatedAt": "2026-12-15T14:10:00Z",
                "author": {"login": "bob"}
            }));
        self.github_response(&github)?;

        let mut linear: Value =
            serde_json::from_str(include_str!("../fixtures/linear/complete.json"))?;
        linear
            .pointer_mut("/data/issues/nodes/0/comments/nodes")
            .and_then(Value::as_array_mut)
            .ok_or("linear comments")?
            .push(json!({
                "id": "11111111-2222-4333-8444-555555555555",
                "user": {"id": "c3201086-0134-4a90-b2d0-224aff570759"},
                "createdAt": "2026-12-15T14:10:00.000Z",
                "updatedAt": "2026-12-15T14:10:00.000Z"
            }));
        self.linear_response(&linear)?;

        let mut bitbucket = Self::default_bitbucket_fixture()?;
        bitbucket
            .get_mut("/repositories/acme-corp/service/pullrequests/42/comments?pagelen=100")
            .and_then(|resp| resp.get_mut("values"))
            .and_then(Value::as_array_mut)
            .ok_or("bitbucket comments")?
            .push(json!({
                "id": 99,
                "user": {"uuid": "{reviewer}"},
                "created_on": "2026-12-16T11:00:00Z",
                "updated_on": "2026-12-16T11:00:00Z",
                "deleted": false
            }));
        self.bitbucket_responses(&bitbucket)?;
        Ok(github)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_combined_diff_decisions(harness: &Harness, diff: &RunReport) -> TestResult {
    assert_eq!(diff.status, RunStatus::Evaluated);
    assert!(
        diff.partial_errors.is_empty(),
        "partial_errors={:?}",
        diff.partial_errors
    );
    let event_ids: Vec<String> = diff.new_events.iter().map(ToString::to_string).collect();
    assert_eq!(event_ids.len(), 3, "new_events={event_ids:?}");
    assert!(
        event_ids
            .iter()
            .any(|id| id == "github_issues:I_kwDO_service_101:comment=IC_kwDO_issue_101_2")
    );
    assert!(event_ids.iter().any(|id| {
        id == "linear:b6bfed59-57c4-458d-b954-5326e41066f2:comment=11111111-2222-4333-8444-555555555555"
    }));
    assert!(
        event_ids
            .iter()
            .any(|id| id == "bitbucket:acme-corp/service#42:comment=99")
    );
    assert_eq!(diff.counters.events_detected, 3);
    assert_eq!(diff.counters.decisions_created, 3);
    assert_eq!(diff.created_decisions.len(), 3);
    assert_eq!(diff.pending_decisions.len(), 3);

    let state = StateStore::new(harness.0.join("state"), RunMode::DryRun)
        .load_state()?
        .ok_or("state after diff")?;
    let gh_decision = state
        .decisions()
        .iter()
        .find(|decision| {
            decision
                .event_ids()
                .iter()
                .any(|event| event.to_string().starts_with("github_issues:"))
        })
        .ok_or("GitHub decision")?;
    let linear_decision = state
        .decisions()
        .iter()
        .find(|decision| {
            decision
                .event_ids()
                .iter()
                .any(|event| event.to_string().starts_with("linear:"))
        })
        .ok_or("Linear decision")?;
    assert_ne!(gh_decision.id(), linear_decision.id());

    let plan = diff.plan.as_ref().ok_or("diff plan")?;
    assert!(
        plan.items
            .iter()
            .any(|item| item.candidate.id == gh_decision.id().as_str())
    );
    assert!(
        plan.items
            .iter()
            .any(|item| item.candidate.id == linear_decision.id().as_str())
    );
    Ok(())
}

fn assert_preview_and_partial_isolation(
    harness: &Harness,
    cfg_str: &str,
    mut github: Value,
) -> TestResult {
    github
        .pointer_mut("/data/r0/issues/nodes/0/comments/nodes")
        .and_then(Value::as_array_mut)
        .ok_or("github issue comments")?
        .push(json!({
            "id": "IC_kwDO_issue_101_3",
            "createdAt": "2026-12-15T14:20:00Z",
            "updatedAt": "2026-12-15T14:20:00Z",
            "author": {"login": "carol"}
        }));
    harness.github_response(&github)?;
    let isolated = harness.run_pass(&["--config", cfg_str])?;
    assert_eq!(
        isolated
            .new_events
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["github_issues:I_kwDO_service_101:comment=IC_kwDO_issue_101_3"]
    );
    assert_eq!(isolated.counters.decisions_created, 1);
    assert!(isolated.obsoleted_decisions.is_empty());
    assert_eq!(isolated.pending_decisions.len(), 4);
    assert!(!isolated.partial_errors.is_empty());

    let preview_state = harness.0.join("preview-state");
    let preview_out = harness.run_bin(&[
        "tick",
        "--dry-run",
        "--json",
        "--state-dir",
        preview_state.to_str().ok_or("preview state")?,
        "--config",
        cfg_str,
    ])?;
    assert!(
        preview_out.status.success(),
        "tick stderr={}",
        String::from_utf8_lossy(&preview_out.stderr)
    );
    let preview: RunReport = serde_json::from_slice(&preview_out.stdout)?;
    assert!(preview.preview);
    assert!(!preview_state.exists());
    let preview_plan = preview.plan.as_ref().ok_or("preview plan")?;
    assert!(
        preview_plan
            .items
            .iter()
            .any(|item| item.candidate.kind == CandidateKind::Issue)
    );
    assert!(
        preview_plan
            .items
            .iter()
            .any(|item| item.candidate.kind == CandidateKind::LinearIssue)
    );
    Ok(())
}

#[test]
fn combined_github_linear_and_bitbucket_config_validates_plans_and_evaluates_once() -> TestResult {
    let harness = Harness::new("all-three")?;
    let cfg_dir = harness.0.join("config");
    let cfg_path = Harness::write_config(
        &cfg_dir,
        r#"version = 1

[linear]
team = "ENG"
workspace = "work"

[contexts.work.repositories."acme-corp/gh-service"]
forge = "github"

[contexts.work.repositories."acme-corp/service"]
forge = "bitbucket"
"#,
    )?;
    let cfg_dir_str = cfg_dir.to_str().ok_or("cfg dir")?;
    let cfg_str = cfg_path.to_str().ok_or("cfg path")?;

    let validated = harness.run_bin(&["validate", "--config-dir", cfg_dir_str])?;
    assert!(
        validated.status.success(),
        "validate stderr={}",
        String::from_utf8_lossy(&validated.stderr)
    );

    let baseline = harness.run_pass(&["--config", cfg_str])?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert!(baseline.partial_errors.is_empty());
    let baseline_plan = baseline.plan.as_ref().ok_or("baseline plan")?;
    assert!(
        baseline_plan
            .items
            .iter()
            .any(|item| item.candidate.kind == CandidateKind::Issue
                && item.candidate.work_id == "acme-corp/gh-service#101")
    );
    assert!(
        baseline_plan
            .items
            .iter()
            .any(|item| item.candidate.kind == CandidateKind::LinearIssue
                && item.candidate.work_id == "ENG-42")
    );

    let state = StateStore::new(harness.0.join("state"), RunMode::DryRun)
        .load_state()?
        .ok_or("persisted state")?;
    assert!(state.adapter_memory(AdapterId::Github).is_some());
    assert!(state.adapter_memory(AdapterId::Linear).is_some());
    assert!(state.adapter_memory(AdapterId::Bitbucket).is_some());

    let github = harness.add_events_on_all_sources()?;
    harness.make_due()?;
    let diff = harness.run_pass(&["--config", cfg_str])?;
    assert_combined_diff_decisions(&harness, &diff)?;

    harness.make_due()?;
    let repeated = harness.run_pass(&["--config", cfg_str])?;
    assert!(
        repeated.partial_errors.is_empty(),
        "repeated partial_errors={:?}",
        repeated.partial_errors
    );
    assert_eq!(repeated.counters.events_detected, 0);
    assert_eq!(repeated.counters.decisions_created, 0);
    assert_eq!(repeated.pending_decisions.len(), 3);

    assert_preview_and_partial_isolation(&harness, cfg_str, github)
}

#[test]
fn single_source_github_and_linear_configs_behave_unchanged_and_linear_workspace_still_requires_team()
-> TestResult {
    let gh_harness = Harness::new("github-only")?;
    let gh_cfg = Harness::write_config(
        &gh_harness.0.join("cfg"),
        "version = 1\n[contexts.work.repositories.\"acme-corp/gh-service\"]\nforge = \"github\"\n",
    )?;
    let gh_report = gh_harness.run_pass(&["--config", gh_cfg.to_str().ok_or("cfg")?])?;
    assert_eq!(gh_report.status, RunStatus::BaselineInitialized);
    let gh_state = StateStore::new(gh_harness.0.join("state"), RunMode::DryRun)
        .load_state()?
        .ok_or("github state")?;
    assert!(gh_state.adapter_memory(AdapterId::Github).is_some());
    assert!(gh_state.adapter_memory(AdapterId::Linear).is_none());
    assert!(gh_state.adapter_memory(AdapterId::Bitbucket).is_none());
    assert!(gh_harness.0.join("gh-calls").exists());
    assert!(!gh_harness.0.join("linear-calls").exists());
    assert!(!gh_harness.0.join("bkt-calls").exists());

    let linear_harness = Harness::new("linear-only")?;
    let linear_cfg = Harness::write_config(
        &linear_harness.0.join("cfg"),
        "version = 1\n[linear]\nteam = \"ENG\"\nworkspace = \"work\"\n",
    )?;
    let linear_report =
        linear_harness.run_pass(&["--config", linear_cfg.to_str().ok_or("cfg")?])?;
    assert_eq!(linear_report.status, RunStatus::BaselineInitialized);
    let linear_state = StateStore::new(linear_harness.0.join("state"), RunMode::DryRun)
        .load_state()?
        .ok_or("linear state")?;
    assert!(linear_state.adapter_memory(AdapterId::Linear).is_some());
    assert!(linear_state.adapter_memory(AdapterId::Github).is_none());
    assert!(linear_state.adapter_memory(AdapterId::Bitbucket).is_none());
    assert!(linear_harness.0.join("linear-calls").exists());
    assert!(!linear_harness.0.join("gh-calls").exists());
    assert!(!linear_harness.0.join("bkt-calls").exists());

    let invalid_harness = Harness::new("invalid-linear-ws")?;
    let invalid_cfg = Harness::write_config(
        &invalid_harness.0.join("cfg"),
        "version = 1\n[linear]\nworkspace = \"work\"\n[contexts.work.repositories.\"acme-corp/gh-service\"]\nforge = \"github\"\n",
    )?;
    let failed = invalid_harness.run_bin(&[
        "run",
        "--dry-run",
        "--json",
        "--state-dir",
        invalid_harness.0.join("state").to_str().ok_or("state")?,
        "--config",
        invalid_cfg.to_str().ok_or("cfg")?,
    ])?;
    assert!(!failed.status.success());
    assert!(
        String::from_utf8_lossy(&failed.stderr)
            .contains("Linear workspace and assignee require a Linear team")
    );
    assert!(!invalid_harness.0.join("gh-calls").exists());
    assert!(!invalid_harness.0.join("linear-calls").exists());
    Ok(())
}
