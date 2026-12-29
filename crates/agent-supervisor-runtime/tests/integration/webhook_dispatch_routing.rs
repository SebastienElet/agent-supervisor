use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::Path,
    sync::{Arc, Mutex, atomic::AtomicU16},
};

use agent_supervisor_config::WorkflowForge;
use agent_supervisor_domain::{EventId, NonEmptyText, Timestamp};
use agent_supervisor_planning::{budget::BudgetPolicy, wakeup::WakeupPolicy};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_runtime::{
    run::{
        BlockedConfig, RunError, RunPassOptions, RunReport, WakeupDispatcher,
        dispatch::{DispatchCommand, WorkflowDispatcher},
        execute_run_pass,
        sources::{RunSources, SourceOverrides},
    },
    webhook::{RoutedWebhookDispatcher, WebhookRouteTarget, WebhookRoutingConfig},
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, MachineState, RunMode, StateStore,
};

use crate::runtime_support::{
    TestResult,
    adapter::{StaticAdapter, github_adapter},
    codexbar::StubCodexbar,
    herdr::{StaticHerdr, blocked_agent, empty_herdr, herdr_snapshot},
    temp_root::TempRoot,
    webhook_transport::{env_dest, github_scope, recording_webhook_dispatcher},
};

struct UnusedDispatchCommands;

impl DispatchCommand for UnusedDispatchCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<serde_json::Value, RunError> {
        Err(RunError::WakeupDispatch {
            message: format!("unexpected dispatch command {program} {args:?}"),
        })
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        Err(RunError::WakeupDispatch {
            message: format!("unexpected dispatch text command {program} {args:?}"),
        })
    }
}

fn load_config(dir: &Path, body: &str) -> Result<RunSources, Box<dyn Error>> {
    fs::create_dir_all(dir.join("prompts"))?;
    fs::write(dir.join("prompts/start.md"), "Work on {{repo}}.\n")?;
    let path = dir.join("config.toml");
    fs::write(&path, body)?;
    let mut sources = RunSources::load(&SourceOverrides {
        config: Some(path),
        ..SourceOverrides::default()
    })?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    Ok(sources)
}

fn run_blocked_pass(
    store: &StateStore,
    at: &str,
    herdr: &StaticHerdr,
    sources: &RunSources,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, Box<dyn Error>> {
    let ts = Timestamp::parse(at)?;
    let adapter = StaticAdapter::ok(github_adapter(&ts, Vec::new(), Vec::new(), Vec::new())?);
    let blocked_scope = sources.blocked_scope();
    let wakeup = WakeupPolicy::default();
    Ok(execute_run_pass(
        store,
        ts,
        herdr,
        &[&adapter],
        &StubCodexbar::codex_and_cursor(),
        dispatcher,
        RunPassOptions {
            planning: &sources.planning,
            cleanup: None,
            self_update: None,
            policy: &wakeup,
            blocked_config: BlockedConfig::from_secs(1)?,
            blocked_scope: Some(&blocked_scope),
            budget_policy: None,
        },
    )?)
}

fn two_blocked_herdr() -> Result<StaticHerdr, Box<dyn Error>> {
    let snapshot = herdr_snapshot(vec![
        blocked_agent("term_personal", "ws_p", Some("me/personal-app"), None)?,
        blocked_agent("term_work", "ws_w", Some("acme/work-api"), None)?,
    ])?;
    Ok(StaticHerdr::from_snapshot(snapshot)
        .with_recent_output("term_personal", "• Which option should I use?")
        .with_recent_output("term_work", "• Which validation should I run?"))
}

#[test]
fn dispatch_enabled_routes_mixed_dispatched_and_non_dispatched_contexts_to_their_webhooks()
-> TestResult {
    let temp = TempRoot::new("dispatch-routing", "mixed-contexts")?;
    let checkout_personal = temp.join("checkouts/personal-app");
    fs::create_dir_all(&checkout_personal)?;
    let sources = load_config(
        &temp.join("config"),
        &format!(
            "version = 1\n[dispatch]\ncompletion_confirm_secs = 60\n[defaults]\nworkflows = [\"ticket\"]\n\
             [workflows.ticket.steps.start]\non = [\"ticket_ready\"]\npriority = 60\naction = \"agent\"\n\
             prompt = \"prompts/start.md\"\nvariables = [\"repo\"]\n\
             [webhooks.personal_bot]\nurl_env = \"PERSONAL_WEBHOOK_URL\"\nsecret_env = \"PERSONAL_WEBHOOK_SECRET\"\n\
             [webhooks.work_bot]\nurl_env = \"WORK_WEBHOOK_URL\"\nsecret_env = \"WORK_WEBHOOK_SECRET\"\n\
             [contexts.personal]\nwebhook = \"personal_bot\"\n\
             [contexts.personal.repositories.\"me/personal-app\"]\nforge = \"github\"\ncheckout = \"{}\"\npolicy = \"trusted\"\nuser = \"octocat\"\n\
             [contexts.work]\nwebhook = \"work_bot\"\n\
             [contexts.work.repositories.\"acme/work-api\"]\nforge = \"github\"\npolicy = \"observe\"\n",
            checkout_personal.display()
        ),
    )?;
    let dispatch_config = sources.dispatch.clone().ok_or("expected dispatch config")?;
    assert_eq!(sources.webhook_routing.active_context, None);

    let personal_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let destinations = BTreeMap::from([
        (
            "personal_bot".to_owned(),
            recording_webhook_dispatcher(
                "https://personal.example.invalid/hook",
                "secret-personal",
                Arc::new(AtomicU16::new(200)),
                &personal_calls,
            )?,
        ),
        (
            "work_bot".to_owned(),
            recording_webhook_dispatcher(
                "https://work.example.invalid/hook",
                "secret-work",
                Arc::new(AtomicU16::new(202)),
                &work_calls,
            )?,
        ),
    ]);
    let dispatcher = WorkflowDispatcher {
        config: dispatch_config,
        commands: UnusedDispatchCommands,
        notifications: Box::new(RoutedWebhookDispatcher::new(
            sources.webhook_routing.clone(),
            None,
            destinations,
        )),
    };
    let herdr = two_blocked_herdr()?;
    let store = StateStore::new(temp.join("state"), RunMode::Live);
    let _ = run_blocked_pass(
        &store,
        "2026-12-15T14:00:00Z",
        &herdr,
        &sources,
        &dispatcher,
    )?;
    let report = run_blocked_pass(
        &store,
        "2026-12-15T14:05:00Z",
        &herdr,
        &sources,
        &dispatcher,
    )?;

    assert_eq!(report.webhook_deliveries.len(), 2);
    let p_calls = personal_calls.lock().map_err(|_| "lock")?.clone();
    let w_calls = work_calls.lock().map_err(|_| "lock")?.clone();
    assert_eq!(p_calls.len(), 1);
    assert_eq!(w_calls.len(), 1);
    assert_eq!(
        p_calls.first().map(|c| (c.url.as_str(), c.secret.as_str())),
        Some(("https://personal.example.invalid/hook", "secret-personal"))
    );
    assert_eq!(
        w_calls.first().map(|c| (c.url.as_str(), c.secret.as_str())),
        Some(("https://work.example.invalid/hook", "secret-work"))
    );
    assert_ne!(
        p_calls
            .first()
            .and_then(|c| c.payload.decisions.first())
            .map(|d| &d.id),
        w_calls
            .first()
            .and_then(|c| c.payload.decisions.first())
            .map(|d| &d.id),
    );
    Ok(())
}

fn work_pr_decision(
    id: &str,
) -> Result<(MachineState, HerdrSnapshot, DecisionRecord), Box<dyn Error>> {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let state = MachineState::empty(RunMode::Live, t0.clone());
    let herdr = empty_herdr()?;
    let event: EventId =
        "github:acme/work-api#9:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?;
    let decision = DecisionRecord::new_pending(
        DecisionId::parse(id)?,
        DecisionKind::parse("ci_intervention")?,
        vec![event],
        NonEmptyText::parse("CI failed on acme/work-api")?,
        t0,
    )?;
    Ok((state, herdr, decision))
}

#[test]
fn active_context_does_not_override_repository_context_or_mask_conflicts() -> TestResult {
    let (state, herdr, decision) = work_pr_decision("work-pr-ci")?;
    let mut routing = WebhookRoutingConfig {
        destinations: BTreeMap::from([
            ("personal_bot".to_owned(), env_dest("P_URL", "P_SECRET")),
            ("work_bot".to_owned(), env_dest("W_URL", "W_SECRET")),
        ]),
        context_destinations: BTreeMap::from([
            ("personal".to_owned(), "personal_bot".to_owned()),
            ("work".to_owned(), "work_bot".to_owned()),
        ]),
        contexts: BTreeMap::from([
            ("personal".to_owned(), github_scope("me/personal-app")),
            ("work".to_owned(), github_scope("acme/work-api")),
        ]),
        active_context: Some("personal".to_owned()),
        ..WebhookRoutingConfig::default()
    };

    let target = routing.resolve_decision_target(&decision, &state, &herdr)?;
    assert_eq!(
        target,
        WebhookRouteTarget::Named {
            context: "work".to_owned(),
            destination: "work_bot".to_owned(),
        }
    );

    routing
        .contexts
        .get_mut("personal")
        .and_then(|forges| forges.get_mut(&WorkflowForge::Github))
        .ok_or("personal scope")?
        .repos
        .push("acme/work-api".to_owned());
    let err = routing
        .resolve_decision_target(&decision, &state, &herdr)
        .err()
        .ok_or("expected ambiguity error even with active_context set")?;
    assert!(err.to_string().contains("ambiguous"), "{err}");
    Ok(())
}

#[test]
fn dispatch_enabled_without_per_context_destinations_preserves_legacy_default() -> TestResult {
    let temp = TempRoot::new("dispatch-routing", "default-legacy")?;
    let checkout_work = temp.join("checkouts/work-api");
    fs::create_dir_all(&checkout_work)?;
    let sources = load_config(
        &temp.join("config"),
        &format!(
            "version = 1\n[dispatch]\ncompletion_confirm_secs = 60\n[defaults]\nworkflows = [\"ticket\"]\n\
             [workflows.ticket.steps.start]\non = [\"ticket_ready\"]\npriority = 60\naction = \"agent\"\n\
             prompt = \"prompts/start.md\"\nvariables = [\"repo\"]\n\
             [contexts.work.repositories.\"acme/work-api\"]\nforge = \"github\"\ncheckout = \"{}\"\npolicy = \"trusted\"\nuser = \"octocat\"\n",
            checkout_work.display()
        ),
    )?;
    let (state, herdr, decision) = work_pr_decision("work-pr-legacy")?;
    assert_eq!(
        sources
            .webhook_routing
            .resolve_decision_target(&decision, &state, &herdr)?,
        WebhookRouteTarget::Legacy
    );
    Ok(())
}
