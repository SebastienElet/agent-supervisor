use agent_supervisor_planning::{CandidateKind, Reason};
use agent_supervisor_store::store::DeliveryChannel;
use serde_json::json;

use super::*;
use crate::dispatch::dispatch_support::commands::ClaudeTranscriptMode;

#[test]
fn parked_review_uses_configured_profile_and_priority_then_archives_the_head() -> TestResult {
    for profile in ["codex", "claude"] {
        let mut h = Harness::new(false)?;
        configure(&mut h, "", Some(profile))?;
        let requested_source = source(&h, Some("develop"), "contributor", None, true)?;
        let id = park_review(&mut h, &requested_source, None)?;
        h.save_state()?;
        let dispatcher = h.dispatcher()?;
        dispatcher.commands.has_agent.set(false);
        let report = run_review_pass(&h, &requested_source, &dispatcher, 12)?;
        assert_eq!(report.sent_decisions, std::slice::from_ref(&id));
        let plan = report.plan.ok_or("plan")?;
        assert_eq!(
            plan.selected()
                .next()
                .and_then(|candidate| candidate.step_score),
            Some(100)
        );
        assert!(plan.items.iter().any(|item| {
            item.candidate.kind == CandidateKind::Issue && item.reason == Reason::ActiveCapacity
        }));
        assert!(
            dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(_, args)| args.windows(2).any(|words| words == ["--kind", profile]))
        );
        let state = h.store.load_state()?.ok_or("state")?;
        let decision = state.active_decision(&id).ok_or("review")?;
        assert_eq!(decision.delivery_channel(), Some(DeliveryChannel::Direct));
        assert!(decision.webhook_route().is_none());

        finish_session(&dispatcher, 1);
        run_review_pass(&h, &requested_source, &dispatcher, 14)?;
        publish_review_verdict(&dispatcher, "work-bot", "2026-12-15T14:13:00Z");
        let source_without_request = source(&h, Some("develop"), "contributor", None, false)?;
        run_review_pass(&h, &source_without_request, &dispatcher, 20)?;
        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            state.find_decision(&id).ok_or("review history")?.status(),
            DecisionStatus::Handled
        );
        let report = run_review_pass(&h, &requested_source, &dispatcher, 22)?;
        assert!(
            !report
                .plan
                .ok_or("planned again")?
                .items
                .iter()
                .any(|item| item.candidate.kind == CandidateKind::Review)
        );
        assert_eq!(
            dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .filter(|(_, args)| {
                    args.get(1).is_some_and(|arg| arg == "prompt")
                        && args.iter().any(|arg| arg.contains("Review head"))
                })
                .count(),
            1
        );
    }
    Ok(())
}

#[test]
fn direct_review_without_published_verdict_is_not_completed() -> TestResult {
    let mut h = Harness::new(false)?;
    configure(&mut h, "", Some("codex"))?;
    let source = source(&h, Some("develop"), "contributor", None, true)?;
    let id = park_review(&mut h, &source, None)?;
    h.save_state()?;
    let dispatcher = h.dispatcher()?;
    dispatcher.commands.has_agent.set(false);
    assert_eq!(
        run_review_pass(&h, &source, &dispatcher, 12)?.sent_decisions,
        std::slice::from_ref(&id)
    );

    finish_session(&dispatcher, 1);
    let stopped = run_review_pass(&h, &source, &dispatcher, 14)?;
    assert_eq!(stopped.plan.ok_or("plan")?.capacity.active.used, 1);
    *dispatcher.commands.review_lookup.borrow_mut() = Err("fixture forge unavailable".into());
    let confirmed = run_review_pass(&h, &source, &dispatcher, 20)?;
    assert!(confirmed.sent_decisions.is_empty());
    assert_eq!(confirmed.plan.ok_or("plan")?.capacity.active.used, 0);
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .active_decision(&id)
            .ok_or("unresolved review")?
            .status(),
        DecisionStatus::Sent
    );
    assert!(
        state
            .planning()
            .step_results
            .values()
            .all(|results| !results.contains_key("steps.ticket.review.result"))
    );

    *dispatcher.commands.review_lookup.borrow_mut() = Ok(json!([[]]));
    assert_eq!(
        run_review_pass(&h, &source, &dispatcher, 22)?.sent_decisions,
        std::slice::from_ref(&id)
    );
    finish_session(&dispatcher, 2);
    run_review_pass(&h, &source, &dispatcher, 24)?;
    let report = run_review_pass(&h, &source, &dispatcher, 30)?;
    assert!(report.sent_decisions.is_empty());
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 0);
    assert!(plan.items.iter().any(|item| {
        item.candidate.id == id.as_str() && item.reason == Reason::ReviewVerdictHuman
    }));
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state.active_decision(&id).ok_or("review")?.status(),
        DecisionStatus::AwaitingHuman
    );
    assert_eq!(
        state
            .planning()
            .direct_reviews
            .values()
            .next()
            .ok_or("attempt budget")?
            .attempts,
        2
    );
    assert!(
        run_review_pass(&h, &source, &dispatcher, 32)?
            .sent_decisions
            .is_empty()
    );

    publish_review_verdict(&dispatcher, "work-bot", "2026-12-15T14:13:00Z");
    assert!(
        run_review_pass(&h, &source, &dispatcher, 34)?
            .sent_decisions
            .is_empty()
    );
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state.find_decision(&id).ok_or("published review")?.status(),
        DecisionStatus::Handled
    );
    Ok(())
}

fn configure_entry_skill_review(
    h: &mut Harness,
    profile: &str,
    review_body: &str,
    claude_settings: &std::path::Path,
) -> TestResult {
    configure(h, "", Some(profile))?;
    fs::write(h.root.join("prompts/review.md"), review_body)?;
    let path = h.root.join("config.toml");
    let mut config = fs::read_to_string(&path)?
        .replace(
            "skills = [\"implement\", \"tdd\"]",
            "skills = [\"implement\", \"tdd\", \"pr-fix\"]",
        )
        .replace(
            "variables = [\"pr.head\"]\nrequired_variables = [\"pr.head\"]",
            "skills = [\"pr-fix\"]\nentry_skill = \"pr-fix\"\nentry_skill_args = \"{{pr.id}} — fix, approve natively, then merge (or enqueue) once qualified\"\nvariables = [\"pr.id\", \"pr.head\"]\nrequired_variables = [\"pr.id\", \"pr.head\"]",
        );
    if profile == "claude" {
        config = config.replace(
            "harness = \"claude\"\nprovider_pool = \"codex\"",
            &format!(
                "harness = \"claude\"\nprovider_pool = \"codex\"\nsettings = {:?}",
                claude_settings.to_string_lossy()
            ),
        );
    }
    fs::write(&path, config)?;
    h.config()?.configure_policy(&mut h.policy)?;
    Ok(())
}

fn flag_arg(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find_map(|pair| match pair {
        [name, value] if name == flag => Some(value.clone()),
        _ => None,
    })
}

fn resolve_dispatched_context_path(
    profile: &str,
    prompt: &str,
    expected_invocation: &str,
    dispatcher: &WorkflowDispatcher<Commands>,
) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    assert!(
        !prompt.contains('\n'),
        "{profile} entry_skill prompt must be a single line:\n{prompt}"
    );
    assert!(
        prompt.len() < 400,
        "{profile} entry_skill prompt must stay short, got {} bytes:\n{prompt}",
        prompt.len()
    );
    if profile == "claude" {
        assert_eq!(prompt, expected_invocation);
        let start_args = dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .find(|(_, args)| args.get(1).is_some_and(|arg| arg == "start"))
            .map(|(_, args)| args.clone())
            .ok_or("expected claude start call")?;
        let system_file = flag_arg(&start_args, "--append-system-prompt-file")
            .ok_or("expected --append-system-prompt-file on claude start")?;
        assert!(flag_arg(&start_args, "--session-id").is_some());
        assert!(
            flag_arg(&start_args, "--add-dir").is_none(),
            "fresh Claude start must not pass --add-dir: {start_args:?}"
        );
        Ok(std::path::PathBuf::from(system_file))
    } else {
        let prefix = format!("{expected_invocation} — Context file: ");
        let file = prompt
            .strip_prefix(&prefix)
            .ok_or_else(|| format!("expected {prefix:?} prefix in {prompt:?}"))?;
        Ok(std::path::PathBuf::from(file))
    }
}

#[test]
fn direct_review_entry_skill_dispatches_harness_specific_invocation_and_execution_context()
-> TestResult {
    let long_review_body = format!(
        "Review head {{{{pr.head}}}}\n\n{}",
        (0..140)
            .map(|idx| format!(
                "- Line {idx:03}: verify diff invariants, error paths, and PR review checklist."
            ))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(long_review_body.len() > 10_000);

    for (profile, expected_invocation) in [
        (
            "claude",
            "/pr-fix 7 — fix, approve natively, then merge (or enqueue) once qualified",
        ),
        (
            "codex",
            "$pr-fix 7 — fix, approve natively, then merge (or enqueue) once qualified",
        ),
    ] {
        let mut h = Harness::new(false)?;
        let claude_config = h.root.join("claude-config");
        let claude_settings = h.root.join("claude-settings.json");
        fs::create_dir_all(&claude_config)?;
        fs::write(
            &claude_settings,
            json!({ "env": { "CLAUDE_CONFIG_DIR": claude_config.to_string_lossy() } }).to_string(),
        )?;
        configure_entry_skill_review(&mut h, profile, &long_review_body, &claude_settings)?;

        let requested_source = source(&h, Some("develop"), "contributor", None, true)?;
        let id = park_review(&mut h, &requested_source, None)?;
        h.save_state()?;
        let dispatcher = h.dispatcher()?;
        dispatcher.commands.has_agent.set(false);
        if profile == "claude" {
            *dispatcher.commands.claude_transcript_dir.borrow_mut() = Some(claude_config);
        }
        let report = run_review_pass(&h, &requested_source, &dispatcher, 12)?;
        assert_eq!(report.sent_decisions, std::slice::from_ref(&id));

        let prompts = super::super::review_support::prompts_sent(&dispatcher);
        let [prompt] = prompts.as_slice() else {
            return Err(format!("expected one review prompt, got {}", prompts.len()).into());
        };
        let context_path =
            resolve_dispatched_context_path(profile, prompt, expected_invocation, &dispatcher)?;
        let context = fs::read_to_string(&context_path)?;
        assert!(context.contains("Review head ") && context.len() > 10_000);
        let state_dir = h.store.paths().root().to_str().ok_or("utf8 state dir")?;
        assert!(context.contains(&format!(
            "agent-supervisor events question --decision '{}' --state-dir '{state_dir}'",
            id.as_str()
        )));
        assert!(!context.contains("reserve-linear-update"));

        if profile == "claude" {
            let state = h.store.load_state()?.ok_or("state after turn 1")?;
            assert!(state.planning().claude_sessions.contains_key("term-1"));
            finish_session(&dispatcher, 1);
            run_review_pass(&h, &requested_source, &dispatcher, 14)?;
            run_review_pass(&h, &requested_source, &dispatcher, 20)?;
            let turn2 = run_review_pass(&h, &requested_source, &dispatcher, 22)?;
            assert_eq!(turn2.sent_decisions, std::slice::from_ref(&id));
            assert_eq!(dispatcher.commands.start_count(), 1);
            let prompts = super::super::review_support::prompts_sent(&dispatcher);
            let second_prompt = prompts.get(1).ok_or("second prompt")?;
            assert!(!second_prompt.contains('\n'));
            let expected_prefix = format!("{expected_invocation} — Context file: ");
            assert!(second_prompt.starts_with(&expected_prefix));
        }
    }
    Ok(())
}

#[test]
fn unconfirmed_claude_entry_skill_fails_dispatch_interrupts_agent_and_blocks_recovery() -> TestResult
{
    for mode in [
        ClaudeTranscriptMode::PastedSkipSlash,
        ClaudeTranscriptMode::UnknownCommand,
        ClaudeTranscriptMode::SilentMissing,
    ] {
        let mut h = Harness::new(false)?;
        configure(&mut h, "", Some("claude"))?;
        let claude_config = h.root.join("claude-config");
        let claude_settings = h.root.join("claude-settings.json");
        fs::create_dir_all(&claude_config)?;
        fs::write(
            &claude_settings,
            json!({ "env": { "CLAUDE_CONFIG_DIR": claude_config.to_string_lossy() } }).to_string(),
        )?;
        let path = h.root.join("config.toml");
        let config = fs::read_to_string(&path)?
            .replace(
                "skills = [\"implement\", \"tdd\"]",
                "skills = [\"implement\", \"tdd\", \"pr-fix\"]",
            )
            .replace(
                "harness = \"claude\"\nprovider_pool = \"codex\"",
                &format!(
                    "harness = \"claude\"\nprovider_pool = \"codex\"\nsettings = {:?}",
                    claude_settings.to_string_lossy()
                ),
            )
            .replace(
                "variables = [\"pr.head\"]\nrequired_variables = [\"pr.head\"]",
                "skills = [\"pr-fix\"]\nentry_skill = \"pr-fix\"\nentry_skill_args = \"{{pr.id}} — fix and report\"\nvariables = [\"pr.id\", \"pr.head\"]\nrequired_variables = [\"pr.id\", \"pr.head\"]",
            );
        fs::write(&path, config)?;
        h.config()?.configure_policy(&mut h.policy)?;

        let requested_source = source(&h, Some("develop"), "contributor", None, true)?;
        let _id = park_review(&mut h, &requested_source, None)?;
        h.save_state()?;
        let dispatcher = h.dispatcher()?;
        dispatcher.commands.has_agent.set(false);
        *dispatcher.commands.claude_transcript_dir.borrow_mut() = Some(claude_config);
        dispatcher.commands.claude_transcript_mode.set(mode);

        let report = run_review_pass(&h, &requested_source, &dispatcher, 12)?;
        assert!(report.sent_decisions.is_empty());
        assert!(
            report.partial_errors.iter().any(|err| {
                err.message()
                    .as_str()
                    .contains("entry skill '/pr-fix' invocation was not confirmed")
            }),
            "unexpected diagnostics for {mode:?}: {:?}",
            report.partial_errors
        );
        assert!(
            dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(prog, args)| {
                    prog == "herdr" && args == &["agent", "send-keys", "pane-1", "esc"]
                }),
            "expected interrupt send-keys esc on unconfirmed invocation"
        );

        let mut persisted = h.store.load_state()?.ok_or("persisted state")?;
        let execution = persisted
            .planning()
            .executions
            .values()
            .next()
            .ok_or("persisted execution")?;
        assert!(execution.submitted);
        assert!(!execution.verified);
        assert!(!persisted.planning().unconfirmed_entry_skills.is_empty());

        let lock = h.lock()?;
        dispatcher.recover(&lock, &mut persisted, &now()?)?;
        let execution = persisted
            .planning()
            .executions
            .values()
            .next()
            .ok_or("execution after recover")?;
        assert!(
            !execution.verified,
            "recovery must not mark an unconfirmed entry skill execution as verified"
        );
        assert!(
            persisted
                .decisions()
                .iter()
                .any(|decision| decision.kind().as_str() == "dispatch_start_unverified"),
            "expected dispatch_start_unverified alert after recovery"
        );
    }
    Ok(())
}
