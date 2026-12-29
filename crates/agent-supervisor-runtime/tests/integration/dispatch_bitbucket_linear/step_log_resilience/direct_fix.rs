use agent_supervisor_domain::{AdapterId, ErrorCode};
use agent_supervisor_runtime::run::run_pass_with_planning;

use super::*;

#[test]
fn direct_ci_fix_406_records_sanitized_diagnostic_dispatches_later_candidate_and_stops_repeating()
-> TestResult {
    let (root, store, dispatcher, policies) =
        setup_step_log_env("bb-406-direct", StepLog406Commands::default())?;

    let baseline_bb = bb_step_adapter(
        FULL_SHA,
        STEP_UUID,
        "SUCCESSFUL",
        "2026-12-16T11:00:00Z",
        "2026-12-16T11:00:00Z",
    )?;
    let empty_linear = empty_linear_adapter("2026-12-16T11:00:00Z")?;
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &dispatcher.commands,
        &[&baseline_bb, &empty_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    let failed_bb = bb_step_adapter(
        FULL_SHA,
        STEP_UUID,
        "FAILED",
        "2026-12-16T11:05:00Z",
        "2026-12-16T11:10:00Z",
    )?;
    let ready_linear = StaticAdapter {
        id: AdapterId::Linear,
        result: linear_snapshot(0, ts("2026-12-16T11:10:00Z")?)?,
    };
    let pass1 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:10:00Z")?,
        &dispatcher.commands,
        &[&failed_bb, &ready_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    assert_eq!(pass1.sent_decisions.len(), 1);
    let log_calls = dispatcher.commands.log_calls();
    assert_eq!(log_calls.len(), 1);
    assert!(
        log_calls
            .first()
            .ok_or("expected log call")?
            .windows(2)
            .any(|pair| pair == ["--header", "Accept: */*"])
    );
    let prompt = dispatcher.commands.base.last_prompt().ok_or("prompt")?;
    assert!(prompt.contains("ACME-42") && !prompt.contains("Work on PR"));
    let report_diag = pass1
        .partial_errors
        .iter()
        .find(|err| err.code().map(ErrorCode::as_str) == Some("ci_log_unavailable"))
        .ok_or("expected ci_log_unavailable partial error in pass1")?;
    assert_sanitized_diagnostic(report_diag.message().as_str());

    let state1 = store.load_state()?.ok_or("state after pass1")?;
    assert!(state1.planning().ci_attempts.is_empty());
    assert_eq!(state1.planning().ci_log_diagnostics.len(), 1);
    for diagnostic in state1.planning().ci_log_diagnostics.values() {
        assert_sanitized_diagnostic(diagnostic);
    }
    let interventions: Vec<_> = state1
        .decisions()
        .iter()
        .filter(|decision| decision.kind().as_str() == "ci_intervention")
        .collect();
    assert_eq!(interventions.len(), 1);
    assert_sanitized_diagnostic(
        interventions
            .first()
            .ok_or("expected ci_intervention")?
            .summary()
            .as_str(),
    );
    let observations_json = serde_json::to_string(
        &store
            .load_observations::<serde_json::Value>()?
            .ok_or("expected observations")?,
    )?;
    for forbidden in [SECRET_TOKEN, SECRET_LOG_BODY, "Authorization", "Bearer"] {
        assert!(!observations_json.contains(forbidden));
    }

    dispatcher.commands.clear_calls();
    let pass2 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:20:00Z")?,
        &dispatcher.commands,
        &[&failed_bb, &ready_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert!(
        dispatcher.commands.log_calls().is_empty(),
        "unchanged pass2 must not repeat failing step log request"
    );
    assert!(pass2.partial_errors.is_empty());
    let state2 = store.load_state()?.ok_or("state after pass2")?;
    assert_eq!(
        state2
            .decisions()
            .iter()
            .filter(|decision| decision.kind().as_str() == "ci_intervention")
            .count(),
        1
    );

    dispatcher.commands.reset_session();
    dispatcher.commands.step_log_results.borrow_mut().insert(
        format!(
            "/repositories/{REPO}/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps/%7Bbbbbbbbb-cccc-dddd-eeee-ffffffffffff%7D/log"
        ),
        Ok("error[E0308]: mismatched types\n".to_owned()),
    );
    let new_step_bb = bb_step_adapter(
        FULL_SHA,
        SECOND_STEP_UUID,
        "FAILED",
        "2026-12-16T11:25:00Z",
        "2026-12-16T11:30:00Z",
    )?;
    let pass3 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:30:00Z")?,
        &dispatcher.commands,
        &[&new_step_bb, &ready_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(dispatcher.commands.log_calls().len(), 1);
    assert_eq!(pass3.sent_decisions.len(), 1);
    let state3 = store.load_state()?.ok_or("state after pass3")?;
    assert_eq!(
        state3.planning().ci_attempts.values().copied().sum::<u8>(),
        1
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
