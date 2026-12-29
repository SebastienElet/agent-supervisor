use std::fs;

use super::*;
use agent_supervisor_domain::Permission;

#[test]
fn run_pass_recovers_from_pre_rename_state_and_observations_and_rewrites_canonically()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;

    let mut legacy_state: Value = serde_json::to_value(h.store.load_state()?.ok_or("state")?)?;
    let planning = legacy_state
        .get_mut("planning")
        .and_then(Value::as_object_mut)
        .ok_or("planning object")?;
    planning.remove("reviews");
    planning.insert(
        "pr_fixes".to_owned(),
        json!({
            "github:acme-corp/service#7": {
                "started": true,
                "evaluation": {
                    "head": "0123456789abcdef0123456789abcdef01234567",
                    "needs_fix": false,
                    "changes": "Checked PR feedback",
                    "tests": "cargo test --locked",
                    "caveats": "none"
                },
                "completed": ["publish"],
                "intent": "approve"
            }
        }),
    );

    let mut legacy_obs: Value = h.store.load_observations()?.ok_or("observations")?;
    let obs_state = legacy_obs
        .pointer_mut("/plan/input/state")
        .and_then(Value::as_object_mut)
        .ok_or("observations plan input state")?;
    obs_state.remove("reviews");
    obs_state.insert("pr_fixes".to_owned(), json!({}));

    fs::remove_file(h.store.paths().database_file())?;
    fs::write(
        h.store.paths().state_file(),
        serde_json::to_vec_pretty(&legacy_state)?,
    )?;
    fs::write(
        h.store.paths().observations_file(),
        serde_json::to_vec_pretty(&legacy_obs)?,
    )?;

    let report = h.pass(14, &source, &dispatcher)?;
    assert_eq!(report.status.as_str(), "evaluated");

    let persisted = h.store.load_state()?.ok_or("expected rewritten state")?;
    let review = persisted
        .planning()
        .reviews
        .get("github:acme-corp/service#7")
        .ok_or("expected migrated review progress to survive run pass")?;
    assert!(review.started);
    assert_eq!(review.completed, vec![Permission::Publish]);
    assert_eq!(review.intent.as_deref(), Some("approve"));

    let saved_state: Value = serde_json::to_value(&persisted)?;
    assert!(saved_state.pointer("/planning/pr_fixes").is_none());
    assert_eq!(
        saved_state
            .pointer("/planning/reviews/github:acme-corp~1service#7/intent")
            .and_then(Value::as_str),
        Some("approve")
    );

    let saved_obs: Value = h
        .store
        .load_observations()?
        .ok_or("expected observations")?;
    assert!(saved_obs.pointer("/plan/input/state/pr_fixes").is_none());
    assert!(saved_obs.pointer("/plan/input/state/reviews").is_some());

    Ok(())
}
