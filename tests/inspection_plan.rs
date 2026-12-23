use std::{error::Error, fs, process::Command};

#[test]
fn inspection_plans_empty_state_without_creating_files() -> Result<(), Box<dyn Error>> {
    let root = std::env::temp_dir().join(format!("supervisor-plan-view-{}", std::process::id()));
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--json", "--state-dir"])
        .arg(&root)
        .env_clear()
        .output()?;
    assert!(output.status.success());
    let status: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(status.pointer("/plan/items"), Some(&serde_json::json!([])));
    assert_eq!(
        status.pointer("/capacity/active/used"),
        Some(&serde_json::json!(0))
    );
    assert_eq!(
        status.pointer("/capacity/active/limit"),
        Some(&serde_json::json!(3))
    );
    assert!(!root.exists());
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["explain", "--state-dir"])
        .arg(&root)
        .env_clear()
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!root.exists());
    let _ = fs::remove_dir(&root);
    Ok(())
}

#[test]
fn planning_config_accepts_only_complete_weekday_windows() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_planning::wakeup::{WakeupPolicy, WindowTimezone};
    use agent_supervisor_runtime::plan::PlanPolicy;
    use serde_json::json;
    let default = PlanPolicy::default();
    assert_eq!(
        serde_json::from_value::<PlanPolicy>(serde_json::to_value(&default)?)?,
        default
    );
    let policy: PlanPolicy = serde_json::from_value(json!({
        "wakeup": {"window_start_hour": 9, "window_end_hour": 17}
    }))?;
    assert_eq!(
        policy.wakeup,
        WakeupPolicy::default().with_weekday_hours(9, 17)?
    );
    let unrestricted: WakeupPolicy = serde_json::from_value(json!({
        "timezone": "EuropeParis", "max_wakeups_per_hour": 2
    }))?;
    assert_eq!(
        unrestricted,
        WakeupPolicy::default()
            .with_timezone(WindowTimezone::EuropeParis)
            .with_max_wakeups_per_hour(2)?
    );
    assert_eq!(unrestricted.window_start_hour(), None);
    assert_eq!(unrestricted.window_end_hour(), None);
    for invalid in [
        json!({"window_start_hour": 9}),
        json!({"window_end_hour": 17}),
        json!({"window_start_hour": 17, "window_end_hour": 9}),
        json!({"window_start_hour": 9, "window_end_hour": 25}),
        json!({"window_start": 9}),
    ] {
        assert!(serde_json::from_value::<WakeupPolicy>(invalid).is_err());
    }
    Ok(())
}

#[test]
fn serialized_wakeup_policies_preserve_nondefault_guards_and_reject_invalid_values()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_planning::wakeup::{UtcOffset, WakeupPolicy, WindowTimezone};
    use serde_json::json;
    use std::time::Duration;
    let policy = WakeupPolicy::new(
        Duration::from_secs(30),
        Duration::from_mins(30),
        2,
        9,
        17,
        WindowTimezone::Fixed(UtcOffset::from_minutes(60)?),
    )?;
    let value = serde_json::to_value(policy)?;
    assert_eq!(
        serde_json::from_value::<WakeupPolicy>(value.clone())?,
        policy
    );
    for (field, invalid) in [
        ("max_wakeups_per_hour", json!(0)),
        ("window_end_hour", json!(25)),
        ("hourly_window", json!({"secs":0,"nanos":0})),
        ("timezone", json!({"Fixed":900})),
    ] {
        let mut value = value.clone();
        *value.get_mut(field).ok_or("policy field")? = invalid;
        assert!(
            serde_json::from_value::<WakeupPolicy>(value).is_err(),
            "accepted invalid {field}"
        );
    }
    Ok(())
}

#[test]
fn wakeup_counter_uses_the_same_distinct_rolling_window_as_the_guard() -> Result<(), Box<dyn Error>>
{
    use agent_supervisor_domain::Timestamp;
    use agent_supervisor_runtime::plan::{PlanPolicy, PlanSnapshot, plan};
    use agent_supervisor_store::planning::PlanState;
    let at = Timestamp::parse("2026-12-15T13:30:00Z")?;
    let state = PlanState {
        wakeups: vec![at.clone(), at, Timestamp::parse("2026-12-15T13:00:00Z")?],
        ..PlanState::default()
    };
    let result = plan(
        &PlanSnapshot {
            profile_routes: std::collections::BTreeMap::new(),
            unresolved_workflow_events: std::collections::BTreeMap::new(),
            candidates: Vec::new(),
            workload: Vec::new(),
            quota_used_percent: Some(20.0),
        },
        &PlanPolicy::default(),
        &state,
        &Timestamp::parse("2026-12-15T14:00:00Z")?,
    )?;
    assert_eq!(result.capacity.wakeups.used, 1);
    assert_eq!(result.capacity.wakeups.limit, 4);
    Ok(())
}
