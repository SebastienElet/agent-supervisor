use std::cell::RefCell;

use agent_supervisor_domain::RepositoryId;
use agent_supervisor_forge::dispatch::{
    BitbucketDispatchAdapter, DispatchForgePort, DispatchLinearPort, GithubDispatchAdapter,
    LinearDispatchAdapter,
};
use agent_supervisor_process::command::{JsonCommandRunner, TextCommandRunner};
use serde_json::{Value, json};

const FULL_SHA: &str = "a1b2c3d4e5f60123456789abcdef0123456789ab";
const SHORT_SHA: &str = "a1b2c3d4e5f6";

type JsonHandler = Box<dyn Fn(&str, &[String]) -> Result<Value, String>>;
type TextHandler = Box<dyn Fn(&str, &[String]) -> Result<String, String>>;

struct StubRunner {
    calls: RefCell<Vec<(String, Vec<String>)>>,
    json: JsonHandler,
    text: TextHandler,
}

impl JsonCommandRunner for StubRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, String> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        (self.json)(program, args)
    }
}

impl TextCommandRunner for StubRunner {
    fn run_text(&self, program: &str, args: &[String]) -> Result<String, String> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        (self.text)(program, args)
    }
}

#[test]
fn bitbucket_adapter_views_pr_resolves_abbreviated_sha_and_passes_context()
-> Result<(), Box<dyn std::error::Error>> {
    let repo = RepositoryId::parse("acme-corp/service")?;
    let runner = StubRunner {
        calls: RefCell::new(Vec::new()),
        json: Box::new(|program, args| {
            assert_eq!(program, "bkt");
            match args.get(1).map(String::as_str) {
                Some("/repositories/acme-corp/service/pullrequests/7") => Ok(json!({
                    "id": 7,
                    "title": "Fix Bitbucket dispatch",
                    "description": "Neutral PR description",
                    "links": { "html": { "href": "https://bitbucket.org/acme-corp/service/pull-requests/7" } },
                    "source": {
                        "commit": { "hash": SHORT_SHA },
                        "branch": { "name": "ACME-42-workflow" }
                    },
                    "destination": {
                        "branch": { "name": "main" },
                        "repository": { "full_name": "acme-corp/service" }
                    },
                    "author": { "uuid": "{work-bot}" }
                })),
                Some("/repositories/acme-corp/service/commit/a1b2c3d4e5f6") => Ok(json!({
                    "hash": FULL_SHA
                })),
                other => Err(format!("unexpected bkt path: {other:?}")),
            }
        }),
        text: Box::new(|_, _| Err("unexpected text call".to_owned())),
    };

    let adapter = BitbucketDispatchAdapter {
        commands: &runner,
        context: Some("work-bkt"),
    };
    let pr = adapter.view_pull_request(&repo, 7)?;
    assert_eq!(pr.number.as_deref(), Some("7"));
    assert_eq!(pr.title.as_deref(), Some("Fix Bitbucket dispatch"));
    assert_eq!(pr.body.as_deref(), Some("Neutral PR description"));
    assert_eq!(
        pr.url.as_deref(),
        Some("https://bitbucket.org/acme-corp/service/pull-requests/7")
    );
    assert_eq!(pr.head_ref_oid.as_deref(), Some(FULL_SHA));
    assert_eq!(pr.head_ref_name.as_deref(), Some("ACME-42-workflow"));
    assert_eq!(pr.base_ref_name.as_deref(), Some("main"));
    assert_eq!(pr.author.as_deref(), Some("{work-bot}"));
    assert!(runner.calls.borrow().iter().all(|(_, args)| {
        args.windows(2)
            .any(|pair| pair == ["--context", "work-bkt"])
    }));
    Ok(())
}

#[test]
fn bitbucket_adapter_reads_status_pipeline_step_and_step_logs_and_rejects_bad_inputs()
-> Result<(), Box<dyn std::error::Error>> {
    let repo = RepositoryId::parse("acme-corp/service")?;
    let runner = StubRunner {
        calls: RefCell::new(Vec::new()),
        json: Box::new(|_, args| match args.get(1).map(String::as_str) {
            Some(
                "/repositories/acme-corp/service/commit/a1b2c3d4e5f60123456789abcdef0123456789ab/statuses?pagelen=100",
            ) => Ok(json!({
                "values": [{
                    "key": "tests:unit",
                    "state": "FAILED",
                    "name": "Unit tests",
                    "description": "test failed: assertion mismatch",
                    "url": "https://ci.example.com/build/1"
                }]
            })),
            Some("/repositories/acme-corp/service/pipelines/%7Bpipe-1%7D") => Ok(json!({
                "target": { "commit": { "hash": FULL_SHA } },
                "state": { "name": "COMPLETED", "result": { "name": "FAILED" } }
            })),
            Some("/repositories/acme-corp/service/pipelines/%7Bpipe-1%7D/steps/%7Bstep-1%7D") => {
                Ok(json!({
                    "name": "Clippy",
                    "state": { "name": "COMPLETED", "result": { "name": "FAILED" } }
                }))
            }
            other => Err(format!("unexpected path: {other:?}")),
        }),
        text: Box::new(|_, args| match args.get(1).map(String::as_str) {
            Some(
                "/repositories/acme-corp/service/pipelines/%7Bpipe-1%7D/steps/%7Bstep-1%7D/log",
            ) => Ok("error[E0308]: mismatched types\n".to_owned()),
            other => Err(format!("unexpected text path: {other:?}")),
        }),
    };

    let adapter = BitbucketDispatchAdapter {
        commands: &runner,
        context: None,
    };
    let status = adapter.view_check_run(
        &repo,
        FULL_SHA,
        "status/tests%3Aunit/FAILED/2026-12-16T11%3A02%3A00Z",
    )?;
    assert_eq!(status.key.as_deref(), Some("tests:unit"));
    assert_eq!(status.head_sha.as_deref(), Some(FULL_SHA));
    assert_eq!(status.status.as_deref(), Some("completed"));
    assert_eq!(status.conclusion.as_deref(), Some("failure"));
    assert!(status.evidence.contains("assertion mismatch"));

    let missing_status = adapter.view_check_run(
        &repo,
        FULL_SHA,
        "status/absent/FAILED/2026-12-16T11%3A02%3A00Z",
    )?;
    assert!(missing_status.status.is_none());
    assert!(missing_status.key.is_none());
    let pipeline = adapter.view_check_run(&repo, FULL_SHA, "pipeline/%7Bpipe-1%7D/v1")?;
    assert_eq!(pipeline.key.as_deref(), Some("pipeline"));

    let step_id = "step/%7Bpipe-1%7D/%7Bstep-1%7D/2026-12-16T11%3A00%3A00Z";
    let step = adapter.view_check_run(&repo, FULL_SHA, step_id)?;
    assert_eq!(step.key.as_deref(), Some("Clippy"));
    assert_eq!(step.head_sha.as_deref(), Some(FULL_SHA));
    assert_eq!(step.status.as_deref(), Some("completed"));
    assert_eq!(step.conclusion.as_deref(), Some("failure"));

    let logs = adapter.view_failed_check_logs(&repo, step_id, None)?;
    assert_eq!(logs.as_deref(), Some("error[E0308]: mismatched types\n"));
    assert!(
        adapter
            .view_check_run(&repo, FULL_SHA, "invalid-check-id")
            .is_err()
    );
    assert!(
        adapter
            .view_check_run(&repo, FULL_SHA, "step/../%7Bstep-1%7D/v1")
            .is_err()
    );
    assert!(adapter.view_issue(&repo, "1").is_err());
    Ok(())
}

#[test]
fn bitbucket_step_log_request_sends_raw_accept_header_while_metadata_uses_defaults()
-> Result<(), Box<dyn std::error::Error>> {
    let repo = RepositoryId::parse("acme-corp/service")?;
    let step_id = "step/%7Bpipe-1%7D/%7Bstep-1%7D/2026-12-16T11%3A00%3A00Z";
    for context in [None, Some("work-bkt")] {
        let runner = StubRunner {
            calls: RefCell::new(Vec::new()),
            json: Box::new(|_, args| {
                assert!(
                    !args.iter().any(|arg| arg == "--header" || arg == "-H"),
                    "metadata call should keep default JSON Accept header: {args:?}"
                );
                match args.get(1).map(String::as_str) {
                    Some("/repositories/acme-corp/service/pipelines/%7Bpipe-1%7D") => Ok(json!({
                        "target": { "commit": { "hash": FULL_SHA } },
                        "state": { "name": "COMPLETED", "result": { "name": "FAILED" } }
                    })),
                    Some(
                        "/repositories/acme-corp/service/pipelines/%7Bpipe-1%7D/steps/%7Bstep-1%7D",
                    ) => Ok(json!({
                        "name": "Build",
                        "state": { "name": "COMPLETED", "result": { "name": "FAILED" } }
                    })),
                    other => Err(format!("unexpected path: {other:?}")),
                }
            }),
            text: Box::new(|program, args| {
                assert_eq!(program, "bkt");
                let has_raw_accept = args.windows(2).any(|pair| {
                    matches!(pair.first().map(String::as_str), Some("--header" | "-H"))
                        && pair.get(1).map(String::as_str) == Some("Accept: */*")
                });
                if !has_raw_accept {
                    return Err("bkt rejected operation: Error: 406 Not Acceptable".to_owned());
                }
                Ok("error[E0308]: mismatched types\n".to_owned())
            }),
        };

        let adapter = BitbucketDispatchAdapter {
            commands: &runner,
            context,
        };
        let step = adapter.view_check_run(&repo, FULL_SHA, step_id)?;
        assert_eq!(step.conclusion.as_deref(), Some("failure"));
        let logs = adapter.view_failed_check_logs(&repo, step_id, None)?;
        assert_eq!(logs.as_deref(), Some("error[E0308]: mismatched types\n"));
        if let Some(expected_context) = context {
            assert!(runner.calls.borrow().iter().all(|(_, args)| {
                args.windows(2)
                    .any(|pair| pair == ["--context", expected_context])
            }));
        }
    }
    Ok(())
}

#[test]
fn linear_adapter_reads_issue_passes_workspace_and_fails_closed_on_errors()
-> Result<(), Box<dyn std::error::Error>> {
    let runner = StubRunner {
        calls: RefCell::new(Vec::new()),
        json: Box::new(|program, args| {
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
        }),
        text: Box::new(|_, _| Err("unexpected text call".to_owned())),
    };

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

#[test]
fn github_adapter_skips_in_progress_logs_keeps_completed_logs_and_propagates_other_errors()
-> Result<(), Box<dyn std::error::Error>> {
    let repo = RepositoryId::parse("acme-corp/service")?;
    let runner = StubRunner {
        calls: RefCell::new(Vec::new()),
        json: Box::new(|_, _| Err("unexpected json call".to_owned())),
        text: Box::new(|program, args| {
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
        }),
    };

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
-> Result<(), Box<dyn std::error::Error>> {
    use agent_supervisor_forge::WithdrawReviewOutcome;

    let repo = RepositoryId::parse("acme-corp/service")?;
    let call_idx = std::cell::Cell::new(0usize);
    let runner = StubRunner {
        calls: RefCell::new(Vec::new()),
        json: Box::new(move |program, args| {
            assert_eq!(program, "gh");
            if args.iter().any(|arg| arg == "DELETE") {
                return Ok(json!({"requested_reviewers":[{"login":"casey"}]}));
            }
            let current = call_idx.get();
            call_idx.set(current + 1);
            if current == 0 {
                Ok(json!({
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
                                    "pageInfo": { "hasNextPage": false },
                                    "nodes": [
                                        { "requestedReviewer": { "__typename": "User", "login": "work-bot", "databaseId": 1001 } },
                                        { "requestedReviewer": { "__typename": "User", "login": "casey", "databaseId": 2002 } },
                                        { "requestedReviewer": { "__typename": "Team", "slug": "platform" } }
                                    ]
                                }
                            }
                        }
                    }
                }))
            } else {
                Ok(json!({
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
                                    "pageInfo": { "hasNextPage": true },
                                    "nodes": []
                                }
                            }
                        }
                    }
                }))
            }
        }),
        text: Box::new(|_, _| Err("unexpected text call".to_owned())),
    };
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

#[test]
fn bitbucket_dispatch_adapter_views_reviewers_and_refuses_unsafe_withdrawal_without_writing()
-> Result<(), Box<dyn std::error::Error>> {
    use agent_supervisor_forge::WithdrawReviewOutcome;

    let repo = RepositoryId::parse("acme-corp/service")?;
    let call_idx = std::cell::Cell::new(0usize);
    let runner = StubRunner {
        calls: RefCell::new(Vec::new()),
        json: Box::new(move |program, args| {
            assert_eq!(program, "bkt");
            assert!(args.windows(2).any(|pair| pair == ["--method", "GET"]));
            let current = call_idx.get();
            call_idx.set(current + 1);
            if current == 0 {
                Ok(json!({
                    "id": 7,
                    "state": "OPEN",
                    "draft": false,
                    "source": { "commit": { "hash": FULL_SHA } },
                    "destination": {
                        "branch": { "name": "develop" },
                        "repository": { "full_name": "acme-corp/service" }
                    },
                    "author": { "uuid": "{author-uuid}" },
                    "reviewers": [
                        { "uuid": "{bot-uuid}" },
                        { "uuid": "{casey-uuid}" }
                    ]
                }))
            } else {
                Ok(json!({
                    "id": 7,
                    "state": "OPEN",
                    "draft": false,
                    "source": { "commit": { "hash": FULL_SHA } },
                    "destination": {
                        "branch": { "name": "develop" },
                        "repository": { "full_name": "acme-corp/service" }
                    },
                    "author": { "uuid": "{author-uuid}" }
                }))
            }
        }),
        text: Box::new(|_, _| Err("unexpected text call".to_owned())),
    };
    let adapter = BitbucketDispatchAdapter {
        commands: &runner,
        context: Some("work-bkt"),
    };
    let complete = adapter.view_pull_request_reviewers(&repo, 7)?;
    let reviewers = complete.reviewers.ok_or("reviewers")?;
    assert_eq!(reviewers.len(), 2);
    assert_eq!(
        reviewers.first().map(|r| r.aliases.as_slice()),
        Some(["{bot-uuid}".to_owned()].as_slice())
    );
    assert_eq!(
        reviewers.get(1).map(|r| r.aliases.as_slice()),
        Some(["{casey-uuid}".to_owned()].as_slice())
    );

    let incomplete = adapter.view_pull_request_reviewers(&repo, 7)?;
    assert!(incomplete.reviewers.is_none());

    let calls_before = runner.calls.borrow().len();
    assert_eq!(
        adapter.withdraw_review_request(&repo, 7, "{bot-uuid}")?,
        WithdrawReviewOutcome::Unsupported
    );
    assert_eq!(
        runner.calls.borrow().len(),
        calls_before,
        "Bitbucket Cloud withdrawal must not issue any PUT/write request"
    );
    Ok(())
}
