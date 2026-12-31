#[path = "direct_review_resume/bounded.rs"]
mod bounded;
#[path = "direct_review_resume/continuation.rs"]
mod continuation;
#[path = "direct_review_resume/guards_and_relaunch.rs"]
mod guards_and_relaunch;
#[path = "direct_review_resume/unverified_submission.rs"]
mod unverified_submission;

use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_runtime::run::dispatch::DispatchConfig;
use agent_supervisor_store::store::DecisionId;
use serde_json::json;

use super::{
    review_support::{
        configure_review_workflow, finish_session, github_source_with_pr, offset_ts,
        park_review_decision, prompts_sent, publish_review_verdict, run_review_pass,
    },
    *,
};
use crate::dispatch::dispatch_support::{REPO, SHA};

const SHA_NEXT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn configure(h: &mut Harness) -> TestResult {
    configure_review_workflow(h, "", Some("codex"), 2)
}

fn set_reviewer(
    h: &mut Harness,
    reviewer: &str,
) -> Result<DispatchConfig, Box<dyn std::error::Error>> {
    let path = h.root.join("config.toml");
    let updated = fs::read_to_string(&path)?.replace("work-bot", reviewer);
    fs::write(path, updated)?;
    let mut config = h.config()?;
    for entry in config.repositories.values_mut() {
        entry.bot = Some(reviewer.to_owned());
        entry.user = Some(reviewer.to_owned());
    }
    for rule in h.policy.repositories.values_mut() {
        rule.user = Some(reviewer.to_owned());
    }
    config.configure_policy(&mut h.policy)?;
    Ok(config)
}

fn source_with_options(
    h: &Harness,
    head_sha: &str,
    requested_reviewers: &[&str],
    comment_authors: &[&str],
) -> Result<Source, Box<dyn std::error::Error>> {
    let comment_values: Vec<_> = comment_authors
        .iter()
        .enumerate()
        .map(|(idx, author)| {
            json!({
                "id": format!("comment-{}", idx + 1),
                "author": author,
                "created_at": "2026-12-15T14:25:00Z",
                "updated_at": "2026-12-15T14:25:00Z"
            })
        })
        .collect();
    github_source_with_pr(
        h,
        json!({
            "forge":"github", "repository":REPO, "number":7, "title":"Improve behavior",
            "state":"open", "is_draft":false, "head_sha":head_sha, "author":"contributor",
            "destination_branch":"develop", "updated_at":now()?.as_str(),
            "ci_runs":[], "reviews":[], "comments":comment_values, "threads":[], "tasks":[],
            "requested_reviewers": requested_reviewers,
        }),
    )
}

fn reach_question_at_attempt_limit(
    h: &mut Harness,
    source: &Source,
) -> Result<(DecisionId, WorkflowDispatcher<Commands>), Box<dyn std::error::Error>> {
    let id = park_review_decision(h, source, None, false)?;
    h.save_state()?;
    let disp = h.dispatcher()?;
    disp.commands.has_agent.set(false);

    assert_eq!(
        run_review_pass(h, source, &disp, 10)?.sent_decisions,
        vec![id.clone()]
    );
    finish_session(&disp, 1);
    run_review_pass(h, source, &disp, 12)?;
    let requeued = run_review_pass(h, source, &disp, 22)?;
    assert_eq!(requeued.sent_decisions, vec![id.clone()]);

    disp.commands
        .pane_output
        .set(Some("• Should the report use label A or label B?"));
    finish_session(&disp, 2);
    run_review_pass(h, source, &disp, 24)?;
    let parked = run_review_pass(h, source, &disp, 32)?;
    assert!(parked.sent_decisions.is_empty());
    let state = h.store.load_state()?.ok_or("state")?;
    let decision = state.active_decision(&id).ok_or("parked review")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    assert_eq!(
        decision
            .human_context()
            .and_then(|ctx| ctx.question.as_ref())
            .map(NonEmptyText::as_str),
        Some("Should the report use label A or label B?")
    );
    assert_eq!(
        state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("direct review")?
            .attempts,
        2
    );
    assert_eq!(prompts_sent(&disp).len(), 2);
    Ok((id, disp))
}
