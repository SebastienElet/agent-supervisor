use agent_supervisor_forge::{Bitbucket, Github};
use serde_json::json;

use crate::support::{
    SHA, StubCommands, TestResult, assert_publish_succeeds_and_privileged_writes_fail, verdict,
};

#[test]
fn github_adapter_enforces_revision_binding_and_rejects_mismatched_confirmation() -> TestResult {
    let commands = StubCommands::new(vec![
        json!({"commit_id": SHA, "state": "COMMENTED"}),
        json!({"commit_id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "state": "APPROVED"}),
        json!({"merged": false}),
    ]);
    let forge = Github {
        commands: &commands,
    };
    let evaluation = verdict()?;
    assert_publish_succeeds_and_privileged_writes_fail(&forge, &evaluation)
}

#[test]
fn bitbucket_adapter_allows_commit_comment_and_refuses_approve_or_merge() -> TestResult {
    let commands = StubCommands::new(vec![json!({"id": 42})]);
    let forge = Bitbucket {
        commands: &commands,
        context: "work",
    };
    let evaluation = verdict()?;
    assert_publish_succeeds_and_privileged_writes_fail(&forge, &evaluation)
}
