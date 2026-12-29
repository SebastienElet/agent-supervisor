use agent_supervisor_domain::{AdapterId, ErrorCode};
use agent_supervisor_runtime::run::{HerdrSource, run_pass_with_planning};
use agent_supervisor_store::store::DecisionId;

use super::*;

#[test]
fn ci_intervention_recheck_406_completes_dispatches_later_candidate_and_reevaluates_new_head()
-> TestResult {
    let (root, store, dispatcher, policies) =
        setup_step_log_env("bb-406-intervention", StepLog406Commands::default())?;

    let failed_bb = bb_step_adapter(
        FULL_SHA,
        STEP_UUID,
        "FAILED",
        "2026-12-16T11:00:00Z",
        "2026-12-16T11:00:00Z",
    )?;
    let empty_linear = empty_linear_adapter("2026-12-16T11:00:00Z")?;
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &dispatcher.commands,
        &[&failed_bb, &empty_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    insert_pending_step_intervention(
        &store,
        &failed_bb.result,
        "bb-ci-int-406",
        FULL_SHA,
        "CI intervention pending recheck",
        "2026-12-16T11:00:00Z",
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
    assert_eq!(dispatcher.commands.log_calls().len(), 1);
    let report_diag = pass1
        .partial_errors
        .iter()
        .find(|err| err.code().map(ErrorCode::as_str) == Some("ci_log_unavailable"))
        .ok_or("expected ci_log_unavailable partial error in intervention pass1")?;
    assert_sanitized_diagnostic(report_diag.message().as_str());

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
    assert!(dispatcher.commands.log_calls().is_empty());
    assert!(pass2.partial_errors.is_empty());

    dispatcher.commands.reset_session();
    SECOND_HEAD_SHA.clone_into(&mut dispatcher.commands.current_head.borrow_mut());
    let new_head_bb = bb_step_adapter(
        SECOND_HEAD_SHA,
        STEP_UUID,
        "FAILED",
        "2026-12-16T11:25:00Z",
        "2026-12-16T11:30:00Z",
    )?;
    let pass3 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:30:00Z")?,
        &dispatcher.commands,
        &[&new_head_bb, &ready_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(dispatcher.commands.log_calls().len(), 1);
    assert!(
        pass3
            .obsoleted_decisions
            .contains(&DecisionId::parse("bb-ci-int-406")?)
    );
    let state3 = store.load_state()?.ok_or("state after pass3")?;
    assert_eq!(state3.planning().ci_log_diagnostics.len(), 2);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn assert_metadata_failure_case(fail_head: bool) -> TestResult {
    let commands = StepLog406Commands::default();
    commands.fail_pr_head.set(fail_head);
    commands.fail_step_metadata.set(!fail_head);
    let (root, store, dispatcher, policies) = setup_step_log_env(
        if fail_head {
            "bb-meta-head-fail"
        } else {
            "bb-meta-step-fail"
        },
        commands,
    )?;

    let baseline_bb = bb_step_adapter(
        FULL_SHA,
        STEP_UUID,
        "SUCCESSFUL",
        "2026-12-16T11:00:00Z",
        "2026-12-16T11:00:00Z",
    )?;
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &dispatcher.commands,
        &[&baseline_bb],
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
    let result = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:10:00Z")?,
        &dispatcher.commands,
        &[&failed_bb],
        &Quota,
        &dispatcher,
        &policies,
    );
    assert!(result.is_err(), "metadata/head failure must fail closed");
    let mut live_state = store.load_state()?.ok_or("state")?;
    assert!(
        !live_state
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "ci_intervention")
    );
    assert!(live_state.planning().ci_attempts.is_empty());
    assert!(live_state.planning().ci_log_diagnostics.is_empty());

    let intervention = build_step_intervention(
        &failed_bb.result,
        "bb-ci-int-meta-fail",
        FULL_SHA,
        "CI intervention metadata guard",
        "2026-12-16T11:10:00Z",
    )?;
    live_state.set_live_adapters(std::slice::from_ref(&failed_bb.result));
    let eval = dispatcher.evaluate_ci_intervention(
        &intervention,
        &live_state,
        &EmptyHerdr.read_snapshot()?,
        &policies.planning,
        std::slice::from_ref(&intervention),
    );
    assert!(
        eval.is_err(),
        "intervention recheck metadata/head failure must fail closed"
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn failed_bitbucket_metadata_or_pr_head_reads_still_fail_closed() -> TestResult {
    assert_metadata_failure_case(false)?;
    assert_metadata_failure_case(true)
}
