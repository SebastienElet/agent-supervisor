use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use agent_supervisor_collect::{
    bitbucket::BitbucketConfig,
    linear::{LinearConfig, LinearError},
    polling::POLL_INTERVAL_CODE,
};
use agent_supervisor_domain::{
    AdapterResult, ErrorCode, NonEmptyText, PartialError, PartialErrorScope, RepositoryId,
    Timestamp,
};
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::{
    BitbucketAdapterSource, DisabledWakeupDispatcher, LinearAdapterSource, RunError, RunPolicies,
    preview_pass, run_pass_with_planning,
};
use agent_supervisor_store::store::{RunMode, StateStore};

use super::*;
use crate::dispatch::dispatch_support::harness::dispatcher_with;

fn assert_verification_error_blocks_dispatch(
    label: &str,
    t0: &Timestamp,
    t1: &Timestamp,
    first_call: Result<AdapterResult, RunError>,
    second_call: Result<AdapterResult, RunError>,
    expect_err: bool,
) -> TestResult {
    let root = temp_dir(&format!("verify-error-{label}"))?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = dispatcher_with(dispatch, DispatchFixtureCommands::default());
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };

    let adapter = SequenceLinearAdapter {
        results: RefCell::new(
            [Ok(linear_snapshot(0, t0.clone())?), first_call, second_call].into(),
        ),
    };

    run_pass_with_planning(
        &store,
        t0.clone(),
        &EmptyHerdr,
        &[&adapter],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let outcome = run_pass_with_planning(
        &store,
        t1.clone(),
        &EmptyHerdr,
        &[&adapter],
        &Quota,
        &dispatcher,
        &policies,
    );
    if expect_err {
        assert!(outcome.is_err(), "{label}: expected fatal error");
    } else {
        let report = outcome?;
        assert!(
            report.sent_decisions.is_empty(),
            "{label}: unsafe dispatch must be prevented"
        );
        let plan = report.plan.ok_or("plan")?;
        assert!(
            plan.selected().next().is_none(),
            "{label}: degraded verification must select nothing, got {:?}",
            plan.items
        );
    }
    assert!(
        dispatcher.commands.calls.borrow().is_empty(),
        "{label}: Herdr/forge must not be invoked on error"
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn real_adapter_errors_during_dispatch_verification_still_prevent_unsafe_dispatch() -> TestResult {
    let t0 = ts("2026-12-16T11:00:00Z")?;
    let t1 = ts("2026-12-16T11:02:00Z")?;

    let partial_degraded = linear_error_result(
        t1.clone(),
        vec![PartialError::new(
            PartialErrorScope::Adapter,
            Some(ErrorCode::parse("graphql_truncated")?),
            NonEmptyText::parse("Linear pagination failed")?,
        )],
    )?;
    let mixed_poll_and_error = linear_error_result(
        t1.clone(),
        vec![
            PartialError::new(
                PartialErrorScope::Adapter,
                Some(ErrorCode::parse(POLL_INTERVAL_CODE)?),
                NonEmptyText::parse("poll interval")?,
            ),
            PartialError::new(
                PartialErrorScope::Adapter,
                Some(ErrorCode::parse("linear_partial")?),
                NonEmptyText::parse("unexpected upstream failure")?,
            ),
        ],
    )?;

    for (label, first_call, second_call, expect_err) in [
        (
            "partial-adapter-error",
            Ok(linear_snapshot(0, t1.clone())?),
            Ok(partial_degraded.clone()),
            false,
        ),
        (
            "mixed-poll-and-real-error",
            Ok(linear_snapshot(0, t1.clone())?),
            Ok(mixed_poll_and_error),
            false,
        ),
        (
            "pre-existing-degraded-then-poll-interval",
            Ok(partial_degraded),
            Ok(linear_error_result(
                t1.clone(),
                vec![PartialError::new(
                    PartialErrorScope::Adapter,
                    Some(ErrorCode::parse(POLL_INTERVAL_CODE)?),
                    NonEmptyText::parse("poll interval")?,
                )],
            )?),
            false,
        ),
        (
            "fatal-transport-error",
            Ok(linear_snapshot(0, t1.clone())?),
            Err(RunError::Linear(LinearError::new("network timeout"))),
            true,
        ),
    ] {
        assert_verification_error_blocks_dispatch(
            label,
            &t0,
            &t1,
            first_call,
            second_call,
            expect_err,
        )?;
    }
    Ok(())
}

#[test]
fn poll_interval_skip_preserves_prior_scoped_bitbucket_partial_error() -> TestResult {
    let root = temp_dir("scoped-partial-poll-skip")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };

    let linear = LinearAdapterSource::new(
        LinearConfig::new("ACME".to_owned())?,
        CountingLinearTransport {
            body: linear_response_body_with_comments(0),
            calls: Rc::new(Cell::new(0)),
        },
    );
    let bb_baseline = bb_adapter_from("SUCCESSFUL", "SUCCESSFUL", 1)?;
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &EmptyHerdr,
        &[&bb_baseline, &linear],
        &Quota,
        &DisabledWakeupDispatcher,
        &policies,
    )?;

    let bb_failed_ci = bb_adapter_from("FAILED", "SUCCESSFUL", 1)?;
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:12:00Z")?,
        &EmptyHerdr,
        &[&bb_failed_ci, &linear],
        &Quota,
        &DisabledWakeupDispatcher,
        &policies,
    )?;

    let mut broken_pr = bitbucket_responses_json("FAILED", "SUCCESSFUL", 1);
    broken_pr
        .as_object_mut()
        .ok_or("responses object")?
        .remove("/repositories/acme-corp/service/pullrequests/42/comments?pagelen=100");
    let bb_partial_error = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?,
        StubBktTransport(broken_pr),
    );
    let report = preview_pass(
        &store,
        ts("2026-12-16T11:24:00Z")?,
        &EmptyHerdr,
        &[&bb_partial_error, &linear],
        &Quota,
        &policies,
    )?;
    let plan = report.plan.ok_or("plan")?;
    assert!(
        plan.items.iter().any(|item| {
            item.candidate.work_id == "pr:bitbucket:acme-corp/service#42"
                && item.reason == Reason::Degraded
        }),
        "pre-existing PR partial error must stay Degraded after poll_interval skip: {:?}",
        plan.items
    );
    assert!(
        plan.items
            .iter()
            .any(|item| item.candidate.work_id == "ACME-42" && item.reason == Reason::Selected),
        "healthy Linear ticket must still be Selected: {:?}",
        plan.items
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
