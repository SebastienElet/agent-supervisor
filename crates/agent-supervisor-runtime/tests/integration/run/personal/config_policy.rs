use std::error::Error;

use agent_supervisor_runtime::{
    inspection::read_snapshot_at,
    observations::Observations,
    projection::{self, decision_rows, queue_rows},
    run::{DisabledWakeupDispatcher, run_pass_with_sources},
};
use agent_supervisor_store::store::{DecisionStatus, RunMode, StateStore};

use super::{
    super::{RecordingDispatcher, StaticHerdr, StubCodexbar, TempRoot, ts},
    codex_with_cursor_extra_window,
    config_policy_fixtures::{load_mixed_policy_config, mixed_forge_adapters},
};

fn assert_projected_policies(store: &StateStore, at: &str) -> Result<(), Box<dyn Error>> {
    let mut state = store.load_state()?.ok_or("state")?;
    let observations = Observations::load(store.paths())?;
    state.set_live_adapters(&observations.adapters);
    let rows = decision_rows(&state, store, &ts(at)?, &observations)?;
    let expected = [
        ("github:acme/gh-observe#1", true),
        ("github:acme/gh-dispatch#2", false),
        ("github:acme/bb-dispatch#9", true),
        ("bitbucket:acme/bb-dispatch#3", false),
        ("bitbucket:acme/bb-observe#4", true),
        ("linear:ENG-10", false),
        ("linear:ENG-20", true),
    ];
    for (reference, expected_obs) in expected {
        let row = rows
            .iter()
            .find(|row| row.sources.iter().any(|s| s.reference == reference))
            .ok_or(reference)?;
        assert_eq!(row.observation_only, expected_obs, "{reference}");
        assert_eq!(row.pending_blocker.is_some(), expected_obs, "{reference}");
    }

    let queue = queue_rows(&state, &rows);
    for (reference, expected_obs) in expected {
        let waiting = queue
            .iter()
            .find(|row| row.source.reference == reference)
            .map(|row| row.waiting_for.as_str());
        let expected_wait = if expected_obs {
            Some("observation only; no wake-up")
        } else {
            Some("supervisor: next eligible grouped wake-up")
        };
        assert_eq!(waiting, expected_wait, "{reference}");
    }

    let snapshot = read_snapshot_at(store, Some(at))?;
    let status_decisions = snapshot
        .status
        .get("decisions")
        .and_then(serde_json::Value::as_array)
        .ok_or("status decisions")?;
    for (reference, expected_obs) in expected {
        let entry = status_decisions
            .iter()
            .find(|entry| {
                entry
                    .get("sources")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|srcs| {
                        srcs.iter()
                            .any(|s| s.get("reference").and_then(|v| v.as_str()) == Some(reference))
                    })
            })
            .ok_or(reference)?;
        assert_eq!(
            entry.get("observation_only"),
            Some(&serde_json::json!(expected_obs)),
            "status {reference}"
        );
    }
    Ok(())
}

#[test]
fn projection_and_dispatch_follow_config_policy_regardless_of_forge_type()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("run", "policy-from-config")?;
    let policies = load_mixed_policy_config(tmp.path())?;
    let store = StateStore::new(tmp.join("state"), RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::all_unavailable();

    let t0 = "2026-12-15T14:00:00Z";
    let (gh_base, bb_base, lin_base) = mixed_forge_adapters(t0, t0, false)?;
    run_pass_with_sources(
        &store,
        ts(t0)?,
        &herdr,
        &[&gh_base, &bb_base, &lin_base],
        &codexbar,
        &DisabledWakeupDispatcher,
        &policies,
    )?;

    let t1 = "2026-12-15T14:02:00Z";
    let (gh_diff, bb_diff, lin_diff) = mixed_forge_adapters(t0, t1, true)?;
    let evaluated = run_pass_with_sources(
        &store,
        ts(t1)?,
        &herdr,
        &[&gh_diff, &bb_diff, &lin_diff],
        &codexbar,
        &DisabledWakeupDispatcher,
        &policies,
    )?;
    assert_eq!(evaluated.created_decisions.len(), 7);
    assert_eq!(evaluated.counters.decisions_needed, 3);
    assert_projected_policies(&store, t1)?;

    let dispatcher = RecordingDispatcher::accepting();
    let dispatch_codexbar = codex_with_cursor_extra_window();
    let wakeup_report = run_pass_with_sources(
        &store,
        ts("2026-12-15T14:04:00Z")?,
        &herdr,
        &[&gh_diff, &bb_diff, &lin_diff],
        &dispatch_codexbar,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(wakeup_report.sent_decisions.len(), 3);
    let mut final_state = store.load_state()?.ok_or("final state")?;
    let final_obs = Observations::load(store.paths())?;
    final_state.set_live_adapters(&final_obs.adapters);
    for decision in final_state.decisions() {
        let is_sent = decision.status() == DecisionStatus::Sent;
        let source_ref = projection::sources(decision, &final_state)
            .into_iter()
            .next()
            .map(|s| s.reference)
            .unwrap_or_default();
        let should_send = matches!(
            source_ref.as_str(),
            "github:acme/gh-dispatch#2" | "bitbucket:acme/bb-dispatch#3" | "linear:ENG-10"
        );
        assert_eq!(is_sent, should_send, "dispatch mismatch for {source_ref}");
    }
    Ok(())
}
