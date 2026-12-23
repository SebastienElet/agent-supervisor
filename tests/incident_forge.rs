use agent_supervisor_domain::RepositoryId;
use agent_supervisor_runtime::incidents::{GithubIssues, IssueForge};
use agent_supervisor_runtime::run::{RunError, dispatch::DispatchCommand};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
};
type TestResult = Result<(), Box<dyn std::error::Error>>;
#[derive(Default)]
struct Commands {
    responses: RefCell<VecDeque<Value>>,
    calls: RefCell<Vec<Vec<String>>>,
    fail: Cell<bool>,
}
impl DispatchCommand for Commands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        assert_eq!(program, "gh");
        self.calls.borrow_mut().push(args.to_vec());
        if self.fail.get() {
            return Err(RunError::WakeupDispatch {
                message: "secret=synthetic-secret".into(),
            });
        }
        self.responses
            .borrow_mut()
            .pop_front()
            .ok_or_else(|| RunError::WakeupDispatch {
                message: "No fixture response".into(),
            })
    }
}
fn commands(responses: Vec<Value>) -> Commands {
    Commands {
        responses: RefCell::new(responses.into()),
        ..Commands::default()
    }
}
#[test]
fn marker_discovery_checks_issues_and_comments_including_closed_issues() -> TestResult {
    let target = RepositoryId::parse("acme-corp/harness")?;
    let marker = "<!-- supervisor-incident:neutral:publish -->";
    let issue = json!({"number":7,"id":70,"updated_at":"2026-01-01T00:00:00Z","body":marker});
    let cmd = commands(vec![
        json!([issue]),
        json!({"number":7,"body":"other occurrence"}),
        json!([{"id":71,"updated_at":"2026-01-01T00:01:00Z","body":marker}]),
    ]);
    let forge = GithubIssues { commands: &cmd };
    assert_eq!(
        forge
            .find_marker(&target, marker, None)?
            .ok_or("issue")?
            .issue,
        7
    );
    assert_eq!(
        forge
            .find_marker(&target, marker, Some(7))?
            .ok_or("comment")?
            .revision,
        "71:2026-01-01T00:01:00Z"
    );
    let calls = cmd.calls.borrow();
    assert!(
        calls
            .first()
            .ok_or("read")?
            .iter()
            .any(|arg| arg.contains("state=all"))
    );
    assert!(
        calls
            .last()
            .ok_or("read")?
            .iter()
            .any(|arg| arg.contains("issues/7/comments"))
    );
    Ok(())
}
#[test]
fn fingerprint_discovery_ignores_prs_and_refuses_ambiguous_or_malformed_results() -> TestResult {
    let target = RepositoryId::parse("acme-corp/harness")?;
    let issue = json!({"number":7,"state":"open","body":"<!-- supervisor-fingerprint:stable -->"});
    let mut pr = issue.clone();
    pr.as_object_mut()
        .ok_or("object")?
        .insert("pull_request".into(), json!({}));
    let cmd = commands(vec![
        json!([pr, issue.clone()]),
        json!([issue.clone(), issue]),
        json!([{"number":7}]),
        json!({"error":"partial"}),
    ]);
    let forge = GithubIssues { commands: &cmd };
    assert_eq!(forge.find_open(&target, "stable")?, Some(7));
    for _ in 0..3 {
        assert!(forge.find_open(&target, "stable").is_err());
    }
    Ok(())
}
#[test]
fn incomplete_pagination_refuses_and_transport_errors_never_expose_raw_output() -> TestResult {
    let target = RepositoryId::parse("acme-corp/harness")?;
    let cmd = commands(vec![Value::Array(vec![json!({"number":1,"body":""}); 100])]);
    let forge = GithubIssues { commands: &cmd };
    assert!(forge.find_open(&target, "stable").is_err());
    assert!(
        cmd.calls
            .borrow()
            .last()
            .ok_or("page")?
            .iter()
            .any(|arg| arg.ends_with("page=2"))
    );
    cmd.fail.set(true);
    let error = forge.find_open(&target, "stable").err().ok_or("error")?;
    assert!(!error.contains("synthetic-secret"));
    Ok(())
}

#[test]
fn a_marker_in_the_original_issue_also_prevents_a_duplicate_comment() -> TestResult {
    let target = RepositoryId::parse("acme-corp/harness")?;
    let marker = "<!-- supervisor-incident:neutral:publish -->";
    let cmd = commands(vec![
        json!({"number":7,"id":70,"updated_at":"2026-01-01T00:00:00Z","body":marker}),
        json!([]),
    ]);
    let forge = GithubIssues { commands: &cmd };
    assert_eq!(
        forge
            .find_marker(&target, marker, Some(7))?
            .ok_or("receipt")?
            .issue,
        7
    );
    Ok(())
}

#[test]
fn fix_memory_requires_a_complete_merge_in_the_original_target() -> TestResult {
    let target = RepositoryId::parse("acme-corp/harness")?;
    let valid = json!({"number":19,"merged":true,"merged_at":"2026-01-01T00:01:00Z","merge_commit_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","base":{"repo":{"full_name":"acme-corp/harness"}}});
    let cmd = commands(vec![valid.clone()]);
    let (merged_at, commit) = GithubIssues { commands: &cmd }.verify_merge(&target, 19)?;
    assert_eq!(merged_at.as_str(), "2026-01-01T00:01:00Z");
    assert_eq!(commit, "a".repeat(40));
    assert_eq!(
        *cmd.calls.borrow(),
        vec![vec![
            "api",
            "--hostname",
            "github.com",
            "repos/acme-corp/harness/pulls/19"
        ]]
    );
    for (pointer, value) in [
        ("/merged", json!(false)),
        ("/merged", Value::Null),
        ("/number", json!(20)),
        ("/merged_at", Value::Null),
        ("/merged_at", json!("invalid")),
        ("/merge_commit_sha", json!("")),
        ("/merge_commit_sha", json!("z".repeat(40))),
        ("/base/repo/full_name", json!("acme-corp/other")),
    ] {
        let mut pr = valid.clone();
        *pr.pointer_mut(pointer).ok_or("fixture")? = value;
        let cmd = commands(vec![pr]);
        assert!(
            GithubIssues { commands: &cmd }
                .verify_merge(&target, 19)
                .is_err(),
            "accepted {pointer}"
        );
    }
    let cmd = Commands::default();
    cmd.fail.set(true);
    let error = GithubIssues { commands: &cmd }
        .verify_merge(&target, 19)
        .err()
        .ok_or("error")?;
    assert!(!error.contains("synthetic-secret"));
    Ok(())
}
