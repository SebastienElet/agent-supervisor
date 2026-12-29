use agent_supervisor_forge::dispatch::{DispatchLinearPort, LinearDispatchAdapter};
use serde_json::json;

use crate::support::{StubRunner, TestResult};

#[test]
fn linear_adapter_reads_issue_passes_workspace_and_fails_closed_on_errors() -> TestResult {
    let runner = StubRunner::json_only(Box::new(|program, args| {
        assert_eq!(program, "linear");
        if args.iter().any(|arg| arg.contains("ACME-42")) {
            Ok(json!({
                "data": {
                    "issue": {
                        "identifier": "ACME-42",
                        "title": "Dispatch Linear tickets",
                        "description": "Implement Linear workflow dispatch",
                        "url": "https://linear.app/acme/issue/ACME-42"
                    }
                }
            }))
        } else if args.iter().any(|arg| arg.contains("ACME-ERR")) {
            Ok(json!({ "errors": [{ "message": "forbidden" }] }))
        } else {
            Ok(json!({ "data": { "issue": null } }))
        }
    }));

    let adapter = LinearDispatchAdapter {
        commands: &runner,
        workspace: Some("work"),
    };
    let issue = adapter.view_issue("ACME-42")?;
    assert_eq!(issue.title.as_deref(), Some("Dispatch Linear tickets"));
    assert_eq!(
        issue.body.as_deref(),
        Some("Implement Linear workflow dispatch")
    );
    assert_eq!(
        issue.body_text.as_deref(),
        Some("Implement Linear workflow dispatch")
    );
    assert_eq!(
        issue.url.as_deref(),
        Some("https://linear.app/acme/issue/ACME-42")
    );
    assert!(
        runner
            .calls
            .borrow()
            .first()
            .is_some_and(|(_, args)| args.windows(2).any(|pair| pair == ["--workspace", "work"]))
    );
    assert!(adapter.view_issue("ACME-ERR").is_err());
    assert!(adapter.view_issue("ACME-MISSING").is_err());
    assert!(adapter.view_issue("   ").is_err());
    Ok(())
}
