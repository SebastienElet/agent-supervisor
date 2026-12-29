#[path = "review_yield/defer_and_recheck.rs"]
mod defer_and_recheck;
#[path = "review_yield/overlap_and_withdraw.rs"]
mod overlap_and_withdraw;

use serde_json::{Value, json};

use super::{
    review_support::{
        configure_review_workflow, finish_session, github_source_with_pr, run_review_pass,
    },
    *,
};
use crate::dispatch::dispatch_support::{REPO, SHA};

fn configure_yield(h: &mut Harness, yield_setting: Option<&str>) -> TestResult {
    let repo_line = yield_setting
        .map(|mode| format!("review_yield = \"{mode}\""))
        .unwrap_or_default();
    configure_review_workflow(h, &repo_line, Some("codex"), 1, 1)
}

fn github_source_with_reviewers(
    h: &Harness,
    requested: Option<&[&str]>,
    assignments: Option<&Value>,
) -> Result<Source, Box<dyn std::error::Error>> {
    github_source_with_pr(
        h,
        json!({
            "forge": "github",
            "repository": REPO,
            "number": 7,
            "title": "Review target",
            "state": "open",
            "is_draft": false,
            "head_sha": SHA,
            "author": "contributor",
            "destination_branch": "develop",
            "updated_at": now()?.as_str(),
            "ci_runs": [],
            "reviews": [],
            "comments": [],
            "threads": [],
            "tasks": [],
            "requested_reviewers": requested,
            "reviewer_assignments": assignments,
        }),
    )
}

fn graphql_recheck(head: &str, has_next_page: bool, reviewers: &[Value]) -> Value {
    json!({
        "data": {
            "repository": {
                "nameWithOwner": REPO,
                "pullRequest": {
                    "headRefOid": head,
                    "baseRefName": "develop",
                    "state": "OPEN",
                    "isDraft": false,
                    "author": { "login": "contributor" },
                    "reviewRequests": {
                        "pageInfo": { "hasNextPage": has_next_page },
                        "nodes": reviewers
                    }
                }
            }
        }
    })
}

fn user_reviewer(login: &str, id: u64) -> Value {
    json!({
        "requestedReviewer": {
            "__typename": "User",
            "login": login,
            "databaseId": id
        }
    })
}

fn setup_review_yield(
    mode: Option<&str>,
    requested: Option<&[&str]>,
    assignments: Option<&Value>,
) -> Result<(Harness, Source, WorkflowDispatcher<Commands>), Box<dyn std::error::Error>> {
    let mut h = Harness::new(false)?;
    configure_yield(&mut h, mode)?;
    let source = github_source_with_reviewers(&h, requested, assignments)?;
    h.save_state()?;
    let disp = h.dispatcher()?;
    disp.commands.has_agent.set(false);
    Ok((h, source, disp))
}

fn has_review_prompt(disp: &WorkflowDispatcher<Commands>) -> bool {
    disp.commands
        .calls
        .borrow()
        .iter()
        .any(|(_, args)| args.iter().any(|arg| arg.contains("Review head")))
}

fn has_delete_call(disp: &WorkflowDispatcher<Commands>) -> bool {
    disp.commands
        .calls
        .borrow()
        .iter()
        .any(|(_, args)| args.iter().any(|arg| arg == "DELETE"))
}
