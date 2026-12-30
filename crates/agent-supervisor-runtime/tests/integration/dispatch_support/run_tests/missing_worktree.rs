use std::{fs, path::PathBuf};

use agent_supervisor_config::WorkflowForge;
use agent_supervisor_domain::{ErrorCode, NonEmptyText, PartialErrorScope, RepositoryId};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::{
    observations::Observations,
    run::{
        RunStatus,
        dispatch::{DispatchCommand, DispatchRepository},
    },
};
use agent_supervisor_store::store::DecisionStatus;
use serde_json::json;

use super::{
    dispatch_support::{
        REPO, TestResult,
        harness::{Harness, dispatcher_with, run_pass_at},
        minute_ts,
    },
    worktree_prep_support::{
        RealGitHerdr, dispatch_config_with_checkout, github_adapter_with_issues_and_prs, init_repo,
        issue_json, run_git, write_worktree_workflow_config,
    },
    *,
};

const OTHER_REPO: &str = "acme-corp/other";

struct MultiRepoCommands {
    inner: RealGitHerdr,
}

impl DispatchCommand for MultiRepoCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<serde_json::Value, RunError> {
        if program == "gh"
            && args.first().map(String::as_str) == Some("issue")
            && args.get(1).map(String::as_str) == Some("view")
        {
            self.inner
                .calls
                .borrow_mut()
                .push((program.to_owned(), args.to_vec()));
            let num: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1);
            let repo = args
                .windows(2)
                .find(|w| w.first().map(String::as_str) == Some("--repo"))
                .and_then(|w| w.get(1))
                .map_or(REPO, String::as_str);
            return Ok(json!({
                "number": num,
                "title": format!("Issue #{num}"),
                "body": format!("Body for {repo}#{num}"),
                "url": format!("https://github.com/{repo}/issues/{num}")
            }));
        }
        self.inner.run(program, args)
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.inner.run_text(program, args)
    }
}

fn setup_multi_repo_harness(
    h: &mut Harness,
    repo_a: PathBuf,
    repo_b: PathBuf,
) -> Result<agent_supervisor_runtime::run::dispatch::DispatchConfig, Box<dyn std::error::Error>> {
    write_worktree_workflow_config(h, 2, false, false)?;
    let config_path = h.root.join("config.toml");
    let updated = format!(
        "{}\n[contexts.work.repositories.\"{OTHER_REPO}\"]\nforge = \"github\"\n",
        fs::read_to_string(&config_path)?
    );
    fs::write(config_path, updated)?;
    h.policy.repositories.insert(
        RepositoryId::parse(OTHER_REPO)?,
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("work-bot".to_owned()),
            active_cap: None,
        },
    );
    let mut config = dispatch_config_with_checkout(h, repo_a)?;
    config.repositories.insert(
        RepositoryId::parse(OTHER_REPO)?,
        DispatchRepository {
            context: "work".to_owned(),
            forge: WorkflowForge::Github,
            bot: Some("work-bot".to_owned()),
            user: Some("work-bot".to_owned()),
            checkout: repo_b,
        },
    );
    Ok(config)
}

fn other_issue_json(
    h: &Harness,
    number: u64,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let mut issue = issue_json(h, number)?;
    *issue.get_mut("id").ok_or("id")? = json!(format!("other-issue-{number}"));
    *issue.get_mut("key").ok_or("key")? = json!(format!("{OTHER_REPO}#{number}"));
    *issue.get_mut("title").ok_or("title")? = json!(format!("Other ticket #{number}"));
    Ok(issue)
}

fn add_workspace(herdr: &RealGitHerdr, workspace_id: &str, checkout_path: PathBuf, status: &str) {
    herdr
        .state
        .borrow_mut()
        .workspaces
        .push(RealGitHerdr::workspace_entry(
            workspace_id,
            checkout_path,
            Some("codex"),
            status,
        ));
}

#[test]
fn missing_worktree_workspace_does_not_block_same_or_other_repo_dispatch_or_create_decisions()
-> TestResult {
    let mut h = Harness::new(false)?;
    let repo_a = h.root.join("repo-a");
    let repo_b = h.root.join("repo-b");
    let worktrees = h.root.join("worktrees");
    init_repo(&repo_a, Some(&format!("git@github.com:{REPO}.git")))?;
    init_repo(&repo_b, Some(&format!("git@github.com:{OTHER_REPO}.git")))?;
    let head = run_git(&repo_a, &["rev-parse", "HEAD"])?;

    let deleted_wt = worktrees.join("issue-417-deleted");
    run_git(
        &repo_a,
        &[
            "worktree",
            "add",
            "-b",
            "issue-417-deleted",
            &deleted_wt.to_string_lossy(),
        ],
    )?;
    run_git(
        &repo_a,
        &[
            "worktree",
            "remove",
            "--force",
            &deleted_wt.to_string_lossy(),
        ],
    )?;
    assert!(!deleted_wt.exists());

    let herdr = RealGitHerdr::new(worktrees, "issue-1-workflow", &head);
    add_workspace(&herdr, "w-stale-417", deleted_wt, "done");
    let config = setup_multi_repo_harness(&mut h, repo_a, repo_b)?;
    let dispatcher = dispatcher_with(config, MultiRepoCommands { inner: herdr });

    let source = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([issue_json(&h, 1)?, other_issue_json(&h, 2)?]),
        json!([]),
    )?);
    let baseline = run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands.inner,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);

    let pass1 = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands.inner,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(pass1.status, RunStatus::Evaluated);
    assert_eq!(pass1.sent_decisions.len(), 2);
    assert_eq!(pass1.counters.wakeups, 1);
    assert!(pass1.partial_errors.iter().any(|err| {
        err.code().map(ErrorCode::as_str) == Some("herdr_checkout_missing")
            && matches!(
                err.scope(),
                PartialErrorScope::HerdrWorkspace { workspace_id } if workspace_id.as_str() == "w-stale-417"
            )
            && err.message().as_str().contains("issue-417-deleted")
    }));

    let observations = Observations::load(h.store.paths())?;
    let last_obs = observations.passes.last().ok_or("pass observation")?;
    assert!(
        last_obs
            .errors
            .iter()
            .any(|code| code == "herdr_checkout_missing")
    );

    let state_after_pass1 = h.store.load_state()?.ok_or("state")?;
    let decision_count_after_pass1 = state_after_pass1.decisions().len();
    assert!(
        state_after_pass1
            .decisions()
            .iter()
            .all(|d| d.status() != DecisionStatus::Pending)
    );

    let pass2 = run_pass_at(
        &h,
        minute_ts(14, 4)?,
        &dispatcher.commands.inner,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(pass2.status, RunStatus::Evaluated);
    assert!(pass2.created_decisions.is_empty());
    assert_eq!(
        h.store.load_state()?.ok_or("state")?.decisions().len(),
        decision_count_after_pass1
    );
    Ok(())
}

#[test]
fn target_ticket_with_deleted_worktree_removed_from_git_creates_fresh_workspace() -> TestResult {
    let mut h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    let worktrees = h.root.join("worktrees");
    init_repo(&main_repo, Some(&format!("git@github.com:{REPO}.git")))?;
    let head = run_git(&main_repo, &["rev-parse", "HEAD"])?;
    write_worktree_workflow_config(&mut h, 1, false, false)?;

    let stale_wt = worktrees.join("stale-issue-1");
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "issue-1-old",
            &stale_wt.to_string_lossy(),
        ],
    )?;
    run_git(
        &main_repo,
        &["worktree", "remove", "--force", &stale_wt.to_string_lossy()],
    )?;
    assert!(!stale_wt.exists());

    let herdr = RealGitHerdr::new(worktrees, "issue-1-workflow", &head);
    add_workspace(&herdr, "w-stale-1", stale_wt, "done");
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, main_repo)?, herdr);
    let source = h.github_source()?;

    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    let pass = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(pass.status, RunStatus::Evaluated);
    assert_eq!(pass.sent_decisions.len(), 1);
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["worktree", "create"]),
        1
    );
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .all(|(prog, args)| {
                !(prog == "herdr"
                    && args.get(1).map(String::as_str) == Some("prompt")
                    && args.get(2).map(String::as_str) == Some("pane-w-stale-1"))
            }),
        "stale workspace pane must never receive a prompt"
    );
    assert!(
        pass.partial_errors
            .iter()
            .any(|err| err.code().map(ErrorCode::as_str) == Some("herdr_checkout_missing"))
    );
    Ok(())
}

#[test]
fn target_ticket_with_prunable_deleted_worktree_parks_without_prompt_or_unpark_loop() -> TestResult
{
    let mut h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    let worktrees = h.root.join("worktrees");
    init_repo(&main_repo, Some(&format!("git@github.com:{REPO}.git")))?;
    let head = run_git(&main_repo, &["rev-parse", "HEAD"])?;
    write_worktree_workflow_config(&mut h, 1, false, false)?;

    let deleted_wt = worktrees.join("issue-1-workflow");
    fs::create_dir_all(&worktrees)?;
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "issue-1-workflow",
            &deleted_wt.to_string_lossy(),
        ],
    )?;
    fs::remove_dir_all(&deleted_wt)?;
    assert!(!deleted_wt.exists());

    let herdr = RealGitHerdr::new(worktrees, "issue-1-workflow", &head);
    add_workspace(&herdr, "w-stale-1", deleted_wt, "done");
    let dispatcher = dispatcher_with(dispatch_config_with_checkout(&h, main_repo)?, herdr);
    let source = h.github_source()?;

    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    let pass1 = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(pass1.status, RunStatus::Evaluated);
    assert!(pass1.sent_decisions.is_empty());
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["agent", "prompt"]),
        0
    );
    assert!(
        pass1
            .partial_errors
            .iter()
            .any(|err| err.code().map(ErrorCode::as_str) == Some("herdr_checkout_missing"))
    );

    let state1 = h.store.load_state()?.ok_or("state")?;
    assert!(state1.planning().worktree_collisions.is_empty());
    let parked = state1
        .decisions()
        .iter()
        .find(|d| d.status() == DecisionStatus::AwaitingHuman)
        .ok_or("expected parked decision")?;
    let reason = parked
        .transitions()
        .last()
        .and_then(|t| t.reason())
        .map(NonEmptyText::as_str)
        .ok_or("reason")?;
    assert!(
        reason.starts_with("worktree preparation conflict: "),
        "{reason}"
    );
    assert!(reason.contains("missing checkout"), "{reason}");
    let transitions_after_pass1 = parked.transitions().len();

    let pass2 = run_pass_at(
        &h,
        minute_ts(14, 4)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    assert_eq!(pass2.status, RunStatus::Evaluated);
    assert!(pass2.sent_decisions.is_empty());
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["agent", "prompt"]),
        0
    );
    let state2 = h.store.load_state()?.ok_or("state")?;
    let still_parked = state2.find_decision(parked.id()).ok_or("decision")?;
    assert_eq!(still_parked.status(), DecisionStatus::AwaitingHuman);
    assert_eq!(still_parked.transitions().len(), transitions_after_pass1);
    Ok(())
}

#[test]
fn existing_checkouts_preserve_ambiguity_and_git_errors() -> TestResult {
    let mut h_amb = Harness::new(false)?;
    let main_amb = h_amb.root.join("repo");
    let wts_amb = h_amb.root.join("worktrees");
    init_repo(&main_amb, Some(&format!("git@github.com:{REPO}.git")))?;
    let head_amb = run_git(&main_amb, &["rev-parse", "HEAD"])?;
    write_worktree_workflow_config(&mut h_amb, 1, false, false)?;
    let amb_a = wts_amb.join("amb-a");
    let amb_b = wts_amb.join("amb-b");
    init_repo(&amb_a, Some(&format!("git@github.com:{REPO}.git")))?;
    run_git(&amb_a, &["checkout", "-b", "issue-1-workflow"])?;
    init_repo(&amb_b, Some(&format!("git@github.com:{REPO}.git")))?;
    run_git(&amb_b, &["checkout", "-b", "issue-1-workflow"])?;
    let herdr_amb = RealGitHerdr::new(wts_amb, "issue-1-workflow", &head_amb);
    add_workspace(&herdr_amb, "w-a", amb_a, "idle");
    add_workspace(&herdr_amb, "w-b", amb_b, "idle");
    let disp_amb = dispatcher_with(dispatch_config_with_checkout(&h_amb, main_amb)?, herdr_amb);
    let src_amb = h_amb.github_source()?;
    run_pass_at(
        &h_amb,
        minute_ts(14, 0)?,
        &disp_amb.commands,
        &[&src_amb],
        &disp_amb,
    )?;
    let amb_err = run_pass_at(
        &h_amb,
        minute_ts(14, 2)?,
        &disp_amb.commands,
        &[&src_amb],
        &disp_amb,
    )
    .err()
    .ok_or("expected ambiguity error")?;
    assert!(
        amb_err
            .to_string()
            .contains("ambiguous existing Herdr session"),
        "{amb_err}"
    );

    let mut h_git = Harness::new(false)?;
    let main_git = h_git.root.join("repo");
    let wts_git = h_git.root.join("worktrees");
    init_repo(&main_git, Some(&format!("git@github.com:{REPO}.git")))?;
    let head_git = run_git(&main_git, &["rev-parse", "HEAD"])?;
    write_worktree_workflow_config(&mut h_git, 1, false, false)?;
    let non_git = wts_git.join("not-a-repo");
    fs::create_dir_all(&non_git)?;
    let herdr_git = RealGitHerdr::new(wts_git, "issue-1-workflow", &head_git);
    add_workspace(&herdr_git, "w-non-git", non_git, "idle");
    let disp_git = dispatcher_with(dispatch_config_with_checkout(&h_git, main_git)?, herdr_git);
    let src_git = h_git.github_source()?;
    run_pass_at(
        &h_git,
        minute_ts(14, 0)?,
        &disp_git.commands,
        &[&src_git],
        &disp_git,
    )?;
    let git_err = run_pass_at(
        &h_git,
        minute_ts(14, 2)?,
        &disp_git.commands,
        &[&src_git],
        &disp_git,
    )
    .err()
    .ok_or("expected git error on existing non-git directory")?;
    assert!(
        matches!(git_err, RunError::WakeupDispatch { .. }),
        "{git_err}"
    );
    Ok(())
}

#[test]
fn recreated_checkout_becomes_discoverable_again_on_later_pass() -> TestResult {
    let mut h = Harness::new(false)?;
    let main_repo = h.root.join("repo");
    let worktrees = h.root.join("worktrees");
    init_repo(&main_repo, Some(&format!("git@github.com:{REPO}.git")))?;
    let head = run_git(&main_repo, &["rev-parse", "HEAD"])?;
    write_worktree_workflow_config(&mut h, 2, false, false)?;
    let recreated_wt = worktrees.join("issue-2-recreated");
    let herdr = RealGitHerdr::new(worktrees, "issue-1-workflow", &head);
    add_workspace(&herdr, "w-rec", recreated_wt.clone(), "idle");
    let config = dispatch_config_with_checkout(&h, main_repo)?;
    let dispatcher = dispatcher_with(config, herdr);

    let first_source = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([issue_json(&h, 1)?]),
        json!([]),
    )?);
    let both_source = Source(github_adapter_with_issues_and_prs(
        &h,
        json!([issue_json(&h, 1)?, issue_json(&h, 2)?]),
        json!([]),
    )?);
    run_pass_at(
        &h,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&first_source],
        &dispatcher,
    )?;

    let pass_missing = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&first_source],
        &dispatcher,
    )?;
    assert_eq!(pass_missing.status, RunStatus::Evaluated);
    assert_eq!(pass_missing.sent_decisions.len(), 1);
    assert!(
        pass_missing
            .partial_errors
            .iter()
            .any(|err| err.code().map(ErrorCode::as_str) == Some("herdr_checkout_missing"))
    );

    let create_count_before = dispatcher
        .commands
        .count_calls("herdr", &["worktree", "create"]);
    init_repo(&recreated_wt, Some(&format!("git@github.com:{REPO}.git")))?;
    run_git(&recreated_wt, &["checkout", "-b", "issue-2-workflow"])?;
    let pass_recreated = run_pass_at(
        &h,
        minute_ts(14, 14)?,
        &dispatcher.commands,
        &[&both_source],
        &dispatcher,
    )?;
    assert_eq!(pass_recreated.status, RunStatus::Evaluated);
    assert_eq!(pass_recreated.sent_decisions.len(), 1);
    assert!(
        pass_recreated.partial_errors.is_empty(),
        "{:?}",
        pass_recreated.partial_errors
    );
    assert_eq!(
        dispatcher
            .commands
            .count_calls("herdr", &["worktree", "create"]),
        create_count_before
    );
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(prog, args)| {
                prog == "herdr"
                    && args.get(1).map(String::as_str) == Some("prompt")
                    && args.get(2).map(String::as_str) == Some("pane-w-rec")
            })
    );
    Ok(())
}
