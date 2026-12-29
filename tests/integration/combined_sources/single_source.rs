use agent_supervisor_domain::AdapterId;
use agent_supervisor_runtime::run::RunStatus;
use agent_supervisor_store::store::{RunMode, StateStore};

use super::{Harness, TestResult};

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
