use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, ErrorCode, ExternalId, Forge, NonEmptyText, PartialError,
    PartialErrorScope, RepositoryId, Timestamp, Tracker,
};
use agent_supervisor_runtime::run::{
    DegradedScopes, ReevaluationOutcome, RunError, RunReport, evaluate_pending_decision,
};
use agent_supervisor_store::{
    derive_decision_id,
    store::{DecisionId, DecisionKind, DecisionRecord},
};

use super::{
    dispatch_support::{
        REPO,
        harness::{MutableAdapter, SpyNotifications, run_pass_at},
        minute_ts,
    },
    *,
};

type DoneFixture = (
    Harness,
    AdapterResult,
    MutableAdapter,
    WorkflowDispatcher<Commands>,
);

fn mutate_github_read(
    base: &AdapterResult,
    omit_tickets: bool,
    has_open_pr: bool,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, Box<dyn std::error::Error>> {
    let mut value = serde_json::to_value(base)?;
    if omit_tickets {
        *value.get_mut("tickets").ok_or("tickets")? = serde_json::json!([]);
    } else {
        *value
            .pointer_mut("/tickets/0/has_open_pull_request")
            .ok_or("has_open_pull_request")? = serde_json::json!(has_open_pr);
    }
    *value.get_mut("partial_errors").ok_or("partial_errors")? =
        serde_json::to_value(partial_errors)?;
    Ok(serde_json::from_value(value)?)
}

fn partial_error(
    scope: PartialErrorScope,
    message: &str,
) -> Result<PartialError, Box<dyn std::error::Error>> {
    Ok(PartialError::new(
        scope,
        Some(ErrorCode::parse("graphql_partial")?),
        NonEmptyText::parse(message)?,
    ))
}

fn run_minute(
    h: &Harness,
    source: &MutableAdapter,
    dispatcher: &WorkflowDispatcher<Commands>,
    minute: u8,
) -> Result<RunReport, RunError> {
    let at =
        Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z")).map_err(RunError::Validation)?;
    run_pass_at(h, at, &dispatcher.commands, &[source], dispatcher)
}

fn launch_and_mark_done(
    spy: Option<Rc<RefCell<Vec<String>>>>,
) -> Result<DoneFixture, Box<dyn std::error::Error>> {
    let h = Harness::new(false)?;
    let initial = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let source = MutableAdapter::new(initial.clone());
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: Commands::default(),
        notifications: match spy {
            Some(kinds) => Box::new(SpyNotifications(kinds)),
            None => Box::new(DisabledWakeupDispatcher),
        },
    };
    run_minute(&h, &source, &dispatcher, 0)?;
    assert_eq!(
        run_minute(&h, &source, &dispatcher, 2)?
            .sent_decisions
            .len(),
        1
    );
    dispatcher.commands.completion.set(Some(1));
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    Ok((h, initial, source, dispatcher))
}

#[test]
fn partial_github_read_defers_missing_pr_alert_until_complete_read() -> TestResult {
    let (h, initial, source, dispatcher) = launch_and_mark_done(None)?;

    source.set(mutate_github_read(
        &initial,
        true,
        false,
        vec![partial_error(
            PartialErrorScope::Repository {
                forge: Forge::Github,
                repository: RepositoryId::parse(REPO)?,
            },
            "Repository read failed",
        )?],
    )?);
    let partial_report = run_minute(&h, &source, &dispatcher, 4)?;
    assert_eq!(partial_report.partial_errors.len(), 1);
    let partial_state = h.store.load_state()?.ok_or("state")?;
    assert!(
        partial_state
            .adapter_memory(AdapterId::Github)
            .ok_or("adapter memory")?
            .tickets()
            .any(|key| key.as_str() == WORK)
    );
    assert!(
        !partial_state
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );

    source.set(mutate_github_read(
        &initial,
        false,
        false,
        vec![partial_error(
            PartialErrorScope::GithubPullRequests {
                repository: RepositoryId::parse(REPO)?,
            },
            "PR connection failed",
        )?],
    )?);
    run_minute(&h, &source, &dispatcher, 5)?;
    assert!(
        !h.store
            .load_state()?
            .ok_or("state")?
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );

    source.set(mutate_github_read(&initial, false, true, Vec::new())?);
    run_minute(&h, &source, &dispatcher, 6)?;
    assert!(
        !h.store
            .load_state()?
            .ok_or("state")?
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    Ok(())
}

#[test]
fn unrelated_repository_error_does_not_suppress_confirmed_missing_pr_alert() -> TestResult {
    let (h, initial, source, dispatcher) = launch_and_mark_done(None)?;

    source.set(mutate_github_read(
        &initial,
        true,
        false,
        vec![partial_error(
            PartialErrorScope::Ticket {
                tracker: Tracker::GithubIssues,
                id: ExternalId::parse("work-item")?,
            },
            "Ticket read failed",
        )?],
    )?);
    run_minute(&h, &source, &dispatcher, 3)?;
    assert!(
        !h.store
            .load_state()?
            .ok_or("state")?
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );

    source.set(mutate_github_read(
        &initial,
        false,
        false,
        vec![partial_error(
            PartialErrorScope::Repository {
                forge: Forge::Github,
                repository: RepositoryId::parse("acme-corp/other")?,
            },
            "Unrelated repository failed",
        )?],
    )?);
    let report = run_minute(&h, &source, &dispatcher, 8)?;
    assert_eq!(report.partial_errors.len(), 1);
    let alerted = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        alerted
            .decisions()
            .iter()
            .filter(|d| d.kind().as_str() == "finished_without_pr")
            .count(),
        1
    );

    source.set(mutate_github_read(&initial, false, true, Vec::new())?);
    run_minute(&h, &source, &dispatcher, 10)?;
    assert!(
        !h.store
            .load_state()?
            .ok_or("state")?
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    Ok(())
}

fn seed_stale_missing_pr_alert(h: &Harness) -> Result<DecisionRecord, Box<dyn std::error::Error>> {
    let lock = h.lock()?;
    let mut persisted = lock.load_state()?.ok_or("state")?;
    let origin_id = persisted
        .planning()
        .executions
        .get(WORK)
        .ok_or("execution")?
        .decision_id
        .clone();
    let origin = persisted
        .find_decision(&DecisionId::parse(&origin_id)?)
        .ok_or("origin")?
        .clone();
    let kind = DecisionKind::parse("finished_without_pr")?;
    let alert_id = derive_decision_id(&kind, origin.event_ids())?;
    let alert = DecisionRecord::new_pending(
        alert_id,
        kind,
        origin.event_ids().to_vec(),
        NonEmptyText::parse("Stale missing PR alert")?,
        minute_ts(14, 3)?,
    )?;
    persisted.insert_pending_decision(alert.clone())?;
    lock.save_state(&persisted)?;
    lock.release()?;
    Ok(alert)
}

#[test]
fn stale_missing_pr_alert_is_retired_when_linked_pr_appears_before_notification_or_incident()
-> TestResult {
    let sent_kinds = Rc::new(RefCell::new(Vec::new()));
    let (h, initial, source, dispatcher) = launch_and_mark_done(Some(Rc::clone(&sent_kinds)))?;

    let alert = seed_stale_missing_pr_alert(&h)?;
    let pr_partial = mutate_github_read(
        &initial,
        false,
        false,
        vec![partial_error(
            PartialErrorScope::GithubPullRequests {
                repository: RepositoryId::parse(REPO)?,
            },
            "PR connection failed",
        )?],
    )?;
    assert_eq!(
        evaluate_pending_decision(
            &alert,
            AdapterId::Github,
            &DegradedScopes::from_adapter_result(&pr_partial),
            &BTreeMap::from([(AdapterId::Github, pr_partial)]),
        ),
        ReevaluationOutcome::DeferredDegraded
    );

    let with_pr = mutate_github_read(&initial, false, true, Vec::new())?;
    let outcome = evaluate_pending_decision(
        &alert,
        AdapterId::Github,
        &DegradedScopes::from_adapter_result(&with_pr),
        &BTreeMap::from([(AdapterId::Github, with_pr.clone())]),
    );
    assert!(matches!(outcome, ReevaluationOutcome::Obsolete { .. }));

    source.set(with_pr);
    let report = run_minute(&h, &source, &dispatcher, 14)?;
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(
        !state
            .decisions()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr")
    );
    assert!(
        state
            .history()
            .iter()
            .any(|d| d.kind().as_str() == "finished_without_pr"
                && d.status() == DecisionStatus::Obsolete)
    );
    assert!(sent_kinds.borrow().is_empty(), "stale alert was notified");
    assert!(report.sent_decisions.is_empty());
    Ok(())
}
