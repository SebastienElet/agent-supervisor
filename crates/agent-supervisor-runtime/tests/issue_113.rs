#[path = "../../../tests/support/planning.rs"]
#[expect(
    dead_code,
    reason = "this suite uses only the planned dispatcher fixture"
)]
mod scheduling;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    env,
    error::Error,
    fs, io,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption, ConsumptionUnit,
    ExternalId, HerdrId, NonEmptyText, RepositoryId, SCHEMA_VERSION, Ticket, TicketInput,
    TicketKey, TicketState, Timestamp, Tracker,
};
use agent_supervisor_planning::{
    CapacityCaps, Reason, RepositoryPolicy, RepositoryRule, SchedulingMetadata,
};
use agent_supervisor_process::{
    herdr::{
        ActiveWorktree, AgentSnapshot, AgentSnapshotInput, HerdrError, HerdrSnapshot,
        HerdrSnapshotInput, SnapshotCounters, parse_snapshot_str,
    },
    route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
};
use agent_supervisor_runtime::{
    observations::Observations,
    plan::PlanPolicy,
    projection::{decision_rows, queue_rows},
    run::{
        AdapterSource, HerdrSource, RunError, RunPolicies, RunReport, WakeupBatch,
        WakeupDispatcher, WakeupOutcome, run_pass_with_sources,
    },
};
use agent_supervisor_store::{
    claims::{ActionMarker, ClaimAcquisition, ClaimNumber, ClaimStore, ExecutionId, ManualClock},
    planning::{Reservation, ReservationDelivery},
    store::{DecisionRecord, DecisionStatus, RunLockAcquisition, RunMode, StateStore},
};
use agent_supervisor_webhook::{
    WebhookConfig, WebhookError, WebhookHttpResponse, WebhookPayload, WebhookRequest,
    WebhookSecret, WebhookTransport, WebhookUrl, WebhookWakeupDispatcher,
};
use serde_json::{Value, json};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct RecordingWebhookTransport {
    requests: RefCell<Vec<WebhookRequest>>,
}

impl RecordingWebhookTransport {
    const fn new() -> Self {
        Self {
            requests: RefCell::new(Vec::new()),
        }
    }
}

impl WebhookTransport for RecordingWebhookTransport {
    fn send(&self, request: &WebhookRequest) -> Result<WebhookHttpResponse, WebhookError> {
        self.requests.borrow_mut().push(request.clone());
        Ok(WebhookHttpResponse { status_code: 202 })
    }
}

struct FailingUncertainDispatcher {
    calls: RefCell<usize>,
}

impl WakeupDispatcher for FailingUncertainDispatcher {
    fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        *self.calls.borrow_mut() += 1;
        Err(RunError::WakeupDispatch {
            message: "connection reset after request write".to_owned(),
        })
    }
}

struct StubHerdr {
    snapshot: HerdrSnapshot,
    worktrees: Vec<ActiveWorktree>,
}

impl StubHerdr {
    fn empty() -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            snapshot: parse_snapshot_str(include_str!(
                "../../../tests/fixtures/herdr/snapshot_no_agents.json"
            ))?,
            worktrees: Vec::new(),
        })
    }

    fn with_active_issue(key: &str) -> Result<Self, Box<dyn Error>> {
        let mut raw = serde_json::to_value(Self::empty()?.snapshot)?;
        raw.as_object_mut()
            .ok_or("herdr object")?
            .insert("active_issue_sessions".into(), json!([key]));
        Ok(Self {
            snapshot: serde_json::from_value(raw)?,
            worktrees: Vec::new(),
        })
    }

    fn with_agent(
        workspace_id: &str,
        status: AgentStatus,
        issue_key: Option<&str>,
    ) -> Result<Self, Box<dyn Error>> {
        let issue = issue_key.map(TicketKey::parse).transpose()?;
        let agent = AgentSnapshot::new(AgentSnapshotInput {
            terminal_id: HerdrId::parse("term-issue-11")?,
            workspace_id: HerdrId::parse(workspace_id)?,
            tab_id: HerdrId::parse("tab-1")?,
            pane_id: HerdrId::parse("pane-1")?,
            agent: Some(NonEmptyText::parse("codex")?),
            status,
            focused: false,
            revision: 1,
            state_change_seq: 2,
            completion_seq: (status == AgentStatus::Done).then_some(1),
            issue_key: issue.clone(),
            repository: Some(RepositoryId::parse("acme-corp/service")?),
        });
        let snapshot = HerdrSnapshot::new(HerdrSnapshotInput {
            schema_version: SCHEMA_VERSION,
            herdr_version: NonEmptyText::parse("0.5.0")?,
            protocol: std::num::NonZeroU32::new(1).ok_or("protocol")?,
            counters: SnapshotCounters {
                workspaces: 1,
                tabs: 1,
                panes: 1,
                agents: 1,
                idle: u64::from(status == AgentStatus::Idle),
                working: u64::from(status == AgentStatus::Working),
                blocked: u64::from(status == AgentStatus::Blocked),
                done: u64::from(status == AgentStatus::Done),
                unknown: u64::from(status == AgentStatus::Unknown),
            },
            agents: vec![agent],
            active_issue_sessions: if status == AgentStatus::Done {
                Vec::new()
            } else {
                issue.into_iter().collect()
            },
        })?;
        Ok(Self {
            snapshot,
            worktrees: Vec::new(),
        })
    }
}

impl HerdrSource for StubHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.snapshot.clone())
    }

    fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        Ok((self.snapshot.clone(), self.worktrees.clone()))
    }
}

struct EligibleCodex;

impl CodexbarRunner for EligibleCodex {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("provider unavailable".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../tests/fixtures/codexbar/codex_usage_ok.json").to_owned(),
            stderr: String::new(),
        })
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex || window != GuardWindow::Weekly {
            return Err(RunnerError::SpawnFailed("guard unavailable".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../tests/fixtures/codexbar/codex_guard_ok.json").to_owned(),
            stderr: String::new(),
        })
    }
}

struct GithubTickets {
    tickets: Vec<Ticket>,
}

impl AdapterSource for GithubTickets {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        AdapterResult::new(AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter: AdapterId::Github,
            collected_at,
            api_consumption: ApiConsumption::new(
                ConsumptionUnit::Points,
                1,
                Some(4999),
                Some(5000),
                None,
            )
            .map_err(RunError::Validation)?,
            pull_requests: Vec::new(),
            tickets: self.tickets.clone(),
            partial_errors: Vec::new(),
        })
        .map_err(RunError::Validation)
    }
}

struct Harness {
    root: PathBuf,
    store: StateStore,
    policies: RunPolicies,
    dispatcher:
        scheduling::PlannedDispatcher<Box<WebhookWakeupDispatcher<RecordingWebhookTransport>>>,
}

impl Harness {
    fn new() -> Result<Self, Box<dyn Error>> {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "agent-supervisor-issue-113-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir(&root)?;
        let planning = PlanPolicy {
            repositories: BTreeMap::from([(
                RepositoryId::parse("acme-corp/service")?,
                RepositoryRule {
                    policy: RepositoryPolicy::Trusted,
                    user: Some("acme-user".to_owned()),
                    active_cap: None,
                },
            )]),
            caps: CapacityCaps::default(),
            ..PlanPolicy::default()
        };
        Ok(Self {
            store: StateStore::new(&root, RunMode::Live),
            root,
            policies: RunPolicies {
                planning,
                ..RunPolicies::default()
            },
            dispatcher: scheduling::PlannedDispatcher(Box::new(WebhookWakeupDispatcher::new(
                WebhookConfig::new(
                    WebhookUrl::parse("https://webhook.invalid/issue-113")?,
                    WebhookSecret::parse("issue-113-synthetic-secret")?,
                ),
                RecordingWebhookTransport::new(),
            ))),
        })
    }

    fn pass(
        &self,
        at: &str,
        herdr: &dyn HerdrSource,
        tickets: Vec<Ticket>,
    ) -> Result<RunReport, RunError> {
        let adapter = GithubTickets { tickets };
        run_pass_with_sources(
            &self.store,
            Timestamp::parse(at).map_err(RunError::Validation)?,
            herdr,
            &[&adapter],
            &EligibleCodex,
            &self.dispatcher,
            &self.policies,
        )
    }

    fn deliveries(&self) -> Result<Vec<WebhookPayload>, serde_json::Error> {
        self.dispatcher
            .transport()
            .requests
            .borrow()
            .iter()
            .map(|req| serde_json::from_slice(&req.body))
            .collect()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn eligible_issue(at: &str, state: &str, linked_pr: bool) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        scheduling: SchedulingMetadata {
            author: Some("acme-user".to_owned()),
            complete: true,
            ..Default::default()
        },
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse("11")?,
        key: TicketKey::parse("acme-corp/service#11")?,
        title: NonEmptyText::parse("Structured open issue")?,
        state: TicketState::parse(state)?,
        updated_at: Timestamp::parse(at)?,
        coordinator: None,
        has_open_pull_request: linked_pr,
        comments: Vec::new(),
    })?)
}

#[test]
fn unclaimed_issue_start_retries_at_30_minutes_under_original_id_without_second_slot()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let herdr = StubHerdr::empty()?;
    let ticket = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;

    let baseline = h.pass("2026-12-15T14:00:00Z", &herdr, vec![ticket.clone()])?;
    assert_eq!(baseline.pending_decisions.len(), 1);
    let decision_id = baseline
        .pending_decisions
        .first()
        .ok_or("baseline decision")?
        .clone();

    let first = h.pass("2026-12-15T14:02:00Z", &herdr, vec![ticket.clone()])?;
    assert_eq!(first.sent_decisions, vec![decision_id.clone()]);
    assert_eq!(first.plan.as_ref().ok_or("plan")?.capacity.active.used, 0);
    assert_eq!(h.deliveries()?.len(), 1);
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state")?
            .active_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );

    let before_timeout = h.pass("2026-12-15T14:31:00Z", &herdr, vec![ticket.clone()])?;
    assert!(before_timeout.sent_decisions.is_empty());
    assert_eq!(h.deliveries()?.len(), 1);
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state")?
            .active_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );

    let retry = h.pass("2026-12-15T14:32:00Z", &herdr, vec![ticket.clone()])?;
    assert_eq!(retry.sent_decisions, vec![decision_id.clone()]);
    assert_eq!(retry.plan.as_ref().ok_or("plan")?.capacity.active.used, 0);
    let deliveries = h.deliveries()?;
    assert_eq!(deliveries.len(), 2);
    let second = deliveries.get(1).ok_or("second delivery")?;
    let meta = second.decisions.first().ok_or("retry meta")?;
    assert_eq!(meta.id, decision_id.as_str());
    assert_eq!(meta.attempt, 2);

    let after_retry = h.pass("2026-12-15T14:52:00Z", &herdr, vec![ticket])?;
    assert!(after_retry.sent_decisions.is_empty());
    assert_eq!(h.deliveries()?.len(), 2);
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state")?
            .active_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );
    Ok(())
}

#[test]
fn renewed_lease_and_completion_suppress_issue_start_retries() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let herdr = StubHerdr::empty()?;
    let ticket = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
    let clock = ManualClock::new(Timestamp::parse("2026-12-15T14:02:00Z")?);

    h.pass("2026-12-15T14:00:00Z", &herdr, vec![ticket.clone()])?;
    let sent = h.pass("2026-12-15T14:02:00Z", &herdr, vec![ticket.clone()])?;
    let id = sent.sent_decisions.first().ok_or("sent id")?.clone();
    let claims = ClaimStore::from_store(&h.store);
    let state = h.store.load_state()?.ok_or("state")?;
    let ClaimAcquisition::Acquired(lease) = claims.try_acquire_for_decision(
        state.active_decision(&id).ok_or("decision")?,
        &ExecutionId::parse("issue-routine")?,
        &clock,
    )?
    else {
        return Err("expected lease acquisition".into());
    };
    let token = lease.token();

    for minute in ["14:17:00Z", "14:32:00Z", "14:47:00Z"] {
        clock.advance(Duration::from_mins(15))?;
        claims.renew_lease(&token, &clock)?;
        let report = h.pass(
            &format!("2026-12-15T{minute}"),
            &herdr,
            vec![ticket.clone()],
        )?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(h.deliveries()?.len(), 1);
    }

    let mut actions = Vec::new();
    claims.execute_guarded(&token, &clock, |auth| -> Result<(), io::Error> {
        actions.push(auth.marker());
        Ok(())
    })?;
    claims.complete_lease(&token, None, &clock)?;
    assert_eq!(actions.len(), 1);

    for at in ["2026-12-15T14:52:00Z", "2026-12-15T15:25:00Z"] {
        let completed = h.pass(at, &herdr, vec![ticket.clone()])?;
        assert!(
            completed.sent_decisions.is_empty(),
            "completed issue_start must not retry at {at}"
        );
        assert!(
            completed.created_decisions.is_empty(),
            "completed issue_start must not re-enqueue unchanged ticket at {at}"
        );
        assert_eq!(h.deliveries()?.len(), 1);
        let persisted = h.store.load_state()?.ok_or("state")?;
        assert!(persisted.active_decision(&id).is_none());
        assert_eq!(
            persisted
                .historical_decision(&id)
                .map(DecisionRecord::status),
            Some(DecisionStatus::Handled)
        );
    }
    Ok(())
}

#[test]
fn timeout_rechecks_pr_session_and_eligibility() -> Result<(), Box<dyn Error>> {
    {
        let h = Harness::new()?;
        let herdr = StubHerdr::empty()?;
        let open = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
        h.pass("2026-12-15T14:00:00Z", &herdr, vec![open.clone()])?;
        let sent = h.pass("2026-12-15T14:02:00Z", &herdr, vec![open])?;
        let id = sent.sent_decisions.first().ok_or("id")?.clone();
        let with_pr = eligible_issue("2026-12-15T14:00:00Z", "open", true)?;
        let after = h.pass("2026-12-15T14:32:00Z", &herdr, vec![with_pr])?;
        assert!(after.sent_decisions.is_empty());
        assert!(after.obsoleted_decisions.contains(&id));
        assert_eq!(h.deliveries()?.len(), 1);
    }

    {
        let h = Harness::new()?;
        let empty = StubHerdr::empty()?;
        let open = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
        h.pass("2026-12-15T14:00:00Z", &empty, vec![open.clone()])?;
        h.pass("2026-12-15T14:02:00Z", &empty, vec![open.clone()])?;
        let active = StubHerdr::with_active_issue("acme-corp/service#11")?;
        let after = h.pass("2026-12-15T14:32:00Z", &active, vec![open])?;
        assert!(after.sent_decisions.is_empty());
        assert_eq!(h.deliveries()?.len(), 1);
        assert!(
            after
                .plan
                .ok_or("plan")?
                .items
                .iter()
                .any(|item| item.reason == Reason::ActiveSession)
        );
    }

    {
        let h = Harness::new()?;
        let herdr = StubHerdr::empty()?;
        let open = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
        h.pass("2026-12-15T14:00:00Z", &herdr, vec![open.clone()])?;
        let sent = h.pass("2026-12-15T14:02:00Z", &herdr, vec![open])?;
        let id = sent.sent_decisions.first().ok_or("id")?.clone();
        let no_agent = Ticket::new(TicketInput {
            scheduling: SchedulingMetadata {
                author: Some("acme-user".to_owned()),
                labels: vec!["no-agent".to_owned()],
                complete: true,
                ..Default::default()
            },
            tracker: Tracker::GithubIssues,
            id: ExternalId::parse("11")?,
            key: TicketKey::parse("acme-corp/service#11")?,
            title: NonEmptyText::parse("Structured open issue")?,
            state: TicketState::parse("open")?,
            updated_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
            coordinator: None,
            has_open_pull_request: false,
            comments: Vec::new(),
        })?;
        let after = h.pass("2026-12-15T14:32:00Z", &herdr, vec![no_agent])?;
        assert!(after.sent_decisions.is_empty());
        assert!(after.obsoleted_decisions.contains(&id));
        assert_eq!(h.deliveries()?.len(), 1);
    }
    Ok(())
}

#[test]
fn timeout_rechecks_action_traces() -> Result<(), Box<dyn Error>> {
    {
        let h = Harness::new()?;
        let empty = StubHerdr::empty()?;
        let open = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
        h.pass("2026-12-15T14:00:00Z", &empty, vec![open.clone()])?;
        let sent = h.pass("2026-12-15T14:02:00Z", &empty, vec![open.clone()])?;
        let id = sent.sent_decisions.first().ok_or("id")?.clone();
        let marker = ActionMarker::new(id.clone(), ClaimNumber::first()).render_token();
        let traced_herdr = StubHerdr::with_agent(&marker, AgentStatus::Done, None)?;
        let after = h.pass("2026-12-15T14:32:00Z", &traced_herdr, vec![open])?;
        assert!(after.sent_decisions.is_empty());
        assert!(after.created_decisions.is_empty());
        assert_eq!(h.deliveries()?.len(), 1);
        let persisted = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            persisted
                .historical_decision(&id)
                .map(DecisionRecord::status),
            Some(DecisionStatus::Handled)
        );
        assert!(h.store.read_handled_record(&id)?.is_some());
    }

    {
        let h = Harness::new()?;
        let empty = StubHerdr::empty()?;
        let open = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
        h.pass("2026-12-15T14:00:00Z", &empty, vec![open.clone()])?;
        let sent = h.pass("2026-12-15T14:02:00Z", &empty, vec![open.clone()])?;
        let id = sent.sent_decisions.first().ok_or("id")?.clone();
        let done_herdr = StubHerdr::with_agent(
            "ws-issue-11",
            AgentStatus::Done,
            Some("acme-corp/service#11"),
        )?;
        let after = h.pass("2026-12-15T14:32:00Z", &done_herdr, vec![open])?;
        assert!(after.sent_decisions.is_empty());
        assert_eq!(h.deliveries()?.len(), 1);
        let persisted = h.store.load_state()?.ok_or("state")?;
        let decision = persisted.active_decision(&id).ok_or("awaiting human")?;
        assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
        let reason = decision
            .transitions()
            .last()
            .and_then(|t| t.reason())
            .map(|r| r.as_str().to_ascii_lowercase())
            .unwrap_or_default();
        assert!(reason.contains("trace") || reason.contains("uncertain"));
        assert!(reason.contains("relaunch"));
    }
    Ok(())
}

#[test]
fn uncertain_delivery_and_pending_lease_expose_reason_and_prevent_duplicate_dispatch()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let herdr = StubHerdr::empty()?;
    let open = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
    let baseline = h.pass("2026-12-15T14:00:00Z", &herdr, vec![open.clone()])?;
    let id = baseline.pending_decisions.first().ok_or("id")?.clone();

    let adapter = GithubTickets {
        tickets: vec![open.clone()],
    };
    let failing = FailingUncertainDispatcher {
        calls: RefCell::new(0),
    };
    assert!(
        run_pass_with_sources(
            &h.store,
            Timestamp::parse("2026-12-15T14:02:00Z")?,
            &herdr,
            &[&adapter],
            &EligibleCodex,
            &failing,
            &h.policies,
        )
        .is_err()
    );

    let waiting = h.pass("2026-12-15T14:14:00Z", &herdr, vec![open.clone()])?;
    assert!(waiting.sent_decisions.is_empty());
    assert_eq!(h.deliveries()?.len(), 0);
    let plan = waiting.plan.as_ref().ok_or("plan")?;
    let item = plan
        .items
        .iter()
        .find(|item| item.candidate.id == id.as_str())
        .ok_or("planned item")?;
    assert_eq!(item.reason, Reason::Retry);
    assert_eq!(
        item.next_retry_at,
        Some(Timestamp::parse("2026-12-15T14:32:00Z")?)
    );
    let explanation = item.explanation.to_ascii_lowercase();
    assert!(
        explanation.contains("uncertain"),
        "expected uncertain reason in `{}`",
        item.explanation
    );
    assert!(
        explanation.contains("relaunch"),
        "expected recovery action in `{}`",
        item.explanation
    );

    let persisted = h.store.load_state()?.ok_or("state")?;
    let observations = Observations::load(h.store.paths())?;
    let rows = decision_rows(
        &persisted,
        &h.store,
        &Timestamp::parse("2026-12-15T14:14:00Z")?,
        &observations,
    )?;
    let row = rows
        .iter()
        .find(|row| row.id == id.as_str())
        .ok_or("decision row")?;
    assert!(
        row.pending_blocker
            .is_some_and(|b| b.to_ascii_lowercase().contains("uncertain"))
    );
    assert_eq!(
        row.next_retry_at,
        Some(Timestamp::parse("2026-12-15T14:32:00Z")?)
    );
    let mut live_state = persisted;
    live_state.set_live_adapters(&observations.adapters);
    let queue = queue_rows(&live_state, &rows);
    let qrow = queue.first().ok_or("queue row")?;
    assert!(
        qrow.waiting_for.to_ascii_lowercase().contains("relaunch"),
        "expected recovery action in `{}`",
        qrow.waiting_for
    );

    let claims = ClaimStore::from_store(&h.store);
    let clock = ManualClock::new(Timestamp::parse("2026-12-15T14:20:00Z")?);
    let _ = claims.try_acquire(
        &id,
        ClaimNumber::first(),
        &ExecutionId::parse("late-consumer")?,
        &clock,
    )?;
    let after_expiry = h.pass("2026-12-15T14:35:00Z", &herdr, vec![open])?;
    assert!(after_expiry.sent_decisions.is_empty());
    assert_eq!(h.deliveries()?.len(), 0);
    Ok(())
}

#[test]
fn unresolved_legacy_starting_reservation_preserves_protection_and_exposes_recovery()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let herdr = StubHerdr::empty()?;
    let open = eligible_issue("2026-12-15T14:00:00Z", "open", false)?;
    let baseline = h.pass("2026-12-15T14:00:00Z", &herdr, vec![open.clone()])?;
    let id = baseline.pending_decisions.first().ok_or("id")?.clone();

    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let state = lock.load_state()?.ok_or("state")?;
    let mut raw: Value = serde_json::to_value(&state)?;
    raw.pointer_mut("/planning")
        .and_then(Value::as_object_mut)
        .ok_or("planning")?
        .insert(
            "reservations".into(),
            json!({
                "acme-corp/service#11": {
                    "delivery": "Starting",
                    "candidate_id": id.as_str(),
                    "work_id": "acme-corp/service#11",
                    "repository": "acme-corp/service",
                    "reserved_at": "2026-12-15T14:02:00Z",
                    "active": true
                }
            }),
        );
    let loaded: agent_supervisor_store::store::MachineState = serde_json::from_value(raw.clone())?;
    assert_eq!(
        loaded.planning().reservations.get("acme-corp/service#11"),
        Some(&Reservation {
            delivery: ReservationDelivery::Starting,
            candidate_id: id.to_string(),
            work_id: "acme-corp/service#11".to_owned(),
            repository: RepositoryId::parse("acme-corp/service")?,
            reserved_at: Timestamp::parse("2026-12-15T14:02:00Z")?,
            active: true,
        })
    );
    fs::write(h.store.paths().state_file(), serde_json::to_vec(&raw)?)?;
    lock.release()?;

    for at in ["2026-12-15T14:10:00Z", "2026-12-15T14:52:00Z"] {
        let report = h.pass(at, &herdr, vec![open.clone()])?;
        assert!(report.sent_decisions.is_empty());
        assert_eq!(h.deliveries()?.len(), 0);
        assert_eq!(report.plan.as_ref().ok_or("plan")?.capacity.active.used, 0);
        let persisted = h.store.load_state()?.ok_or("state")?;
        let decision = persisted.active_decision(&id).ok_or("active decision")?;
        assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
        let reason = decision
            .transitions()
            .last()
            .and_then(|t| t.reason())
            .map(|r| r.as_str().to_ascii_lowercase())
            .unwrap_or_default();
        assert!(reason.contains("starting") && reason.contains("relaunch"));
    }

    agent_supervisor_runtime::control::relaunch(
        &h.store,
        &id,
        &Timestamp::parse("2026-12-15T14:55:00Z")?,
    )?;
    let recovered = h.pass("2026-12-15T14:56:00Z", &herdr, vec![open])?;
    assert_eq!(recovered.sent_decisions.len(), 1);
    assert_eq!(h.deliveries()?.len(), 1);
    Ok(())
}
