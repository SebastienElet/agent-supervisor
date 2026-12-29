use std::{error::Error, fs};

use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::usage::GROK_BOT_WINDOW_ID;
use agent_supervisor_runtime::run::RunReport;
use serde_json::Value;

use crate::{
    cli_support::{assert_success_json, bin_command},
    fakes::CURSOR_USAGE_OK,
    temp::TempDir,
    tools::write_standard_fake_tools,
};

mod toml_cli;
mod toml_cli_tests;

pub(crate) fn assert_approx(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "expected {expected}, got {actual}"
    );
}

pub(crate) fn cursor_fixture_with_grok_bot(used_percent: &Value) -> Result<String, Box<dyn Error>> {
    let mut parsed: Value = serde_json::from_str(CURSOR_USAGE_OK)?;
    let extras = parsed
        .as_array_mut()
        .and_then(|arr| arr.first_mut())
        .and_then(|entry| entry.get_mut("usage"))
        .and_then(|usage| usage.get_mut("extraRateWindows"))
        .and_then(Value::as_array_mut)
        .ok_or("cursor fixture missing extraRateWindows")?;
    for item in extras {
        if item.get("id").and_then(Value::as_str) == Some(GROK_BOT_WINDOW_ID) {
            let window = item
                .get_mut("window")
                .and_then(Value::as_object_mut)
                .ok_or("cursor-grok-bot missing window object")?;
            window.insert("usedPercent".to_owned(), used_percent.clone());
        }
    }
    Ok(serde_json::to_string(&parsed)?)
}

#[test]
fn cli_uses_configured_weekday_hours_in_run_and_preview() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("budget-cli-window")?;
    let state_dir = tmp.join("state");
    let tools = write_standard_fake_tools(tmp.path(), &tmp.join("bin"), false, None)?;
    let config = tmp.join("config.toml");
    let wakeup = WakeupPolicy::default().with_weekday_hours(9, 17)?;
    fs::write(
        &config,
        "version = 1\n[wakeup]\nwindow_start_hour = 9\nwindow_end_hour = 17\n",
    )?;
    for command in ["run", "tick"] {
        let out = bin_command()
            .args([
                command,
                "--dry-run",
                "--json",
                "--repo",
                "acme/service",
                "--config",
            ])
            .arg(&config)
            .arg("--state-dir")
            .arg(&state_dir)
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", &tools.path_env)
            .output()?;
        let report: RunReport = assert_success_json(&out, command)?;
        let input = report
            .plan
            .and_then(|plan| plan.input)
            .ok_or("plan input")?;
        assert_eq!(input.policy.wakeup, wakeup, "{command}");
    }
    Ok(())
}

#[test]
fn cli_run_validates_configurable_budget_cost_flags() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("budget-cli-flags")?;
    let state_dir = tmp.join("state");
    let tools = write_standard_fake_tools(tmp.path(), &tmp.join("bin"), false, None)?;

    for cost in ["0.04", "0.06", "0.09"] {
        let out = bin_command()
            .args([
                "run",
                "--dry-run",
                "--json",
                "--repo",
                "acme/service",
                "--wakeup-cost-percent",
                cost,
                "--morning-reports-cost-percent",
                "0.20",
                "--state-dir",
            ])
            .arg(&state_dir)
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", &tools.path_env)
            .output()?;
        let report: RunReport = assert_success_json(&out, &format!("cost={cost}"))?;
        assert_eq!(report.counters.wakeups, 0);
    }

    for args in [
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--wakeup-cost-percent",
            "0",
        ],
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--wakeup-cost-percent=-0.05",
        ],
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--wakeup-cost-percent",
            "NaN",
        ],
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--morning-reports-cost-percent",
            "150",
        ],
    ] {
        let out = bin_command().args(&args).output()?;
        assert_eq!(out.status.code(), Some(1), "expected exit 1 for {args:?}");
        assert!(out.stdout.is_empty());
        assert!(!out.stderr.is_empty());
    }
    Ok(())
}
