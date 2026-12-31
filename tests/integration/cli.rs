use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

#[test]
fn help_lists_the_supervisor_commands() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .arg("--help")
        .output()?;

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let help = String::from_utf8(output.stdout)?;
    for command in [
        "route",
        "digest",
        "run",
        "validate",
        "doctor",
        "setup",
        "resume-review",
    ] {
        assert!(
            help.lines()
                .any(|line| line.split_whitespace().next() == Some(command)),
            "{command} is missing from help: {help}"
        );
    }
    for removed in ["migrate", "incidents"] {
        assert!(
            !help
                .lines()
                .any(|line| line.split_whitespace().next() == Some(removed)),
            "removed legacy `{removed}` subcommand still listed in help: {help}"
        );
    }
    Ok(())
}

#[test]
fn removed_legacy_subcommands_are_rejected() -> Result<(), Box<dyn Error>> {
    for removed in ["migrate", "incidents"] {
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .arg(removed)
            .output()?;

        assert!(!output.status.success(), "{removed} should fail");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr)?;
        assert!(stderr.contains("unrecognized subcommand"), "{stderr}");
    }
    Ok(())
}

#[test]
fn validate_accepts_env_backed_webhook_and_self_update_alongside_archived_backups()
-> Result<(), Box<dyn Error>> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "supervisor-cli-validate-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let cfg = root.join("config");
    fs::create_dir_all(&cfg)?;
    let _cleanup = TempDirGuard(root);

    fs::write(
        cfg.join("sources.toml.migrated-20261225-config"),
        "github_repos = []\n",
    )?;
    fs::write(
        cfg.join("config.toml"),
        r#"version = 1

[self_update]
enabled = true

[webhook]
url_env = "AGENT_SUPERVISOR_WEBHOOK_URL"
secret_env = "AGENT_SUPERVISOR_WEBHOOK_SECRET"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
"#,
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["validate", "--config-dir", cfg.to_str().ok_or("path")?])
        .env_clear()
        .output()?;

    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8(output.stdout)?.contains("valid"));
    Ok(())
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn run_help_exposes_dry_run_and_json_flags() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["run", "--help"])
        .output()?;

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let help = String::from_utf8(output.stdout)?;
    for flag in ["--dry-run", "--json", "--repo", "--state-dir"] {
        assert!(
            help.contains(flag),
            "{flag} is missing from `run --help`: {help}"
        );
    }
    Ok(())
}

#[test]
fn doctor_and_setup_help_expose_key_flags() -> Result<(), Box<dyn Error>> {
    let doctor_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["doctor", "--help"])
        .output()?;
    assert!(doctor_out.status.success());
    assert!(doctor_out.stderr.is_empty());
    let doctor_help = String::from_utf8(doctor_out.stdout)?;
    for flag in [
        "--config-dir",
        "--config",
        "--state-dir",
        "--timeout-secs",
        "--json",
    ] {
        assert!(
            doctor_help.contains(flag),
            "{flag} is missing from `doctor --help`: {doctor_help}"
        );
    }

    let setup_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["setup", "--help"])
        .output()?;
    assert!(setup_out.status.success());
    assert!(setup_out.stderr.is_empty());
    let setup_help = String::from_utf8(setup_out.stdout)?;
    for flag in [
        "--config-dir",
        "--state-dir",
        "--repo",
        "--bitbucket-repo",
        "--bitbucket-discover",
        "--bkt-context",
        "--linear-team",
        "--linear-workspace",
        "--linear-assignee-id",
        "--linear-discover",
        "--context",
        "--policy",
        "--user",
        "--checkout",
        "--force",
        "--dry-run",
        "--install-service",
        "--service-dir",
        "--no-doctor",
        "--timeout-secs",
        "--json",
    ] {
        assert!(
            setup_help.contains(flag),
            "{flag} is missing from `setup --help`: {setup_help}"
        );
    }
    Ok(())
}

#[test]
fn version_reports_package_version_and_explicit_build_identity() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .arg("--version")
        .env_clear()
        .output()?;

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let version = String::from_utf8(output.stdout)?;
    assert!(version.contains(env!("CARGO_PKG_VERSION")), "{version}");
    assert!(version.contains("(build "), "{version}");
    Ok(())
}

fn seed_parked_review_state(
    store: &agent_supervisor_store::store::StateStore,
    id: &agent_supervisor_store::store::DecisionId,
) -> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{EventId, NonEmptyText, Timestamp};
    use agent_supervisor_store::{
        control,
        planning::DirectReview,
        store::{
            DecisionKind, DecisionRecord, DeliveryChannel, HumanDecisionContext, MachineState,
            RunLockAcquisition, RunMode,
        },
    };

    let ts = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let event: EventId =
        "github:acme-corp/service#7:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?;
    let mut state = MachineState::empty(RunMode::Live, ts.clone());
    state.insert_pending_decision(DecisionRecord::new_pending(
        id.clone(),
        DecisionKind::parse("review_requested")?,
        vec![event.clone()],
        NonEmptyText::parse("Review requested")?,
        ts.clone(),
    )?)?;
    state.mark_decision_sent_via(id, ts.clone(), DeliveryChannel::Direct)?;
    state.await_decision_human(
        id,
        ts,
        NonEmptyText::parse(control::REVIEWER_QUESTION_WAIT_REASON)?,
    )?;
    state.set_decision_human_context(
        id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("github:acme-corp/service#7")?,
            question: Some(NonEmptyText::parse("Label A or B?")?),
            explicit: false,
        },
    )?;
    state.planning_mut().direct_reviews.insert(
        event,
        DirectReview {
            reviewer: "work-bot".to_owned(),
            attempts: 2,
            step_result: "steps.ticket.review.result".to_owned(),
            verdict_observed: false,
            recovery_attempts: 0,
            continuation: None,
            stopped: None,
            disposition: None,
        },
    );
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

#[test]
fn resume_review_cli_records_idempotent_continuation_and_rejects_invalid_targets()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_store::store::{DecisionId, RunMode, StateStore};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "supervisor-cli-resume-review-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _cleanup = TempDirGuard(root.clone());

    let store = StateStore::new(&root, RunMode::Live);
    let id = DecisionId::parse("review-cli-1")?;
    seed_parked_review_state(&store, &id)?;

    let state_dir = root.to_str().ok_or("state dir")?;
    for _ in 0..2 {
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([
                "resume-review",
                "--state-dir",
                state_dir,
                "--decision",
                id.as_str(),
                "--answer",
                "Use label A (comment #42)",
            ])
            .output()?;
        assert!(
            output.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8(output.stdout)?.contains("Direct review continuation saved"));
    }
    assert!(store.paths().review_continuation_path(&id).exists());

    let conflict = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "resume-review",
            "--state-dir",
            state_dir,
            "--decision",
            id.as_str(),
            "--answer",
            "Use label B",
        ])
        .output()?;
    assert!(!conflict.status.success());

    let missing = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "resume-review",
            "--state-dir",
            state_dir,
            "--decision",
            "missing-decision",
            "--answer",
            "Use label A",
        ])
        .output()?;
    assert!(!missing.status.success());
    Ok(())
}
