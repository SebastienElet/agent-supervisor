use super::*;

fn create_session(id: &str, work: &str) -> Result<Commands, Box<dyn std::error::Error>> {
    let mut h = Harness::new(work != WORK)?;
    id.clone_into(&mut h.candidate.id);
    work.clone_into(&mut h.candidate.work_id);
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.exists.set(false);
    dispatcher.commands.has_agent.set(false);
    let lock = h.lock()?;
    dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        &[h.candidate.clone()],
        &h.policy,
    )?;
    Ok(dispatcher.commands)
}

#[test]
fn agent_names_are_valid_and_stable_for_the_entire_decision_id() -> TestResult {
    let mut names = std::collections::BTreeSet::new();
    for id in [
        "ticket_update-0123456789abcdef0123456789abcdef",
        "ticket_update-0123456789abcdef0123456789abcde0",
        "CI:123/Å",
        "1",
        "",
    ] {
        let start_name = || -> Result<String, Box<dyn std::error::Error>> {
            let commands = create_session(id, WORK)?;
            let calls = commands.calls.borrow();
            Ok(calls
                .iter()
                .find(|(_, args)| args.get(1).is_some_and(|arg| arg == "start"))
                .and_then(|(_, args)| args.get(2))
                .ok_or("agent name")?
                .clone())
        };
        let name = start_name()?;
        assert!((1..=32).contains(&name.len()), "{name}");
        assert!(name.starts_with(|c: char| c.is_ascii_lowercase()));
        assert!(
            name.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        );
        assert_eq!(name, start_name()?);
        assert!(names.insert(name));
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

fn failed_launch(commands: Commands) -> Result<(Commands, String), Box<dyn std::error::Error>> {
    let mut h = Harness::new(false)?;
    commands.has_agent.set(false);
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    let error = dispatcher
        .dispatch_planned(
            &lock,
            &mut h.state,
            &h.batch,
            &[h.candidate.clone()],
            &h.policy,
        )
        .err()
        .ok_or("expected launch failure")?;
    assert!(
        !dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.get(1).is_some_and(|arg| arg == "prompt"))
    );
    Ok((dispatcher.commands, error.to_string()))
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
        removal: Ok(serde_json::json!({"result":{"type":"worktree_removed","workspace_id":"w2"}})),
        ..Commands::default()
    };
    commands.exists.set(false);
    *commands
        .creation
        .pointer_mut("/result/root_pane/pane_id")
        .ok_or("pane")? = serde_json::json!("another-pane");
    let (commands, error) = failed_launch(commands)?;
    assert!(
        error.contains("no observable session") && error.contains("removal was not confirmed"),
        "{error}"
    );
    assert!(
        !commands
            .calls
            .borrow()
            .iter()
            .any(|(_, args)| args.get(1).is_some_and(|arg| arg == "start"))
    );
    Ok(())
}

#[test]
fn unconfirmed_creation_never_targets_a_workspace_for_removal() -> TestResult {
    for response in [
        serde_json::json!({"result":{"type":"worktree_opened","workspace":{"workspace_id":"w1"}}}),
        serde_json::json!({"result":{"type":"worktree_created"}}),
        serde_json::json!({"result":{"type":"worktree_created","workspace":{"workspace_id":"--force"}}}),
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
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    h.state.planning_mut().executions.insert(
        WORK.to_owned(),
        agent_supervisor_runtime::run::dispatch::Execution {
            profile: None,
            decision_id: h.candidate.id.clone(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: String::new(),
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
    assert!(recovered.planning().reservations.is_empty());
    assert!(recovered.planning().executions.is_empty());
    Ok(())
}

#[test]
fn closed_worktree_is_opened_and_prompt_targets_its_pane() -> TestResult {
    let mut h = Harness::new(false)?;
    let commands = Commands {
        worktrees: "worktree /tmp/task checkout\0HEAD abc\0branch refs/heads/issue-1-workflow\0\0"
            .to_owned(),
        creation: serde_json::json!({"result":{"type":"worktree_opened","workspace":{"workspace_id":"w1"},"root_pane":{"pane_id":"pane-1"}}}),
        ..Commands::default()
    };
    commands.exists.set(false);
    commands.has_agent.set(false);
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    assert_eq!(
        dispatcher
            .dispatch_planned(
                &lock,
                &mut h.state,
                &h.batch,
                &[h.candidate.clone()],
                &h.policy
            )?
            .0,
        WakeupOutcome::Sent
    );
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
    let commands = Commands {
        worktrees: "worktree /tmp/task checkout\0HEAD abc\0branch refs/heads/issue-1-workflow\0\0"
            .to_owned(),
        creation: serde_json::json!({"result":{"type":"worktree_opened","workspace":{"workspace_id":"w1"},"root_pane":{"pane_id":"pane-1"}}}),
        ..Commands::default()
    };
    commands.exists.set(false);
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
        creation: serde_json::json!({"result":{"type":"worktree_opened","workspace":{"workspace_id":"w1"},"root_pane":{"pane_id":"pane-1"}}}),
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
            && args.windows(2).any(|pair| matches!(pair, [flag, path] if flag == "--path" && path == &checkout.to_string_lossy()))
    }));
    assert!(
        !calls
            .iter()
            .any(|(_, args)| args.get(1).is_some_and(|arg| arg == "remove"))
    );
    Ok(())
}

#[test]
fn github_issue_prompt_includes_superseded_ticket_rule_and_ci_fix_omits_it() -> TestResult {
    let issue_commands = create_session("issue-superseded-1", WORK)?;
    let issue_prompt = issue_commands
        .calls
        .borrow()
        .iter()
        .find_map(|(program, args)| {
            (program == "herdr" && args.get(1).is_some_and(|sub| sub == "prompt"))
                .then(|| args.get(3).cloned())
                .flatten()
        })
        .ok_or("GitHub issue prompt")?;
    assert!(
        issue_prompt.contains("later active ADR or operator-approved merged PR"),
        "{issue_prompt}"
    );
    assert!(
        issue_prompt.contains("do not implement anything contrary to it"),
        "{issue_prompt}"
    );
    assert!(
        issue_prompt.contains("add a factual comment stating that the ticket is superseded"),
        "{issue_prompt}"
    );
    assert!(
        issue_prompt.contains("close the issue as completed without asking a human question"),
        "{issue_prompt}"
    );
    assert!(
        issue_prompt.contains(
            "ask a human question only if two accepted decisions contradict each other without a clear order or if you propose reversing an active ADR"
        ),
        "{issue_prompt}"
    );
    assert!(
        !issue_prompt.contains("agent-supervisor events reserve-linear-update"),
        "{issue_prompt}"
    );
    assert!(
        !issue_prompt.contains("Never cancel a ticket."),
        "{issue_prompt}"
    );

    let ci_commands = create_session("ci-fix-1", "pr:github:acme-corp/service#7")?;
    let ci_prompt = ci_commands
        .calls
        .borrow()
        .iter()
        .find_map(|(program, args)| {
            (program == "herdr" && args.get(1).is_some_and(|sub| sub == "prompt"))
                .then(|| args.get(3).cloned())
                .flatten()
        })
        .ok_or("GitHub CI fix prompt")?;
    assert!(
        ci_prompt.contains("agent-supervisor events question"),
        "{ci_prompt}"
    );
    assert!(!ci_prompt.contains("later active ADR"), "{ci_prompt}");
    Ok(())
}
