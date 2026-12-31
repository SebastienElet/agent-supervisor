use std::collections::BTreeSet;

use agent_supervisor_runtime::{
    naming::{MAX_AGENT_NAME_START_ATTEMPTS, is_valid_herdr_agent_name},
    run::dispatch::Execution,
};
use serde_json::json;

use super::{
    dispatch_support::{REPO, SHA, harness::dispatcher_with},
    *,
};

fn create_session_with_state(
    id: &str,
    work: &str,
) -> Result<(Commands, std::path::PathBuf), Box<dyn std::error::Error>> {
    let mut h = Harness::new(work != WORK)?;
    id.clone_into(&mut h.candidate.id);
    work.clone_into(&mut h.candidate.work_id);
    let state_dir = h.store.paths().root().to_path_buf();
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    let lock = h.lock()?;
    h.dispatch_once(&lock, &dispatcher)?;
    Ok((dispatcher.commands, state_dir))
}

fn create_session(id: &str, work: &str) -> Result<Commands, Box<dyn std::error::Error>> {
    Ok(create_session_with_state(id, work)?.0)
}

fn failed_launch(commands: Commands) -> Result<(Commands, String), Box<dyn std::error::Error>> {
    let mut h = Harness::new(false)?;
    commands.has_agent.set(false);
    let dispatcher = dispatcher_with(h.config()?, commands);
    let lock = h.lock()?;
    let error = h
        .dispatch_once(&lock, &dispatcher)
        .err()
        .ok_or("expected launch failure")?;
    assert_eq!(dispatcher.commands.prompt_count(), 0);
    Ok((dispatcher.commands, error.to_string()))
}

fn opened_worktree_commands() -> Commands {
    let commands = Commands {
        worktrees: "worktree /tmp/task checkout\0HEAD abc\0branch refs/heads/issue-1-workflow\0\0"
            .to_owned(),
        creation: json!({"result":{"type":"worktree_opened","workspace":{"workspace_id":"w1"},"root_pane":{"pane_id":"pane-1"}}}),
        ..Commands::default()
    };
    commands.exists.set(false);
    commands
}

fn started_agent_names(commands: &Commands) -> Vec<String> {
    commands
        .calls
        .borrow()
        .iter()
        .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "start"))
        .filter_map(|(_, args)| args.get(2).cloned())
        .collect()
}

#[test]
fn agent_names_are_readable_for_issues_prs_tickets_and_fallbacks() -> TestResult {
    for (work, expected) in [
        (WORK, "issue-1"),
        ("pr:github:owner/dotfiles#988", "pr-988"),
        ("pr:bitbucket:workspace/service#42", "pr-42"),
        ("POL-640", "pol-640"),
        ("owner/", "work"),
        ("owner/repo#", "work"),
    ] {
        let commands = create_session("launch-1", work)?;
        let names = started_agent_names(&commands);
        let name = names.first().ok_or("agent name")?;
        assert_eq!(name, expected, "work={work}");
        assert!(!name.starts_with("work-bot-"), "{name}");
        assert!(is_valid_herdr_agent_name(name), "{name}");
    }
    for invalid in ["CI:123/Å", ""] {
        assert!(create_session(invalid, WORK).is_err(), "{invalid:?}");
    }
    Ok(())
}

#[test]
fn agent_names_disambiguate_live_snapshot_and_concurrent_start_collisions() -> TestResult {
    let mut h = Harness::new(false)?;
    let commands = Commands::default();
    commands.exists.set(false);
    commands.has_agent.set(false);
    commands
        .extra_live_agent_names
        .borrow_mut()
        .extend(["issue-1".to_owned(), "issue-1-2".to_owned()]);
    commands.start_errors.borrow_mut().push_back(
        r#"herdr rejected operation: {"error":{"code":"agent_name_taken","message":"agent name 'issue-1-3' already in use"},"id":"cli:agent:start"}"#.to_owned(),
    );
    let dispatcher = dispatcher_with(h.config()?, commands);
    let lock = h.lock()?;
    assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Sent);
    assert_eq!(
        started_agent_names(&dispatcher.commands),
        vec!["issue-1-3".to_owned(), "issue-1-4".to_owned()]
    );
    Ok(())
}

#[test]
fn exhausted_concurrent_name_collisions_remove_fresh_worktree_and_preserve_existing() -> TestResult
{
    let taken_err = r#"herdr rejected operation: {"error":{"code":"agent_name_taken","message":"duplicate"},"id":"cli:agent:start"}"#;
    for existing in [false, true] {
        let commands = Commands::default();
        commands.exists.set(existing);
        commands
            .start_errors
            .borrow_mut()
            .extend(std::iter::repeat_n(
                taken_err.to_owned(),
                MAX_AGENT_NAME_START_ATTEMPTS,
            ));
        let (commands, error) = failed_launch(commands)?;
        assert!(error.contains("agent_name_taken"), "{error}");
        let names = started_agent_names(&commands);
        assert_eq!(names.len(), MAX_AGENT_NAME_START_ATTEMPTS);
        assert_eq!(
            names.iter().collect::<BTreeSet<_>>().len(),
            MAX_AGENT_NAME_START_ATTEMPTS
        );
        assert_eq!(names.first().map(String::as_str), Some("issue-1"));
        assert_eq!(names.get(1).map(String::as_str), Some("issue-1-2"));
        assert_eq!(commands.exists.get(), existing);
        let removals = commands
            .calls
            .borrow()
            .iter()
            .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "remove"))
            .count();
        assert_eq!(removals, usize::from(!existing));
    }
    Ok(())
}

#[test]
fn workspace_labels_omit_the_redundant_repository_prefix() -> TestResult {
    for (work, expected) in [
        (WORK, "#1"),
        ("pr:github:owner/dotfiles#988", "#988"),
        ("pr:bitbucket:workspace/service#42", "#42"),
        ("pr:github:service#7", "#7"),
        ("TASK-42", "TASK-42"),
        ("owner/", "work"),
        ("owner/repo#", "work"),
    ] {
        let commands = create_session("launch-1", work)?;
        let calls = commands.calls.borrow();
        let label = calls
            .iter()
            .find(|(_, args)| args.get(1).is_some_and(|arg| arg == "create"))
            .and_then(|(_, args)| {
                args.windows(2)
                    .find(|pair| pair.first().is_some_and(|arg| arg == "--label"))
            })
            .and_then(|pair| pair.get(1))
            .ok_or("workspace label")?;
        assert_eq!(label, expected);
    }
    Ok(())
}

#[test]
fn start_and_readiness_failures_remove_only_the_new_workspace_without_force() -> TestResult {
    for existing in [false, true] {
        for rejected in [false, true] {
            let commands = Commands::default();
            commands.exists.set(existing);
            commands.reject_start.set(rejected);
            commands.blocked_start.set(true);
            let (commands, error) = failed_launch(commands)?;
            assert!(
                error.contains(if rejected {
                    "start rejected"
                } else {
                    "not ready"
                }),
                "{error}"
            );
            assert_eq!(commands.exists.get(), existing);
            let calls = commands.calls.borrow();
            let removals = calls
                .iter()
                .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == "remove"))
                .collect::<Vec<_>>();
            assert_eq!(removals.len(), usize::from(!existing));
            for (_, args) in removals {
                assert_eq!(args, &["worktree", "remove", "--workspace", "w1"]);
            }
        }
    }
    Ok(())
}

#[test]
fn failed_cleanup_reports_both_errors_without_forcing_removal() -> TestResult {
    let commands = Commands {
        removal: Err("dirty worktree"),
        ..Commands::default()
    };
    commands.exists.set(false);
    commands.reject_start.set(true);
    let (commands, error) = failed_launch(commands)?;
    assert!(
        error.contains("start rejected") && error.contains("dirty worktree"),
        "{error}"
    );
    assert!(commands.exists.get());
    assert!(
        !commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.iter().any(|arg| arg == "--force"))
    );
    Ok(())
}

#[test]
fn mismatched_pane_prevents_start_and_unconfirmed_cleanup_is_reported() -> TestResult {
    let mut commands = Commands {
        removal: Ok(json!({"result":{"type":"worktree_removed","workspace_id":"w2"}})),
        ..Commands::default()
    };
    commands.exists.set(false);
    *commands
        .creation
        .pointer_mut("/result/root_pane/pane_id")
        .ok_or("pane")? = json!("another-pane");
    let (commands, error) = failed_launch(commands)?;
    assert!(
        error.contains("no observable session") && error.contains("removal was not confirmed"),
        "{error}"
    );
    assert_eq!(commands.start_count(), 0);
    Ok(())
}

#[test]
fn unconfirmed_creation_never_targets_a_workspace_for_removal() -> TestResult {
    for response in [
        json!({"result":{"type":"worktree_opened","workspace":{"workspace_id":"w1"}}}),
        json!({"result":{"type":"worktree_created"}}),
        json!({"result":{"type":"worktree_created","workspace":{"workspace_id":"--force"}}}),
    ] {
        let commands = Commands {
            creation: response,
            ..Commands::default()
        };
        commands.exists.set(false);
        let (commands, error) = failed_launch(commands)?;
        assert!(error.contains("workspace"), "{error}");
        assert!(!commands.calls.borrow().iter().any(|(_, args)| {
            args.get(1)
                .is_some_and(|arg| matches!(arg.as_str(), "start" | "remove"))
        }));
    }
    Ok(())
}

#[test]
fn recovery_drops_the_unsubmitted_execution_of_an_interrupted_start() -> TestResult {
    let mut h = Harness::new(false)?;
    let dispatcher = h.dispatcher()?;
    h.state.planning_mut().executions.insert(
        WORK.to_owned(),
        Execution {
            profile: None,
            decision_id: h.candidate.id.clone(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: String::new(),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 0,
            before_completion: None,
            submitted: false,
            verified: false,
            expects_pr: true,
            completion: None,
        },
    );
    let lock = h.lock()?;
    lock.save_state(&h.state)?;
    let mut interrupted = lock.load_state()?.ok_or("state")?;
    dispatcher.recover(&lock, &mut interrupted, &now()?)?;
    let recovered = lock.load_state()?.ok_or("state")?;
    assert!(recovered.planning().executions.is_empty());
    Ok(())
}

#[test]
fn closed_worktree_is_opened_and_prompt_targets_its_pane() -> TestResult {
    let mut h = Harness::new(false)?;
    let commands = opened_worktree_commands();
    commands.has_agent.set(false);
    let dispatcher = dispatcher_with(h.config()?, commands);
    let lock = h.lock()?;
    assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Sent);
    let calls = dispatcher.commands.calls.borrow();
    assert!(calls.iter().any(|(_, args)| args
        == &[
            "worktree",
            "open",
            "--cwd",
            "/tmp/acme-corp/service",
            "--branch",
            "issue-1-workflow",
            "--label",
            "#1",
            "--no-focus"
        ]));
    assert!(
        !calls
            .iter()
            .any(|(_, args)| args.get(1).is_some_and(|arg| arg == "create"))
    );
    assert!(calls.iter().any(|(_, args)| {
        args.get(..3)
            .is_some_and(|prefix| prefix == ["agent", "prompt", "pane-1"])
    }));
    Ok(())
}

#[test]
fn opened_worktree_is_preserved_if_start_fails() -> TestResult {
    let commands = opened_worktree_commands();
    commands.reject_start.set(true);
    let (commands, error) = failed_launch(commands)?;
    assert!(error.contains("start rejected"));
    assert!(commands.exists.get());
    assert!(
        !commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.get(1).is_some_and(|arg| arg == "remove"))
    );
    Ok(())
}

#[test]
fn existing_checkout_collision_opens_the_path_and_preserves_it_on_start_failure() -> TestResult {
    let h = Harness::new(false)?;
    let checkout = h.root.join("linked checkout");
    fs::create_dir(&checkout)?;
    let commands = Commands {
        create_rejection: Some(format!(
            "worktree_create_failed: fatal: '{}' already exists",
            checkout.display()
        )),
        creation: json!({"result":{"type":"worktree_opened","workspace":{"workspace_id":"w1"},"root_pane":{"pane_id":"pane-1"}}}),
        ..Commands::default()
    };
    commands.exists.set(false);
    commands.reject_start.set(true);
    let (commands, error) = failed_launch(commands)?;
    assert!(error.contains("start rejected"));
    assert!(checkout.is_dir());
    let calls = commands.calls.borrow();
    assert!(calls.iter().any(|(_, args)| {
        args.starts_with(&["worktree".to_owned(), "open".to_owned()])
            && args.windows(2).any(|pair| {
                matches!(pair, [flag, path] if flag == "--path" && path == &checkout.to_string_lossy())
            })
    }));
    assert!(
        !calls
            .iter()
            .any(|(_, args)| args.get(1).is_some_and(|arg| arg == "remove"))
    );
    Ok(())
}

#[test]
fn launched_prompts_equal_substituted_markdown_template_plus_execution_context() -> TestResult {
    let (issue_commands, issue_state_dir) =
        create_session_with_state("issue-exact-prompt-1", WORK)?;
    let issue_prompt = issue_commands.last_prompt().ok_or("GitHub issue prompt")?;
    let issue_state = issue_state_dir.to_str().ok_or("utf8 state dir")?;
    let expected_issue_prompt = format!(
        concat!(
            "Implement \n```text\n{work}\n```\n in \n```text\n{repo}\n```\n. \n```text\nNeutral task body\n```\n \n```text\n\n```\n",
            "\nSupervisor execution context:\n",
            "- Decision ID:\n```text\nissue-exact-prompt-1\n```\n",
            "- State directory:\n```text\n{state}\n```\n",
            "- Record operator question (stdin):\n```sh\n",
            "agent-supervisor events question --decision 'issue-exact-prompt-1' --state-dir '{state}'\n",
            "```\n",
        ),
        work = WORK,
        repo = REPO,
        state = issue_state,
    );
    assert_eq!(issue_prompt, expected_issue_prompt);

    let (ci_commands, ci_state_dir) =
        create_session_with_state("ci-fix-exact-prompt-1", "pr:github:acme-corp/service#7")?;
    let ci_prompt = ci_commands.last_prompt().ok_or("GitHub CI fix prompt")?;
    let ci_state = ci_state_dir.to_str().ok_or("utf8 state dir")?;
    let expected_ci_prompt = format!(
        concat!(
            "Implement \n```text\n\n```\n in \n```text\n{repo}\n```\n. \n```text\n\n```\n \n```text\n{sha}\n```\n",
            "\nSupervisor execution context:\n",
            "- Decision ID:\n```text\nci-fix-exact-prompt-1\n```\n",
            "- State directory:\n```text\n{state}\n```\n",
            "- Record operator question (stdin):\n```sh\n",
            "agent-supervisor events question --decision 'ci-fix-exact-prompt-1' --state-dir '{state}'\n",
            "```\n",
        ),
        repo = REPO,
        sha = SHA,
        state = ci_state,
    );
    assert_eq!(ci_prompt, expected_ci_prompt);
    Ok(())
}
