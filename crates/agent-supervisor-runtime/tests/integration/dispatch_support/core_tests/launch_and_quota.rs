use std::fs;

use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_process::route::{Agent, WindowUsage};
use agent_supervisor_runtime::run::WakeupOutcome;

use super::*;

#[test]
fn reuses_existing_session_and_sends_rendered_markdown_prompt() -> TestResult {
    let mut h = Harness::new(false)?;
    let config = h.root.join("config.toml");
    let workflow = fs::read_to_string(&config)?
        .replace(
            "priority = 60",
            "priority = 60\nwhen = [\"assigned\", \"structured\", \"open\"]",
        )
        .replace("\"ticket.description\"", "\"ticket.acceptance\"")
        .replace(
            "next = {pr_opened",
            "required_variables = [\"ticket.acceptance\"]\nnext = {pr_opened",
        );
    fs::write(config, workflow)?;
    fs::write(
        h.root.join("prompts/start.md"),
        "Implement {{ticket.id}} in {{repo}}. {{ticket.acceptance}}",
    )?;
    let dispatcher = h.dispatcher()?;
    let lock = h.lock()?;
    assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Sent);
    let calls = dispatcher.commands.calls.borrow();
    assert!(
        !calls
            .iter()
            .any(|(_, args)| args.starts_with(&["worktree".to_owned(), "create".to_owned()]))
    );
    assert!(
        !calls
            .iter()
            .any(|(_, args)| args.starts_with(&["agent".to_owned(), "start".to_owned()]))
    );
    let prompt = dispatcher.commands.last_prompt().ok_or("prompt")?;
    let state_dir = h.store.paths().root().to_str().ok_or("utf8 state dir")?;
    let expected = format!(
        concat!(
            "Implement \n```text\n{work}\n```\n in \n```text\n{repo}\n```\n. \n```text\nNeutral task body\n```\n",
            "\nSupervisor execution context:\n",
            "- Decision ID:\n```text\n{decision}\n```\n",
            "- State directory:\n```text\n{state}\n```\n",
            "- Record operator question (stdin):\n```sh\n",
            "agent-supervisor events question --decision '{decision}' --state-dir '{state}'\n",
            "```\n",
        ),
        work = WORK,
        repo = REPO,
        decision = h.candidate.id,
        state = state_dir,
    );
    assert_eq!(prompt, expected);
    assert!(!prompt.contains("{{"));
    assert!(
        h.state
            .planning()
            .executions
            .get(WORK)
            .is_some_and(|run| run.verified)
    );
    Ok(())
}

#[test]
fn creates_a_worktree_and_starts_each_supported_agent_only_after_searching() -> TestResult {
    for (agent, expected) in [
        (Agent::Codex, "codex"),
        (Agent::Agy, "agy"),
        (Agent::Grok, "cursor"),
    ] {
        let mut h = Harness::new(false)?;
        let dispatcher = h.dispatcher()?;
        dispatcher.commands.exists.set(false);
        dispatcher.commands.has_agent.set(false);
        h.batch.route.agent = agent;
        let mut quota = h
            .batch
            .route
            .evaluations
            .first()
            .ok_or("evaluation")?
            .clone();
        quota.agent = agent;
        quota.windows = vec![WindowUsage {
            name: "weekly".to_owned(),
            used_percent: 10.0,
        }];
        h.batch.route.evaluations.push(quota);
        let lock = h.lock()?;
        assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Sent);
        let calls = dispatcher.commands.calls.borrow();
        let creation = calls
            .iter()
            .position(|(_, args)| args.get(1).is_some_and(|arg| arg == "create"))
            .ok_or("creation")?;
        assert!(
            calls
                .iter()
                .take(creation)
                .any(|(_, args)| args == &["api", "snapshot"])
        );
        let start = calls
            .iter()
            .find(|(_, args)| args.get(1).is_some_and(|arg| arg == "start"))
            .ok_or("start")?;
        assert!(start.1.windows(2).any(|args| args == ["--kind", expected]));
        assert_eq!(start.1.len(), 9);
        assert!(
            start
                .1
                .ends_with(&["--timeout".to_owned(), "10000".to_owned()])
        );
        assert!(
            calls
                .iter()
                .any(|(_, args)| args.iter().any(|arg| arg == "--no-focus"))
        );
    }
    Ok(())
}

#[test]
fn unknown_or_exhausted_quota_and_observe_policy_have_no_external_effects() -> TestResult {
    for mode in ["unknown", "85", "observe", "missing_guard", "guard85"] {
        let mut h = Harness::new(false)?;
        match mode {
            "observe" => {
                for rule in h.policy.repositories.values_mut() {
                    rule.policy = RepositoryPolicy::Observe;
                }
            }
            "unknown" => {
                for evaluation in &mut h.batch.route.evaluations {
                    evaluation.windows.clear();
                }
            }
            "85" => {
                for evaluation in &mut h.batch.route.evaluations {
                    for window in &mut evaluation.windows {
                        window.used_percent = 85.0;
                    }
                }
            }
            "missing_guard" => {
                for evaluation in &mut h.batch.route.evaluations {
                    evaluation.guard = None;
                }
            }
            "guard85" => {
                for evaluation in &mut h.batch.route.evaluations {
                    if let Some(guard) = &mut evaluation.guard {
                        for check in &mut guard.checks {
                            check.remaining_percent = Some(15.0);
                        }
                    }
                }
            }
            other => return Err(format!("unexpected mode {other}").into()),
        }
        let dispatcher = h.dispatcher()?;
        let lock = h.lock()?;
        assert_eq!(h.dispatch_once(&lock, &dispatcher)?, WakeupOutcome::Skipped);
        assert!(dispatcher.commands.calls.borrow().is_empty());
    }
    Ok(())
}
