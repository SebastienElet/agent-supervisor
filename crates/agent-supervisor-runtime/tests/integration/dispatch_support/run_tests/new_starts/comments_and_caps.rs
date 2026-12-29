use std::collections::BTreeSet;

use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_planning::{Reason, budget::BudgetPolicy};
use agent_supervisor_runtime::run::sources::RunSources;
use agent_supervisor_store::{
    derive_decision_id,
    store::{DecisionId, DecisionKind, DecisionRecord, MachineState, RunMode},
};
use serde_json::{Value, json};

use super::*;

fn source_with_pending_comments(
    h: &Harness,
) -> Result<(Source, Vec<DecisionId>), Box<dyn std::error::Error>> {
    let mut adapter = serde_json::to_value(four_issue_adapter(h)?)?;
    let tickets = adapter
        .get_mut("tickets")
        .and_then(Value::as_array_mut)
        .ok_or("tickets")?;
    for (index, ticket) in tickets.iter_mut().enumerate().skip(1) {
        *ticket.get_mut("comments").ok_or("comments")? = json!([{
            "id": format!("comment-{index}"),
            "author": "reviewer",
            "created_at": now()?,
            "updated_at": now()?,
        }]);
    }
    *adapter
        .pointer_mut("/tickets/3/scheduling/priority")
        .ok_or("deferred ticket priority")? = json!("P3");
    let source = Source(serde_json::from_value(adapter)?);
    let mut state = MachineState::empty(RunMode::Live, now()?);
    state.upsert_adapter(source.0.clone());
    let mut comment_ids = Vec::new();
    for ticket in source.0.tickets().iter().skip(1) {
        let event = ticket.event_ids().pop().ok_or("comment event")?;
        let kind = DecisionKind::parse("ticket_comment")?;
        let id = derive_decision_id(&kind, std::slice::from_ref(&event))?;
        state.insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            kind,
            vec![event],
            NonEmptyText::parse("New ticket comment")?,
            now()?,
        )?)?;
        comment_ids.push(id);
    }
    let lock = h.lock()?;
    lock.save_state(&state)?;
    lock.release()?;
    Ok((source, comment_ids))
}

fn source_with_resumed_ticket_comment(
    adapter: &AdapterResult,
) -> Result<Source, Box<dyn std::error::Error>> {
    let mut with_new_comment = serde_json::to_value(adapter)?;
    *with_new_comment
        .pointer_mut("/tickets/3/comments")
        .ok_or("ticket 4 comments")? = json!([
        {
            "id": "comment-3",
            "author": "reviewer",
            "created_at": now()?,
            "updated_at": now()?,
        },
        {
            "id": "comment-3-resume",
            "author": "reviewer",
            "created_at": "2026-12-15T14:13:00Z",
            "updated_at": "2026-12-15T14:13:00Z",
        }
    ]);
    Ok(Source(serde_json::from_value(with_new_comment)?))
}

#[test]
fn unresolved_ticket_comments_allow_multiple_starts_in_one_pass() -> TestResult {
    let mut h = Harness::new(false)?;
    let config_path = h.root.join("config.toml");
    let config = fs::read_to_string(&config_path)?.replace(", \"resume\"", "");
    fs::write(&config_path, config)?;
    configure_multi_start_caps(&mut h, 3)?;
    let (source, comment_ids) = source_with_pending_comments(&h)?;
    let dispatcher = dispatcher_with(h.config()?, MultiAgentCommands::default());

    let report = run_pass_at(
        &h,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&source],
        &dispatcher,
    )?;
    let plan = report.plan.ok_or("plan")?;
    for id in &comment_ids {
        assert!(report.obsoleted_decisions.contains(id));
        assert!(!report.pending_decisions.contains(id));
    }
    assert_eq!(report.sent_decisions.len(), 3);
    assert_eq!(report.created_decisions.len(), 4);
    assert!(
        report
            .sent_decisions
            .iter()
            .all(|id| report.created_decisions.contains(id))
    );
    assert_eq!(report.counters.wakeups, 1);
    assert_eq!(dispatcher.commands.start_count(), 3);
    let deferred = plan
        .items
        .iter()
        .find(|item| item.reason == Reason::PassCapacity)
        .ok_or("deferred start")?;
    assert_eq!(deferred.candidate.work_id, format!("{REPO}#4"));
    let state = h.store.load_state()?.ok_or("state")?;
    for id in &report.created_decisions {
        assert_eq!(
            state
                .active_decision(id)
                .ok_or("start decision")?
                .kind()
                .as_str(),
            "issue_start"
        );
    }

    let config = fs::read_to_string(&config_path)?;
    fs::write(
        config_path,
        format!(
            "{config}\n[workflows.ticket.steps.resume]\non = [\"resume\"]\npriority = 10\naction = \"agent\"\nprompt = \"prompts/start.md\"\nvariables = [\"repo\", \"ticket.id\", \"ticket.description\", \"pr.head\"]\n"
        ),
    )?;
    dispatcher.config.configure_policy(&mut h.policy)?;
    let resumed_source = source_with_resumed_ticket_comment(&source.0)?;
    let next = run_pass_at(
        &h,
        minute_ts(14, 14)?,
        &dispatcher.commands,
        &[&resumed_source],
        &dispatcher,
    )?;
    assert_eq!(next.created_decisions.len(), 1);
    let resume_id = next.created_decisions.first().ok_or("resume comment")?;
    assert_eq!(next.sent_decisions, std::slice::from_ref(resume_id));
    assert!(next.plan.ok_or("plan")?.items.iter().any(|item| {
        item.candidate.id == deferred.candidate.id && item.reason == Reason::Blocked
    }));
    let sessions = &dispatcher.commands.state.borrow().sessions;
    let branches: BTreeSet<_> = sessions.iter().map(|session| &session.branch).collect();
    assert_eq!(branches.len(), 4);
    assert_eq!(dispatcher.commands.start_count(), 4);
    Ok(())
}

struct NewStartsCase<'a> {
    global_caps: &'a str,
    context_caps: &'a str,
    service_caps: &'a str,
    web_caps: Option<&'a str>,
    expected_value: usize,
    expected_origin: &'a str,
}

fn assert_new_starts_resolution(case: &NewStartsCase<'_>) -> TestResult {
    let h = Harness::new(false)?;
    let web_section = case.web_caps.map_or_else(String::new, |caps| {
        format!(
            r#"
[contexts.work.repositories."acme-corp/web"]
forge = "github"
checkout = "/tmp/acme-corp/web"
{caps}
"#
        )
    });
    let config_toml = format!(
        r#"version = 1
skills = ["implement", "tdd"]
{}
[defaults]
workflows = ["ticket"]
[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id", "ticket.description", "pr.head"]
[contexts.work]
bot = "work-bot"
{}
[contexts.work.repositories."acme-corp/service"]
forge = "github"
checkout = "/tmp/acme-corp/service"
{}
{web_section}
"#,
        case.global_caps, case.context_caps, case.service_caps,
    );
    fs::write(h.root.join("config.toml"), config_toml)?;

    let mut sources = RunSources::load_file(&h.root.join("config.toml"))?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    assert_eq!(
        sources.planning.caps.new_starts_per_pass, case.expected_value,
        "global={:?} context={:?} service={:?} web={:?}",
        case.global_caps, case.context_caps, case.service_caps, case.web_caps,
    );
    assert_eq!(
        sources.planning.effective_new_starts_per_pass_origin(),
        case.expected_origin,
        "global={:?} context={:?} service={:?} web={:?}",
        case.global_caps,
        case.context_caps,
        case.service_caps,
        case.web_caps,
    );
    Ok(())
}

#[test]
fn dispatch_honors_planning_caps_context_and_repo_overrides_and_default() -> TestResult {
    let cases = [
        NewStartsCase {
            global_caps: "",
            context_caps: "",
            service_caps: "",
            web_caps: None,
            expected_value: 1,
            expected_origin: "default",
        },
        NewStartsCase {
            global_caps: "[caps]\nnew_starts_per_pass = 3\n",
            context_caps: "",
            service_caps: "",
            web_caps: None,
            expected_value: 3,
            expected_origin: "global.caps",
        },
        NewStartsCase {
            global_caps: "[caps]\nnew_starts_per_pass = 4\n",
            context_caps: "[contexts.work.caps]\nnew_starts_per_pass = 2\n",
            service_caps: "",
            web_caps: None,
            expected_value: 2,
            expected_origin: "contexts.work",
        },
        NewStartsCase {
            global_caps: "[caps]\nnew_starts_per_pass = 4\n",
            context_caps: "[contexts.work.caps]\nnew_starts_per_pass = 2\n",
            service_caps: "[contexts.work.repositories.\"acme-corp/service\".caps]\nnew_starts_per_pass = 3\n",
            web_caps: None,
            expected_value: 3,
            expected_origin: "contexts.work.repositories.acme-corp/service",
        },
        NewStartsCase {
            global_caps: "[caps]\nnew_starts_per_pass = 1\n",
            context_caps: "",
            service_caps: "",
            web_caps: None,
            expected_value: 1,
            expected_origin: "global.caps",
        },
        NewStartsCase {
            global_caps: "[caps]\nnew_starts_per_pass = 4\n",
            context_caps: "",
            service_caps: "",
            web_caps: Some(
                "[contexts.work.repositories.\"acme-corp/web\".caps]\nnew_starts_per_pass = 2\n",
            ),
            expected_value: 2,
            expected_origin: "contexts.work.repositories.acme-corp/web",
        },
    ];

    for case in &cases {
        assert_new_starts_resolution(case)?;
    }
    Ok(())
}
