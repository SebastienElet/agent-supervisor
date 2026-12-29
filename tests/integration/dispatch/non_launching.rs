use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::run_pass_with_planning;

use crate::fakes::StubCodexbar;

use super::{
    dispatch_support::{
        TestResult, WORK, now,
        scenario_fixtures::{NON_LAUNCH_WORK, NonLaunchingSetup, two_repo_non_launching_setup},
    },
    explain_text, top_view,
};

#[test]
fn non_launching_wait_and_human_steps_display_in_explain_and_queue_and_dispatch_next_repo()
-> TestResult {
    let quota = StubCodexbar::codex_eligible();
    for (action, expected_reason, expected_explanation) in [
        (
            "wait",
            Reason::WorkflowWait,
            "WAIT workflow step ticket.non_launch (wait)",
        ),
        (
            "human",
            Reason::WorkflowHuman,
            "HUMAN workflow step ticket.non_launch (human)",
        ),
    ] {
        let NonLaunchingSetup {
            h,
            source,
            dispatcher,
            policies,
        } = two_repo_non_launching_setup(action)?;
        let state_dir = h.root.join("state");
        let baseline_at = now()?;
        run_pass_with_planning(
            &h.store,
            baseline_at.clone(),
            &dispatcher.commands,
            &[&source],
            &quota,
            &dispatcher,
            &policies,
        )?;
        let baseline_stdout = explain_text(&state_dir, &baseline_at)?;
        assert!(
            baseline_stdout.contains(&format!("{NON_LAUNCH_WORK}: {expected_explanation}")),
            "{baseline_stdout}"
        );
        assert!(
            baseline_stdout.contains(&format!("{WORK}: READY")),
            "{baseline_stdout}"
        );

        let at = Timestamp::parse("2026-12-15T14:02:00Z")?;
        let report = run_pass_with_planning(
            &h.store,
            at.clone(),
            &dispatcher.commands,
            &[&source],
            &quota,
            &dispatcher,
            &policies,
        )?;
        let plan = report.plan.ok_or("plan")?;
        let non_launch = plan
            .items
            .iter()
            .find(|item| item.candidate.work_id == NON_LAUNCH_WORK)
            .ok_or("non-launch item")?;
        assert_eq!(non_launch.reason, expected_reason);
        assert_eq!(non_launch.explanation, expected_explanation);
        assert_eq!(report.sent_decisions.len(), 1);

        let explain_stdout = explain_text(&state_dir, &at)?;
        assert!(
            explain_stdout.contains(&format!("{NON_LAUNCH_WORK}: {expected_explanation}")),
            "{explain_stdout}"
        );

        let top_stdout = top_view(&state_dir, "queue", &at)?;
        assert!(top_stdout.contains(expected_explanation), "{top_stdout}");
    }
    Ok(())
}
