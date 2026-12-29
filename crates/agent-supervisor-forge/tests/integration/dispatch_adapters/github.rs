use std::cell::Cell;

use agent_supervisor_forge::{
    WithdrawReviewOutcome,
    dispatch::{DispatchForgePort, GithubDispatchAdapter},
};
use serde_json::{Value, json};

use crate::support::{FULL_SHA, StubRunner, TestResult, repo};

fn github_pr_reviewers_payload(has_next_page: bool, nodes: &Value) -> Value {
    json!({
        "data": {
            "repository": {
                "nameWithOwner": "acme-corp/service",
                "pullRequest": {
                    "headRefOid": FULL_SHA,
                    "baseRefName": "develop",
                    "state": "OPEN",
                    "isDraft": false,
                    "author": { "login": "contributor" },
                    "reviewRequests": {
                        "pageInfo": { "hasNextPage": has_next_page },
                        "nodes": nodes
                    }
                }
            }
        }
    })
}

#[test]
fn github_adapter_skips_in_progress_logs_keeps_completed_logs_and_propagates_other_errors()
-> TestResult {
    let repo = repo()?;
    let runner = StubRunner::text_only(Box::new(|program, args| {
        assert_eq!(program, "gh");
        let job = args
            .windows(2)
            .find(|pair| pair.first().map(String::as_str) == Some("--job"))
            .and_then(|pair| pair.get(1))
            .map(String::as_str);
        match job {
            Some("101") => Ok("error[E0308]: mismatched types\n".to_owned()),
            Some("102") => Err(
                "gh rejected operation: run 42 is still in progress; logs will be available when it is complete\n"
                    .to_owned(),
            ),
            Some("103") => Err(
                "gh rejected operation: job 103 is still in progress; logs will be available when it is complete\n"
                    .to_owned(),
            ),
            Some("104") => {
                Err("gh rejected operation: HTTP 500: Internal Server Error".to_owned())
            }
            other => Err(format!("unexpected gh job: {other:?}")),
        }
    }));

    let adapter = GithubDispatchAdapter { commands: &runner };
    assert_eq!(
        adapter.view_failed_check_logs(
            &repo,
            "101",
            Some("https://github.com/acme-corp/service/actions/runs/42/job/101"),
        )?,
        Some("error[E0308]: mismatched types\n".to_owned())
    );
    assert_eq!(
        adapter.view_failed_check_logs(
            &repo,
            "102",
            Some("https://github.com/acme-corp/service/actions/runs/42/job/102"),
        )?,
        None
    );
    assert_eq!(
        adapter.view_failed_check_logs(
            &repo,
            "103",
            Some("https://github.com/acme-corp/service/actions/runs/42/job/103"),
        )?,
        None
    );
    let err = adapter
        .view_failed_check_logs(
            &repo,
            "104",
            Some("https://github.com/acme-corp/service/actions/runs/42/job/104"),
        )
        .err()
        .ok_or("expected non-in-progress gh error to remain fatal")?;
    assert!(err.contains("HTTP 500"), "{err}");

    let calls_before_non_actions = runner.calls.borrow().len();
    assert_eq!(
        adapter.view_failed_check_logs(&repo, "105", Some("https://ci.example.com/builds/99"))?,
        None
    );
    assert_eq!(adapter.view_failed_check_logs(&repo, "106", None)?, None);
    assert_eq!(runner.calls.borrow().len(), calls_before_non_actions);
    Ok(())
}

#[test]
fn github_dispatch_adapter_views_reviewers_detects_incomplete_and_withdraws_single_reviewer()
-> TestResult {
    let repo = repo()?;
    let call_idx = Cell::new(0usize);
    let runner = StubRunner::json_only(Box::new(move |program, args| {
        assert_eq!(program, "gh");
        if args.iter().any(|arg| arg == "DELETE") {
            return Ok(json!({"requested_reviewers":[{"login":"casey"}]}));
        }
        let current = call_idx.get();
        call_idx.set(current + 1);
        if current == 0 {
            Ok(github_pr_reviewers_payload(
                false,
                &json!([
                    { "requestedReviewer": { "__typename": "User", "login": "work-bot", "databaseId": 1001 } },
                    { "requestedReviewer": { "__typename": "User", "login": "casey", "databaseId": 2002 } },
                    { "requestedReviewer": { "__typename": "Team", "slug": "platform" } }
                ]),
            ))
        } else {
            Ok(github_pr_reviewers_payload(true, &json!([])))
        }
    }));
    let adapter = GithubDispatchAdapter { commands: &runner };
    let complete = adapter.view_pull_request_reviewers(&repo, 7)?;
    assert_eq!(complete.head_ref_oid.as_deref(), Some(FULL_SHA));
    assert!(complete.is_open && !complete.is_draft);
    let reviewers = complete.reviewers.ok_or("reviewers")?;
    assert_eq!(reviewers.len(), 3);
    assert_eq!(
        reviewers.first().and_then(|r| r.withdraw_login.as_deref()),
        Some("work-bot")
    );
    assert_eq!(
        reviewers.first().map(|r| r.aliases.as_slice()),
        Some(["work-bot".to_owned(), "1001".to_owned()].as_slice())
    );
    assert_eq!(
        reviewers.get(2).map(|r| r.aliases.as_slice()),
        Some(["team:platform".to_owned()].as_slice())
    );

    let truncated = adapter.view_pull_request_reviewers(&repo, 7)?;
    assert!(truncated.reviewers.is_none());

    assert_eq!(
        adapter.withdraw_review_request(&repo, 7, "work-bot")?,
        WithdrawReviewOutcome::Withdrawn
    );
    let calls = runner.calls.borrow();
    let delete_call = calls.last().ok_or("delete call")?;
    assert_eq!(
        delete_call.1,
        vec![
            "api",
            "--hostname",
            "github.com",
            "repos/acme-corp/service/pulls/7/requested_reviewers",
            "--method",
            "DELETE",
            "-f",
            "reviewers[]=work-bot",
        ]
    );
    Ok(())
}
