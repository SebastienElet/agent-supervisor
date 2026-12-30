use std::{cell::RefCell, num::NonZeroU32};

use agent_supervisor_collect::{
    bitbucket::{BitbucketConfig, digest_bitbucket},
    linear::parse_response as parse_linear_response,
};
use agent_supervisor_domain::{
    AdapterResult, PartialError, PartialErrorScope, RepositoryId, Timestamp,
};
use agent_supervisor_planning::HandledGuard;
use agent_supervisor_runtime::run::{RunReport, WakeupBatch, WakeupOutcome};
use agent_supervisor_store::store::{DecisionStatus, StateStore};
use agent_supervisor_webhook::WebhookBatch as _;
use serde_json::{Value, json};

use super::*;

struct SpyNotifications {
    sent_kinds: Rc<RefCell<Vec<String>>>,
}

impl WakeupDispatcher for SpyNotifications {
    fn dispatch_to_target(
        &self,
        _target: &agent_supervisor_runtime::webhook::WebhookRouteTarget,
        batch: &WakeupBatch,
    ) -> Result<
        (
            WakeupOutcome,
            Option<agent_supervisor_webhook::WebhookDelivery>,
        ),
        RunError,
    > {
        for meta in batch
            .decision_metadata()
            .map_err(|err| RunError::WakeupDispatch {
                message: err.to_string(),
            })?
        {
            self.sent_kinds.borrow_mut().push(meta.kind);
        }
        Ok((WakeupOutcome::Sent, None))
    }
}

struct DemoHarness {
    state_dir: std::path::PathBuf,
    dispatcher: WorkflowDispatcher<DispatchFixtureCommands>,
    policies: RunPolicies,
    sent_kinds: Rc<RefCell<Vec<String>>>,
}

impl DemoHarness {
    fn new() -> Result<Self, Box<dyn Error>> {
        let root = temp_dir("demo-finished-without-pr")?;
        let path = write_bitbucket_linear_config(&root, "bitbucket")?;
        let sources = load_sources(&path)?;
        let mut config = sources.dispatch.ok_or("dispatch config")?;
        config.completion_confirm_secs = NonZeroU32::new(60).ok_or("confirm secs")?;
        let sent_kinds = Rc::new(RefCell::new(Vec::new()));
        Ok(Self {
            state_dir: root.join("state"),
            dispatcher: WorkflowDispatcher {
                config,
                commands: DispatchFixtureCommands::default(),
                notifications: Box::new(SpyNotifications {
                    sent_kinds: Rc::clone(&sent_kinds),
                }),
            },
            policies: RunPolicies {
                planning: sources.planning,
                ..RunPolicies::default()
            },
            sent_kinds,
        })
    }

    fn store(&self) -> StateStore {
        StateStore::new(self.state_dir.clone(), RunMode::Live)
    }

    fn pass(&self, minute: u8, forge: Option<&AdapterResult>) -> Result<RunReport, Box<dyn Error>> {
        let now = ts(&format!("2026-12-16T11:{minute:02}:00Z"))?;
        let linear = StaticAdapter {
            id: AdapterId::Linear,
            result: demo_linear_in_progress(now.clone())?,
        };
        let forge_adapter = forge.map(|result| StaticAdapter {
            id: result.adapter(),
            result: result.clone(),
        });
        let mut adapters: Vec<&dyn AdapterSource> = vec![&linear];
        adapters.extend(
            forge_adapter
                .as_ref()
                .map(|source| source as &dyn AdapterSource),
        );
        Ok(run_pass_with_planning(
            &self.store(),
            now,
            &self.dispatcher.commands,
            &adapters,
            &Quota,
            &self.dispatcher,
            &self.policies,
        )?)
    }

    fn start_agent(&self) -> TestResult {
        self.pass(0, None)?;
        assert_eq!(self.pass(2, None)?.sent_decisions.len(), 1);
        Ok(())
    }
}

fn demo_linear_in_progress(now: Timestamp) -> Result<AdapterResult, Box<dyn Error>> {
    let body = json!({
        "data": {
            "issues": {
                "nodes": [{
                    "id": "linear-uuid-42",
                    "identifier": "ACME-42",
                    "title": "Fix missing PR incident recovery",
                    "state": {"type": "started"},
                    "createdAt": "2026-12-15T14:00:00Z",
                    "updatedAt": "2026-12-16T11:00:00Z",
                    "priority": 2,
                    "description": "ACME-42 description",
                    "creator": {"id": "linear-user-1"},
                    "assignee": {"id": "linear-user-1"},
                    "labels": {"nodes": [], "pageInfo": {"hasNextPage": false}},
                    "comments": {"nodes": [], "pageInfo": {"hasNextPage": false}}
                }],
                "pageInfo": {"hasNextPage": false}
            }
        }
    })
    .to_string();
    Ok(parse_linear_response(&body, now)?)
}

fn demo_pr_fixture(
    title: &str,
    branch: &str,
    step_state: &str,
) -> Result<AdapterResult, Box<dyn Error>> {
    let path = format!("/repositories/{REPO}/pullrequests?state=OPEN&pagelen=50");
    let mut fixtures = bitbucket_responses_json(step_state, step_state, 0);
    let pr = fixtures
        .get_mut(&path)
        .and_then(|list| list.pointer_mut("/values/0"))
        .and_then(Value::as_object_mut)
        .ok_or("fixture PR")?;
    pr.insert("title".to_owned(), json!(title));
    pr.insert(
        "source".to_owned(),
        json!({
            "commit": { "hash": SHORT_SHA },
            "branch": { "name": branch },
        }),
    );
    let config = BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?;
    Ok(digest_bitbucket(
        &config,
        None,
        ts("2026-12-16T11:20:00Z")?,
        &StubBktTransport(fixtures),
    )?)
}

fn demo_item(
    report: &RunReport,
) -> Result<&agent_supervisor_runtime::plan::PlannedItem, Box<dyn Error>> {
    report
        .plan
        .as_ref()
        .ok_or("plan")?
        .items
        .iter()
        .find(|item| item.candidate.work_id == "ACME-42")
        .ok_or_else(|| "ACME-42 planned item".into())
}

#[test]
fn confirmed_finish_without_pr_persists_notifies_once_and_survives_terminal_loss() -> TestResult {
    let h = DemoHarness::new()?;
    let empty_forge = demo_pr_fixture("Unrelated PR", "feature/unrelated", "SUCCESSFUL")?;
    h.start_agent()?;

    let commands = &h.dispatcher.commands;
    commands.completion.set(Some(1));
    commands.seq.set(3);
    "done".clone_into(&mut commands.status.borrow_mut());

    let observed = h.pass(12, Some(&empty_forge))?;
    assert!(observed.sent_decisions.is_empty());
    assert!(h.sent_kinds.borrow().is_empty());

    let confirmed = h.pass(13, Some(&empty_forge))?;
    assert_eq!(*h.sent_kinds.borrow(), vec!["finished_without_pr"]);
    let item = demo_item(&confirmed)?;
    assert_eq!(item.reason, Reason::Handled);
    assert_eq!(item.handled_guard, Some(HandledGuard::FinishedWithoutPr));
    assert_eq!(item.explanation, "EXCLUDED HANDLED finished_without_pr");

    commands.has_agent.set(false);
    let after_loss = h.pass(20, Some(&empty_forge))?;
    let reloaded = h.store().load_state()?.ok_or("reloaded state")?;
    let alerts: Vec<_> = reloaded
        .decisions()
        .iter()
        .filter(|decision| decision.kind().as_str() == "finished_without_pr")
        .collect();
    assert_eq!(alerts.len(), 1);
    assert_eq!(
        alerts.first().map(|d| d.status()),
        Some(DecisionStatus::Sent)
    );
    assert_eq!(*h.sent_kinds.borrow(), vec!["finished_without_pr"]);
    let prompt_count = commands
        .calls
        .borrow()
        .iter()
        .filter(|(program, args)| {
            program == "herdr" && args.get(1).is_some_and(|sub| sub == "prompt")
        })
        .count();
    assert_eq!(prompt_count, 1);

    let item = demo_item(&after_loss)?;
    assert_eq!(item.reason, Reason::Handled);
    assert_eq!(item.handled_guard, Some(HandledGuard::FinishedWithoutPr));
    assert_eq!(item.explanation, "EXCLUDED HANDLED finished_without_pr");

    let repeat = h.pass(25, Some(&empty_forge))?;
    assert!(repeat.sent_decisions.is_empty());
    assert_eq!(*h.sent_kinds.borrow(), vec!["finished_without_pr"]);
    assert_eq!(
        demo_item(&repeat)?.explanation,
        "EXCLUDED HANDLED finished_without_pr"
    );
    Ok(())
}

#[test]
fn terminal_loss_after_observed_completion_without_pr_persists_and_notifies_once() -> TestResult {
    let h = DemoHarness::new()?;
    let empty_forge = demo_pr_fixture("Unrelated PR", "feature/unrelated", "SUCCESSFUL")?;
    h.start_agent()?;

    let commands = &h.dispatcher.commands;
    commands.completion.set(Some(1));
    commands.seq.set(3);
    "done".clone_into(&mut commands.status.borrow_mut());
    h.pass(12, Some(&empty_forge))?;
    assert!(h.sent_kinds.borrow().is_empty());

    commands.has_agent.set(false);
    let after_loss = h.pass(13, Some(&empty_forge))?;
    let reloaded = h.store().load_state()?.ok_or("reloaded state")?;
    let alerts: Vec<_> = reloaded
        .decisions()
        .iter()
        .filter(|decision| decision.kind().as_str() == "finished_without_pr")
        .collect();
    assert_eq!(alerts.len(), 1);
    assert_eq!(
        alerts.first().map(|d| d.status()),
        Some(DecisionStatus::Sent)
    );
    assert_eq!(*h.sent_kinds.borrow(), vec!["finished_without_pr"]);
    assert_eq!(
        demo_item(&after_loss)?.explanation,
        "EXCLUDED HANDLED finished_without_pr"
    );
    Ok(())
}

#[test]
fn linked_pr_after_terminal_loss_resolves_finished_without_pr_and_moves_to_pr_path() -> TestResult {
    let h = DemoHarness::new()?;
    let empty_forge = demo_pr_fixture("Unrelated PR", "feature/unrelated", "SUCCESSFUL")?;
    h.start_agent()?;

    let commands = &h.dispatcher.commands;
    commands.completion.set(Some(1));
    commands.seq.set(3);
    "done".clone_into(&mut commands.status.borrow_mut());
    h.pass(12, Some(&empty_forge))?;
    h.pass(13, Some(&empty_forge))?;
    commands.has_agent.set(false);
    h.pass(18, Some(&empty_forge))?;
    assert_eq!(*h.sent_kinds.borrow(), vec!["finished_without_pr"]);

    let linked_forge = demo_pr_fixture("Implement ACME-42", "feature/acme-42", "FAILED")?;
    let resolved = h.pass(22, Some(&linked_forge))?;
    let reloaded = h.store().load_state()?.ok_or("reloaded state")?;
    assert!(
        reloaded
            .decisions()
            .iter()
            .all(|decision| decision.kind().as_str() != "finished_without_pr")
    );
    assert!(reloaded.history().iter().any(|decision| {
        decision.kind().as_str() == "finished_without_pr"
            && decision.status() == DecisionStatus::Obsolete
    }));
    let ticket_item = demo_item(&resolved)?;
    assert_eq!(ticket_item.reason, Reason::LinkedPr);
    assert_eq!(ticket_item.handled_guard, None);
    let plan = resolved.plan.as_ref().ok_or("plan")?;
    assert!(
        plan.items
            .iter()
            .any(|item| { item.candidate.work_id == format!("pr:bitbucket:{REPO}#42") })
    );
    Ok(())
}

#[test]
fn degraded_pr_read_after_terminal_loss_defers_pending_finished_without_pr_notification()
-> TestResult {
    let h = DemoHarness::new()?;
    let empty_forge = demo_pr_fixture("Unrelated PR", "feature/unrelated", "SUCCESSFUL")?;
    let silent = WorkflowDispatcher {
        config: h.dispatcher.config.clone(),
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let now0 = ts("2026-12-16T11:00:00Z")?;
    let linear0 = StaticAdapter {
        id: AdapterId::Linear,
        result: demo_linear_in_progress(now0)?,
    };
    run_pass_with_planning(
        &h.store(),
        ts("2026-12-16T11:00:00Z")?,
        &silent.commands,
        &[&linear0],
        &Quota,
        &silent,
        &h.policies,
    )?;
    run_pass_with_planning(
        &h.store(),
        ts("2026-12-16T11:02:00Z")?,
        &silent.commands,
        &[&linear0],
        &Quota,
        &silent,
        &h.policies,
    )?;
    silent.commands.completion.set(Some(1));
    silent.commands.seq.set(3);
    "done".clone_into(&mut silent.commands.status.borrow_mut());
    for minute in [12u8, 13u8] {
        let now = ts(&format!("2026-12-16T11:{minute:02}:00Z"))?;
        let linear = StaticAdapter {
            id: AdapterId::Linear,
            result: demo_linear_in_progress(now.clone())?,
        };
        let forge = StaticAdapter {
            id: AdapterId::Bitbucket,
            result: empty_forge.clone(),
        };
        run_pass_with_planning(
            &h.store(),
            now,
            &silent.commands,
            &[&linear, &forge],
            &Quota,
            &silent,
            &h.policies,
        )?;
    }

    h.dispatcher.commands.has_agent.set(false);
    let mut degraded = serde_json::to_value(&empty_forge)?;
    *degraded.get_mut("pull_requests").ok_or("pull requests")? = json!([]);
    *degraded.get_mut("partial_errors").ok_or("partial errors")? = json!([PartialError::new(
        PartialErrorScope::Repository {
            forge: Forge::Bitbucket,
            repository: RepositoryId::parse(REPO)?,
        },
        None,
        NonEmptyText::parse("Bitbucket unavailable")?,
    )]);
    let degraded_forge: AdapterResult = serde_json::from_value(degraded)?;
    h.pass(18, Some(&degraded_forge))?;
    assert!(h.sent_kinds.borrow().is_empty());
    let still_pending = h.store().load_state()?.ok_or("state during outage")?;
    assert!(still_pending.decisions().iter().any(|decision| {
        decision.kind().as_str() == "finished_without_pr"
            && decision.status() == DecisionStatus::Pending
    }));

    h.pass(20, Some(&empty_forge))?;
    assert_eq!(*h.sent_kinds.borrow(), vec!["finished_without_pr"]);
    Ok(())
}
