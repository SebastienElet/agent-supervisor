#[path = "pr_guards/ci_and_destination_scope.rs"]
mod ci_and_destination_scope;
#[path = "pr_guards/direct_review.rs"]
mod direct_review;
#[path = "pr_guards/merge_queue_recovery.rs"]
mod merge_queue_recovery;
#[path = "pr_guards/review_engine.rs"]
mod review_engine;
#[path = "pr_guards/review_reconciliation.rs"]
mod review_reconciliation;

use serde_json::json;

use super::{
    review_support::{
        configure_review_workflow, finish_session, github_source_with_pr, park_review_decision,
        publish_review_verdict, run_review_pass,
    },
    *,
};
use crate::dispatch::dispatch_support::{REPO, SHA};

const CI_SCOPE: &str = r#"
exclude_destination_branches = ["main", "staging"]
ci_fix_only_own_pull_requests = true
exclude_ci_check_keys = ["advisory"]
"#;

fn configure(h: &mut Harness, repo_settings: &str, profile: Option<&str>) -> TestResult {
    configure_review_workflow(h, repo_settings, profile, 2)
}

fn source(
    h: &Harness,
    destination: Option<&str>,
    author: &str,
    check: Option<&str>,
    review_requested: bool,
) -> Result<Source, Box<dyn std::error::Error>> {
    let ci_runs = check.map_or_else(Vec::new, |key| {
        vec![json!({"id":"10","name":key,"attempt":1,"status":"completed","conclusion":"failure","updated_at":null})]
    });
    github_source_with_pr(
        h,
        json!({
            "forge":"github", "repository":REPO, "number":7, "title":"Improve behavior",
            "state":"open", "is_draft":false, "head_sha":SHA, "author":author,
            "destination_branch":destination, "updated_at":now()?.as_str(),
            "ci_runs":ci_runs, "reviews":[], "comments":[], "threads":[], "tasks":[],
            "requested_reviewers": if review_requested { vec!["work-bot"] } else { vec![] },
        }),
    )
}

fn park_review(
    h: &mut Harness,
    source: &Source,
    question: Option<&str>,
) -> Result<agent_supervisor_store::store::DecisionId, Box<dyn std::error::Error>> {
    park_review_decision(h, source, question, true)
}

fn configure_detached_review_engine(h: &mut Harness) -> TestResult {
    configure(h, "", Some("codex"))?;
    let path = h.root.join("config.toml");
    let config = fs::read_to_string(&path)?
        .replace(
            "[workflows.ticket.steps.review]",
            "[workflows.review.steps.review]",
        )
        .replace(
            r#"workflows = ["ticket"]"#,
            r#"workflows = ["ticket", "review"]"#,
        );
    fs::write(
        path,
        format!(
            r#"{config}
[contexts.work.repositories."{REPO}".bots.work-bot.review]
workflow = "review"
reviewer = "work-bot"
checkout = "/tmp/review-checkout"
agent_home = "/tmp/review-agent"
tests = ["cargo", "test"]
"#
        ),
    )?;
    h.config()?.configure_policy(&mut h.policy)?;
    Ok(())
}
