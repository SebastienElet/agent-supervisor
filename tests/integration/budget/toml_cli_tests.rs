use std::error::Error;

use agent_supervisor_planning::budget::BudgetBlockReason;
use serde_json::json;

use super::{assert_approx, toml_cli::CliBudgetEnv};

#[test]
fn cli_run_allows_high_and_unknown_grok_bot_usage_when_toml_limit_is_absent()
-> Result<(), Box<dyn Error>> {
    for (label, usage) in [("absent-high", Some(94.7)), ("absent-unknown", None)] {
        let env = CliBudgetEnv::new(label, "")?;
        env.set_grok_usage(usage)?;
        let baseline = env.run_report(&["run", "--dry-run"])?;
        assert_eq!(baseline.counters.wakeups, 0);

        env.append_comment("IC_ABSENT_1")?;
        let report = env.run_report(&["run", "--dry-run"])?;
        assert!(report.budget_deferral.is_none(), "{label}: {report:?}");
        assert_eq!(report.counters.wakeups, 1, "{label}: {report:?}");
    }
    Ok(())
}

#[test]
fn cli_run_tick_and_top_enforce_and_surface_configured_above_85_toml_limit()
-> Result<(), Box<dyn Error>> {
    let env = CliBudgetEnv::new(
        "configured-95",
        "[budget]\nmax_grok_bot_usage_percent = 95\n",
    )?;
    let _ = env.run_report(&["run", "--dry-run"])?;
    let _ = env.run_report(&["run", "--observation-only"])?;
    env.append_comment("IC_CONFIGURED_1")?;

    env.set_grok_usage(Some(95.0))?;
    let preview = env.run_report(&["tick", "--dry-run"])?;
    assert_eq!(
        preview.budget_deferral.as_ref().map(|d| d.reason),
        Some(BudgetBlockReason::GrokBotUsageExceeded)
    );
    assert_approx(
        preview
            .budget_deferral
            .as_ref()
            .ok_or("expected preview budget_deferral")?
            .grok_bot_limit_percent,
        95.0,
    );

    let deferred = env.run_report(&["run", "--dry-run"])?;
    assert_eq!(deferred.counters.wakeups, 0);
    assert_eq!(
        deferred.budget_deferral.as_ref().map(|d| d.reason),
        Some(BudgetBlockReason::GrokBotUsageExceeded)
    );
    let top_all = env.top_snapshot("all")?;
    assert!(
        top_all.contains("Supervisor pass") && top_all.contains("DEFERRED"),
        "expected top all view to surface DEFERRED pass:\n{top_all}"
    );
    assert_eq!(
        env.status_json()?.pointer("/last_attempt/deferred_by"),
        Some(&json!("grok_bot_usage_exceeded"))
    );

    env.set_grok_usage(None)?;
    let unknown = env.run_report(&["run", "--dry-run"])?;
    assert_eq!(unknown.counters.wakeups, 0);
    assert_eq!(
        unknown.budget_deferral.as_ref().map(|d| d.reason),
        Some(BudgetBlockReason::GrokBotUsageUnknown)
    );
    assert_eq!(
        env.status_json()?.pointer("/last_attempt/deferred_by"),
        Some(&json!("grok_bot_usage_unknown"))
    );

    env.set_grok_usage(Some(94.7))?;
    let delivered = env.run_report(&["run", "--dry-run"])?;
    assert!(delivered.budget_deferral.is_none(), "{delivered:?}");
    assert_eq!(delivered.counters.wakeups, 1, "{delivered:?}");
    Ok(())
}

#[test]
fn cli_run_accepts_limit_100_and_rejects_invalid_toml_limit() -> Result<(), Box<dyn Error>> {
    let env_100 = CliBudgetEnv::new(
        "configured-100",
        "[budget]\nmax_grok_bot_usage_percent = 100\n",
    )?;
    let _ = env_100.run_report(&["run", "--dry-run"])?;
    env_100.append_comment("IC_LIMIT_100")?;

    env_100.set_grok_usage(Some(100.0))?;
    let blocked = env_100.run_report(&["run", "--dry-run"])?;
    assert_eq!(
        blocked.budget_deferral.as_ref().map(|d| d.reason),
        Some(BudgetBlockReason::GrokBotUsageExceeded)
    );

    env_100.set_grok_usage(Some(99.9))?;
    let allowed = env_100.run_report(&["run", "--dry-run"])?;
    assert!(allowed.budget_deferral.is_none());
    assert_eq!(allowed.counters.wakeups, 1);

    let invalid = CliBudgetEnv::new(
        "invalid-105",
        "[budget]\nmax_grok_bot_usage_percent = 105\n",
    )?;
    let output = invalid.run_command(&["run", "--dry-run"])?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("max_grok_bot_usage_percent"));
    Ok(())
}
