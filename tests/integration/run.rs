use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Output,
};

use agent_supervisor_collect::github::DigestError;
use agent_supervisor_domain::{AdapterId, AdapterResult, ApiConsumption, Timestamp};
use agent_supervisor_process::route::Agent;
use agent_supervisor_runtime::run::{AdapterSource, RunError, RunReport, RunStatus};
use agent_supervisor_store::store::{RunMode, StateStore};

use crate::{
    cli_support::{assert_success_json, assert_success_utf8, bin_command},
    fakes::{
        CODEX_GUARD_OK, CODEX_USAGE_OK, GITHUB_COMPLETE_FIXTURE, HERDR_EMPTY_FIXTURE,
        RecordingDispatcher, StaticHerdr, StubCodexbar, ts,
    },
    github,
    scheduling::run_pass,
    support::write_executable,
    temp::TempDir,
    tools::{prepended_path, write_fake_codexbar},
};

mod inspection;

fn run_two_repos_cli(
    home: &Path,
    state_root: &Path,
    path_env: &str,
    extra_args: &[&str],
) -> Result<Output, Box<dyn Error>> {
    Ok(bin_command()
        .arg("run")
        .args(extra_args)
        .args([
            "--repo",
            "acme/service",
            "--repo",
            "acme/docs",
            "--state-dir",
        ])
        .arg(state_root)
        .env_clear()
        .env("HOME", home)
        .env("PATH", path_env)
        .output()?)
}

fn setup_fake_cli_env(root: &Path) -> Result<(PathBuf, PathBuf, PathBuf, String), Box<dyn Error>> {
    let bin_dir = root.join("bin");
    let state_root = root.join("state");
    fs::create_dir_all(&bin_dir)?;

    let herdr_log = root.join("herdr.log");
    let gh_fixture_file = root.join("gh_body.json");
    let herdr_fixture_file = root.join("herdr_snapshot.json");

    fs::write(&herdr_fixture_file, HERDR_EMPTY_FIXTURE)?;
    fs::write(
        &gh_fixture_file,
        github::response(GITHUB_COMPLETE_FIXTURE, "service")?.body,
    )?;
    let docs = root.join("gh_docs.json");
    fs::write(
        &docs,
        github::response(GITHUB_COMPLETE_FIXTURE, "docs")?.body,
    )?;

    write_executable(
        &bin_dir.join("herdr"),
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\ncat '{}'\n",
            herdr_log.display(),
            herdr_fixture_file.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("gh"),
        &format!(
            "#!/bin/sh\nprintf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\nif grep -q docs; then cat '{}'; else cat '{}'; fi\n",
            docs.display(),
            gh_fixture_file.display()
        ),
    )?;
    write_fake_codexbar(root, &bin_dir, CODEX_USAGE_OK, CODEX_GUARD_OK, None)?;
    Ok((
        state_root,
        herdr_log,
        gh_fixture_file,
        prepended_path(&bin_dir),
    ))
}

#[test]
fn cli_run_dry_run_and_live_switch_work_end_to_end_with_fake_binaries() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("run-cli-e2e")?;
    let (state_root, herdr_log, gh_fixture_file, path_env) = setup_fake_cli_env(tmp.path())?;

    let pass1_out =
        run_two_repos_cli(tmp.path(), &state_root, &path_env, &["--dry-run", "--json"])?;
    let report1: RunReport = assert_success_json(&pass1_out, "pass1")?;
    assert!(report1.partial_errors.is_empty());
    assert_eq!(report1.mode, RunMode::DryRun);
    assert_eq!(report1.status, RunStatus::BaselineInitialized);
    assert_eq!(report1.route.as_ref().map(|r| r.agent), Some(Agent::Codex));
    assert!(state_root.join("dry-run").join("state.sqlite3").exists());
    assert!(!state_root.join("state.sqlite3").exists());

    let mut modified_gh: serde_json::Value = serde_json::from_slice(&fs::read(&gh_fixture_file)?)?;
    let comments = modified_gh
        .pointer_mut("/data/r0/pullRequests/nodes/0/comments/nodes")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("expected comments array in fixture")?;
    comments.push(serde_json::json!({
        "id": "IC_NEW_DRY_RUN_COMMENT",
        "author": { "login": "reviewer" },
        "createdAt": "2026-12-15T14:05:00Z",
        "updatedAt": "2026-12-15T14:05:00Z"
    }));
    fs::write(&gh_fixture_file, serde_json::to_string(&modified_gh)?)?;

    let pass2_out =
        run_two_repos_cli(tmp.path(), &state_root, &path_env, &["--dry-run", "--json"])?;
    let report2: RunReport = assert_success_json(&pass2_out, "pass2")?;
    assert_eq!(report2.status, RunStatus::Evaluated);
    assert_eq!(report2.counters.events_detected, 1);
    assert_eq!(report2.counters.decisions_created, 1);
    assert_eq!(report2.counters.decisions_needed, 0);
    assert_eq!(report2.counters.wakeups, 0);
    assert!(!state_root.join("state.sqlite3").exists());

    let live_out = run_two_repos_cli(tmp.path(), &state_root, &path_env, &[])?;
    let summary = assert_success_utf8(&live_out, "live")?;
    assert!(summary.contains("run [live baseline_initialized]"));
    assert!(summary.contains("wakeups=0"));

    let live_state = StateStore::new(&state_root, RunMode::Live)
        .load_state()?
        .ok_or("expected live state.json")?;
    assert!(live_state.decisions().is_empty());
    assert!(live_state.history().is_empty());
    for line in fs::read_to_string(&herdr_log)?.lines() {
        assert_eq!(line.trim(), "api snapshot");
    }
    Ok(())
}

#[test]
fn cli_rejects_a_zero_timeout() -> Result<(), Box<dyn Error>> {
    let bad_timeout = bin_command()
        .args([
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--timeout-secs",
            "0",
        ])
        .output()?;
    assert_eq!(bad_timeout.status.code(), Some(1));
    assert!(bad_timeout.stdout.is_empty());
    assert!(!bad_timeout.stderr.is_empty());
    Ok(())
}

#[test]
fn health_keeps_http_status_but_never_copies_raw_error_bodies() -> Result<(), Box<dyn Error>> {
    struct Unauthorized;
    impl AdapterSource for Unauthorized {
        fn adapter_id(&self) -> AdapterId {
            AdapterId::Github
        }
        fn collect(
            &self,
            _: Option<&ApiConsumption>,
            _: Timestamp,
        ) -> Result<AdapterResult, RunError> {
            Err(RunError::Digest(DigestError::HttpStatus {
                status: 401,
                body: "synthetic-private-diagnostic".to_owned(),
            }))
        }
    }
    let tmp = TempDir::new("run-health-errors")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    assert!(
        run_pass(
            &store,
            ts("2026-12-15T14:00:00Z")?,
            &StaticHerdr::ok()?,
            &Unauthorized,
            &StubCodexbar::all_unavailable(),
            &RecordingDispatcher::accepting()
        )
        .is_err()
    );
    let observed = serde_json::to_string(
        &store
            .load_observations::<serde_json::Value>()?
            .ok_or("observations")?,
    )?;
    assert!(observed.contains("http_401"));
    assert!(!observed.contains("synthetic-private-diagnostic"));
    let output = bin_command()
        .args(["status", "--json", "--state-dir"])
        .arg(tmp.path())
        .env_clear()
        .output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("http_401"));
    Ok(())
}
