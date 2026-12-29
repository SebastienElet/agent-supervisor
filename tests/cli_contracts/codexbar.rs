use agent_supervisor_process::{
    route::{
        CandidateStatus, CodexbarRunner, GuardWindow, Provider, SystemCodexbarRunner,
        route_with_provider_pools,
    },
    usage::{GrokBotUsageProbe, parse_grok_bot_usage, read_grok_bot_usage},
};
use serde_json::Value;

use crate::{TIMEOUT, TestResult, assert_helps, assert_invalid_flag_fails, opt_in, ptr_str};

#[test]
#[ignore = "opt-in: AGENT_SUPERVISOR_CONTRACT_TESTS=1"]
fn codexbar_usage_and_guard_contract() -> TestResult {
    if !opt_in() {
        return Ok(());
    }
    assert_helps(
        "codexbar",
        &[
            ("usage", "--provider --json"),
            ("guard", "--provider --window --min-remaining --json"),
        ],
    )?;
    assert_invalid_flag_fails("codexbar", "usage")?;

    let runner = SystemCodexbarRunner::new().with_timeout(TIMEOUT);
    let cursor = runner.run_usage(Provider::Cursor)?;
    assert_eq!(cursor.exit_code, Some(0));
    let _grok = parse_grok_bot_usage(&cursor.stdout)?;
    assert!(matches!(
        read_grok_bot_usage(&runner),
        GrokBotUsageProbe::Available(_)
    ));

    let decision = route_with_provider_pools(&runner, |_| true);
    assert_eq!(decision.evaluations.len(), 3);
    for eval in &decision.evaluations {
        assert_ne!(
            eval.status,
            CandidateStatus::Unavailable,
            "codexbar failed for `{}`: {:?}",
            eval.provider,
            eval.reason
        );
        assert!(!eval.windows.is_empty());
    }

    let guard = runner.run_guard(Provider::Codex, GuardWindow::Weekly)?;
    assert!(matches!(guard.exit_code, Some(0 | 1 | 69)));
    if matches!(guard.exit_code, Some(0 | 1)) {
        let payload: Value = serde_json::from_str(&guard.stdout)?;
        assert_eq!(ptr_str(&payload, "/provider")?, "codex");
        assert_eq!(ptr_str(&payload, "/window")?, "weekly");
        let _decision = ptr_str(&payload, "/decision")?;
        assert!(
            payload
                .get("remainingPercent")
                .and_then(Value::as_f64)
                .is_some()
        );
    }
    Ok(())
}
