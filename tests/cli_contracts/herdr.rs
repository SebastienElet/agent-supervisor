use agent_supervisor_process::{
    command::SystemJsonCommandRunner,
    herdr::{
        HerdrCliAdapter, HerdrControlPort, HerdrWorkspacePort, SystemHerdrWorkspaceAdapter,
        parse_snapshot_str,
    },
};
use serde_json::Value;

use crate::{
    TIMEOUT, TestResult, assert_helps, assert_invalid_flag_fails, opt_in, ptr_array, ptr_str,
    run_words,
};

#[test]
#[ignore = "opt-in: AGENT_SUPERVISOR_CONTRACT_TESTS=1"]
fn herdr_workspace_close_and_command_flags_contract() -> TestResult {
    if !opt_in() {
        return Ok(());
    }
    let close_help = run_words("herdr", "workspace close --help")?;
    assert!(
        close_help
            .stdout
            .contains("Usage: herdr workspace close <workspace_id>")
    );
    assert!(!close_help.stdout.contains("--workspace"));
    assert_invalid_flag_fails("herdr", "workspace close")?;

    assert_helps(
        "herdr",
        &[
            (
                "pane read",
                "--source recent-unwrapped --lines --format text",
            ),
            (
                "worktree create",
                "--cwd --branch --base --label --no-focus",
            ),
            ("worktree open", "--cwd --branch --path --label --no-focus"),
            ("worktree remove", "--workspace"),
            ("agent start", "--kind --pane --timeout"),
            ("agent prompt", "--wait --until --timeout"),
            ("agent focus", "<target>"),
        ],
    )
}

#[test]
#[ignore = "opt-in: AGENT_SUPERVISOR_CONTRACT_TESTS=1"]
fn herdr_snapshot_json_contract() -> TestResult {
    if !opt_in() {
        return Ok(());
    }
    let output = run_words("herdr", "api snapshot")?;
    assert!(output.stderr.is_empty(), "stderr: {}", output.stderr);
    let raw: Value = serde_json::from_str(&output.stdout)?;
    assert_eq!(ptr_str(&raw, "/result/type")?, "session_snapshot");
    let _id = ptr_str(&raw, "/id")?;
    for field in ["workspaces", "tabs", "panes", "layouts", "agents"] {
        let _arr = ptr_array(&raw, &format!("/result/snapshot/{field}"))?;
    }

    let parsed = parse_snapshot_str(&output.stdout)?;
    assert!(parsed.protocol().get() >= 1);

    let runner = SystemJsonCommandRunner { timeout: TIMEOUT };
    let dispatch = HerdrCliAdapter { commands: &runner }.snapshot()?;
    let summaries = SystemHerdrWorkspaceAdapter { timeout: TIMEOUT }.list_workspaces()?;
    assert_eq!(
        u64::try_from(dispatch.workspaces.len())?,
        parsed.counters().workspaces
    );
    assert_eq!(
        u64::try_from(summaries.len())?,
        parsed.counters().workspaces
    );
    Ok(())
}
