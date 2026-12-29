use agent_supervisor_domain::ErrorCode;

use super::*;

#[test]
fn github_actions_failed_job_logs_skip_in_progress_runs_use_completed_logs_and_record_other_errors()
-> TestResult {
    for (mode, log_result) in [
        (
            "in_progress_run",
            Err(
                "gh rejected operation: run 42 is still in progress; logs will be available when it is complete\n"
                    .to_owned(),
            ),
        ),
        (
            "completed_job_logs",
            Ok("error[E0308]: mismatched types\n".to_owned()),
        ),
        (
            "other_gh_error",
            Err("gh rejected operation: HTTP 500: Internal Server Error".to_owned()),
        ),
    ] {
        let mut h = Harness::new(true)?;
        configure_fix_ci_workflow(&h.root)?;
        h.config()?.configure_policy(&mut h.policy)?;
        let dispatcher = h.dispatcher()?;
        "Process exited with code 1".clone_into(&mut dispatcher.commands.evidence.borrow_mut());
        *dispatcher.commands.check_details_url.borrow_mut() =
            Some("https://github.com/acme-corp/service/actions/runs/42/job/99".to_owned());
        *dispatcher.commands.failed_job_logs.borrow_mut() = Some(log_result);
        let initial_adapter = initial_github_adapter(&h)?;
        run_in_progress_baseline(&h, &initial_adapter, &dispatcher)?;
        let (outcome, failing) = run_ci_failure_pass(&h, &initial_adapter, &dispatcher, 2)?;
        let expected_args = [
            "run",
            "view",
            "--repo",
            REPO,
            "--job",
            "99",
            "--log-failed",
        ];
        assert!(
            dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(prog, args)| prog == "gh" && args == &expected_args),
            "{mode}: expected gh run view --log-failed call"
        );
        match mode {
            "in_progress_run" => {
                let report = outcome?;
                assert!(report.sent_decisions.is_empty(), "{mode}");
                assert!(report.partial_errors.is_empty(), "{mode}");
                let follow_up = run_pass_at(
                    &h,
                    minute_ts(14, 4)?,
                    &dispatcher.commands,
                    &[&failing],
                    &dispatcher,
                )?;
                assert!(follow_up.sent_decisions.is_empty(), "{mode} follow-up");
                assert_eq!(dispatcher.commands.prompt_count(), 0, "{mode}");
            }
            "completed_job_logs" => assert_eq!(outcome?.sent_decisions.len(), 1, "{mode}"),
            _ => {
                let report = outcome?;
                assert!(report.sent_decisions.is_empty(), "{mode}");
                let diag = report
                    .partial_errors
                    .iter()
                    .find(|err| err.code().map(ErrorCode::as_str) == Some("ci_log_unavailable"))
                    .ok_or("expected ci_log_unavailable diagnostic for gh HTTP 500")?;
                assert!(
                    diag.message().as_str().contains("view_failed_check_logs")
                        && diag.message().as_str().contains("HTTP 500"),
                    "{mode}: {}",
                    diag.message()
                );
                assert_eq!(dispatcher.commands.prompt_count(), 0, "{mode}");
            }
        }
    }
    Ok(())
}
