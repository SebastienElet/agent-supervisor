use std::{error::Error, fs, process::Command};

use agent_supervisor_runtime::self_update::SelfUpdateStatus;
use serde_json::{Value, json};

use crate::cli_support::bin_command;

use super::{
    SelfUpdateCliEnv,
    lifecycle_guards::{
        verify_dirty_and_non_main_skips, verify_failed_rebuild_keeps_current_binary,
    },
};

#[test]
fn absent_setting_does_not_update_checkout_or_binary() -> Result<(), Box<dyn Error>> {
    let env = SelfUpdateCliEnv::new("absent")?;
    let before = env.checkout_head()?;
    let _remote = env.push_main("2.0.0", "println!(\"agent-supervisor 2.0.0-new\");")?;

    let report = env.run_pass_json()?;
    assert_eq!(report.self_update, None);
    assert_eq!(env.checkout_head()?, before);
    assert_eq!(
        env.run_installed_binary()?,
        "agent-supervisor 1.0.0-initial"
    );

    let status = env.status_json()?;
    assert_eq!(status.get("self_update"), Some(&Value::Null));
    Ok(())
}

#[test]
fn enabled_self_update_checks_updates_rebuilds_and_reports_failures_in_pass_status_and_top()
-> Result<(), Box<dyn Error>> {
    let env = SelfUpdateCliEnv::new("lifecycle")?;
    env.enable_self_update()?;

    let validate = env.cli(&[
        "validate",
        "--config-dir",
        env.config_dir.to_str().ok_or("config dir")?,
    ])?;
    assert!(
        validate.status.success(),
        "validate failed: {}",
        String::from_utf8_lossy(&validate.stderr)
    );

    let after_v2 = verify_up_to_date_and_rebuild(&env)?;
    verify_dirty_and_non_main_skips(&env, &after_v2)?;
    verify_failed_rebuild_keeps_current_binary(&env, &after_v2)?;
    Ok(())
}

fn verify_up_to_date_and_rebuild(env: &SelfUpdateCliEnv) -> Result<String, Box<dyn Error>> {
    let up_to_date = env.run_pass_json()?;
    let update = up_to_date
        .self_update
        .as_ref()
        .ok_or("expected self_update report")?;
    assert_eq!(update.status, SelfUpdateStatus::UpToDate, "{update:?}");
    assert_eq!(
        env.status_json()?.pointer("/self_update/status"),
        Some(&json!("up_to_date"))
    );

    let after_v2 = env.push_main("2.0.0", "println!(\"agent-supervisor 2.0.0-rebuilt\");")?;
    let updated = env.run_pass_json()?;
    let update = updated
        .self_update
        .as_ref()
        .ok_or("expected self_update report")?;
    assert_eq!(update.status, SelfUpdateStatus::Updated, "{update:?}");
    assert_eq!(update.to_commit.as_deref(), Some(after_v2.as_str()));
    assert_eq!(env.checkout_head()?, after_v2);
    let installed_bin = env.installed_bin.canonicalize()?;
    let next = Command::new(&installed_bin).arg("--version").output()?;
    assert!(next.status.success());
    assert_eq!(
        String::from_utf8(next.stdout)?.trim(),
        "agent-supervisor 2.0.0-rebuilt"
    );
    assert_eq!(update.binary_path.as_deref(), installed_bin.to_str());
    let backup = installed_bin.with_added_extension("self-update-backup");
    let previous = Command::new(&backup).arg("--version").output()?;
    assert!(previous.status.success());
    assert_eq!(
        previous.stdout,
        bin_command().arg("--version").output()?.stdout
    );
    fs::rename(backup, &installed_bin)?;
    assert_eq!(
        env.run_installed_binary()?,
        "agent-supervisor 2.0.0-rebuilt"
    );
    assert_eq!(
        env.status_json()?.pointer("/self_update/status"),
        Some(&json!("updated"))
    );
    let observations_view = env.top_snapshot("observations")?;
    assert!(
        observations_view.contains("Self-update"),
        "expected self-update row in observations view: {observations_view}"
    );
    Ok(after_v2)
}
