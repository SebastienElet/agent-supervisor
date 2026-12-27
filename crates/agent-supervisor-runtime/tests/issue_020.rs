#[path = "../../../tests/support/planning.rs"]
#[expect(
    dead_code,
    reason = "integration suites use different scheduling entry points"
)]
mod scheduling;
use scheduling::run_pass;

use std::{
    cell::RefCell,
    env,
    error::Error,
    fs, io,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, Comment, CommitSha,
    ConsumptionUnit, ExternalId, Forge, NonEmptyText, PullRequest, PullRequestInput,
    PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
};
use agent_supervisor_runtime::run::{AdapterSource, HerdrSource, RunError, RunReport};
use agent_supervisor_store::claims::{
    ClaimAcquisition, ClaimError, ClaimNumber, ClaimStore, Clock, ExecutionId, GuardedActionError,
    ManualClock,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, DeliveryChannel, RunMode, StateStore,
};
use agent_supervisor_webhook::{
    WebhookConfig, WebhookError, WebhookHttpResponse, WebhookPayload, WebhookRequest,
    WebhookSecret, WebhookTransport, WebhookUrl, WebhookWakeupDispatcher,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct AcceptingTransport {
    status_code: u16,
    requests: RefCell<Vec<WebhookRequest>>,
}

impl WebhookTransport for AcceptingTransport {
    fn send(&self, request: &WebhookRequest) -> Result<WebhookHttpResponse, WebhookError> {
        self.requests.borrow_mut().push(request.clone());
        Ok(WebhookHttpResponse {
            status_code: self.status_code,
        })
    }
}

struct FixtureHerdr;

impl HerdrSource for FixtureHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        parse_snapshot_str(include_str!(
            "../../../tests/fixtures/herdr/snapshot_no_agents.json"
        ))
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

struct CurrentGithubState(AdapterResult);

impl AdapterSource for CurrentGithubState {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

struct Scenario {
    root: PathBuf,
    clock: ManualClock,
    store: StateStore,
    dispatcher: scheduling::PlannedDispatcher<Box<WebhookWakeupDispatcher<AcceptingTransport>>>,
}

impl Scenario {
    fn new(status_code: u16) -> Result<Self, Box<dyn Error>> {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "agent-supervisor-issue-020-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&root)?;
        let scenario = Self {
            store: StateStore::new(&root, RunMode::Live),
            root,
            clock: ManualClock::new(Timestamp::parse("2026-12-15T10:00:00Z")?),
            dispatcher: scheduling::PlannedDispatcher(Box::new(WebhookWakeupDispatcher::new(
                WebhookConfig::new(
                    WebhookUrl::parse("https://webhook.invalid/routine")?,
                    WebhookSecret::parse("issue-020-synthetic-secret")?,
                ),
                AcceptingTransport {
                    status_code,
                    requests: RefCell::new(Vec::new()),
                },
            ))),
        };
        scenario.pass(Vec::new())?;
        scenario.clock.advance(Duration::from_mins(2))?;
        Ok(scenario)
    }

    fn comment(&self) -> Result<Comment, Box<dyn Error>> {
        let now = self.clock.now()?;
        Ok(Comment::new(
            ExternalId::parse("comment-needing-reply")?,
            ActorId::parse("reviewer")?,
            now.clone(),
            now,
        )?)
    }

    fn pass(&self, comments: Vec<Comment>) -> Result<RunReport, Box<dyn Error>> {
        let now = self.clock.now()?;
        let pull_request = PullRequest::new(PullRequestInput {
            forge: Forge::Github,
            repository: RepositoryId::parse("acme/service")?,
            number: PullRequestNumber::new(42)?,
            title: NonEmptyText::parse("Review requested")?,
            source_branch: None,
            destination_branch: None,
            state: PullRequestState::Open,
            is_draft: false,
            head_sha: CommitSha::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")?,
            author: ActorId::parse("author")?,
            updated_at: now.clone(),
            ci_runs: Vec::new(),
            reviews: Vec::new(),
            requested_reviewers: None,
            review_viewer: None,
            comments,
            threads: Vec::new(),
            tasks: Vec::new(),
        })?;
        let adapter = CurrentGithubState(AdapterResult::new(AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter: AdapterId::Github,
            collected_at: now.clone(),
            api_consumption: ApiConsumption::new(
                ConsumptionUnit::Points,
                1,
                Some(4999),
                Some(5000),
                None,
            )?,
            pull_requests: vec![pull_request],
            tickets: Vec::new(),
            partial_errors: Vec::new(),
        })?);
        Ok(run_pass(
            &self.store,
            now,
            &FixtureHerdr,
            &adapter,
            &EligibleCodex,
            &self.dispatcher,
        )?)
    }

    fn active_decision(&self, id: &DecisionId) -> Result<DecisionRecord, Box<dyn Error>> {
        self.store
            .load_state()?
            .ok_or("expected persisted state")?
            .active_decision(id)
            .cloned()
            .ok_or_else(|| "expected active decision".into())
    }

    fn deliveries(&self) -> Result<Vec<WebhookPayload>, serde_json::Error> {
        self.dispatcher
            .transport()
            .requests
            .borrow()
            .iter()
            .map(|request| serde_json::from_slice(&request.body))
            .collect()
    }
}

impl Drop for Scenario {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn accepted_without_acknowledgement_stays_sent_until_30_minutes_then_retries()
-> Result<(), Box<dyn Error>> {
    for status_code in [200, 202, 204] {
        let scenario = Scenario::new(status_code)?;
        let comment = scenario.comment()?;
        let sent = scenario.pass(vec![comment.clone()])?;
        let id = sent
            .sent_decisions
            .first()
            .ok_or("expected sent decision")?;
        assert_eq!(sent.sent_decisions.len(), 1);
        assert_eq!(scenario.deliveries()?.len(), 1);
        assert_eq!(scenario.active_decision(id)?.status(), DecisionStatus::Sent);
        assert_eq!(
            scenario.active_decision(id)?.delivery_channel(),
            Some(DeliveryChannel::Webhook)
        );
        let claims = ClaimStore::from_store(&scenario.store);
        assert!(claims.read_lease(id)?.is_none());
        assert!(scenario.store.read_handled_record(id)?.is_none());

        for elapsed in [Duration::from_secs(1), Duration::from_secs(1798)] {
            scenario.clock.advance(elapsed)?;
            let waiting = scenario.pass(vec![comment.clone()])?;
            assert!(waiting.sent_decisions.is_empty());
            assert!(waiting.pending_decisions.is_empty());
            assert_eq!(scenario.active_decision(id)?.status(), DecisionStatus::Sent);
            assert_eq!(
                scenario.active_decision(id)?.delivery_channel(),
                Some(DeliveryChannel::Webhook)
            );
            assert_eq!(scenario.deliveries()?.len(), 1);
        }

        scenario.clock.advance(Duration::from_secs(1))?;
        let retried = scenario.pass(vec![comment.clone()])?;
        assert_eq!(retried.sent_decisions, vec![id.clone()]);
        let deliveries = scenario.deliveries()?;
        assert_eq!(deliveries.len(), 2);
        let retry = deliveries.last().ok_or("expected retry payload")?;
        assert_eq!(retry.decisions.len(), 1);
        let metadata = retry.decisions.first().ok_or("expected retry decision")?;
        assert_eq!(metadata.id.as_str(), id.as_str());
        assert_eq!(metadata.attempt, 2);
        assert_eq!(scenario.active_decision(id)?.status(), DecisionStatus::Sent);
        assert_eq!(
            scenario.active_decision(id)?.delivery_channel(),
            Some(DeliveryChannel::Webhook)
        );
        assert!(claims.read_lease(id)?.is_none());
        assert!(scenario.store.read_handled_record(id)?.is_none());

        scenario.clock.advance(Duration::from_secs(1))?;
        let waiting_again = scenario.pass(vec![comment])?;
        assert!(waiting_again.sent_decisions.is_empty());
        assert_eq!(scenario.deliveries()?.len(), 2);
        assert_eq!(scenario.active_decision(id)?.status(), DecisionStatus::Sent);
        assert_eq!(
            scenario.active_decision(id)?.delivery_channel(),
            Some(DeliveryChannel::Webhook)
        );
    }
    Ok(())
}

#[test]
fn accepted_decision_is_obsoleted_at_30_minutes_when_current_state_no_longer_justifies_it()
-> Result<(), Box<dyn Error>> {
    let scenario = Scenario::new(202)?;
    let sent = scenario.pass(vec![scenario.comment()?])?;
    let id = sent
        .sent_decisions
        .first()
        .ok_or("expected sent decision")?;

    scenario.clock.advance(Duration::from_secs(1799))?;
    let before_deadline = scenario.pass(Vec::new())?;
    assert!(before_deadline.obsoleted_decisions.is_empty());
    assert_eq!(scenario.active_decision(id)?.status(), DecisionStatus::Sent);

    scenario.clock.advance(Duration::from_secs(1))?;
    let resolved = scenario.pass(Vec::new())?;
    assert_eq!(resolved.obsoleted_decisions, vec![id.clone()]);
    assert!(resolved.sent_decisions.is_empty());
    assert!(resolved.pending_decisions.is_empty());
    assert_eq!(scenario.deliveries()?.len(), 1);
    let state = scenario.store.load_state()?.ok_or("expected state")?;
    assert!(state.active_decision(id).is_none());
    assert_eq!(
        state.historical_decision(id).map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    Ok(())
}

#[test]
fn renewed_lease_protects_a_long_routine_without_resend_or_duplicate_action()
-> Result<(), Box<dyn Error>> {
    let scenario = Scenario::new(200)?;
    let comment = scenario.comment()?;
    let sent = scenario.pass(vec![comment.clone()])?;
    let id = sent
        .sent_decisions
        .first()
        .ok_or("expected sent decision")?;
    let claims = ClaimStore::from_store(&scenario.store);
    let ClaimAcquisition::Acquired(lease) = claims.try_acquire_for_decision(
        &scenario.active_decision(id)?,
        &ExecutionId::parse("long-running-routine")?,
        &scenario.clock,
    )?
    else {
        return Err("expected first routine to acquire lease".into());
    };
    let token = lease.token();
    let mut actions = Vec::new();

    for _ in 0..3 {
        scenario.clock.advance(Duration::from_mins(15))?;
        let renewed = claims.renew_lease(&token, &scenario.clock)?;
        assert_eq!(renewed.claim_number(), lease.claim_number());
        assert!(renewed.expires_at() > lease.expires_at());
        assert!(renewed.expires_at() > &scenario.clock.now()?);
        assert_eq!(claims.read_lease(id)?.as_ref(), Some(&renewed));

        let polling = scenario.pass(vec![comment.clone()])?;
        assert!(polling.sent_decisions.is_empty());
        assert!(polling.pending_decisions.is_empty());
        assert!(polling.obsoleted_decisions.is_empty());
        assert_eq!(scenario.deliveries()?.len(), 1);
        assert!(scenario.store.read_handled_record(id)?.is_none());

        assert!(matches!(
            claims.try_acquire(
                id,
                ClaimNumber::new(2)?,
                &ExecutionId::parse("competing-routine")?,
                &scenario.clock,
            )?,
            ClaimAcquisition::AlreadyClaimed {
                is_expired: false,
                ..
            }
        ));
    }

    claims.execute_guarded(
        &token,
        &scenario.clock,
        |authorized| -> Result<(), io::Error> {
            actions.push(authorized.marker());
            Ok(())
        },
    )?;
    assert_eq!(actions.len(), 1);
    let handled = claims.complete_lease(&token, None, &scenario.clock)?;
    assert_eq!(
        scenario.store.read_handled_record(id)?.as_ref(),
        Some(&handled)
    );
    assert!(claims.read_lease(id)?.is_none());

    let repeated_action = claims.execute_guarded(
        &token,
        &scenario.clock,
        |authorized| -> Result<(), io::Error> {
            actions.push(authorized.marker());
            Ok(())
        },
    );
    assert!(matches!(
        repeated_action,
        Err(GuardedActionError::Claim(ClaimError::AlreadyHandled { .. }))
    ));
    assert_eq!(actions.len(), 1);

    for _ in 0..2 {
        scenario.clock.advance(Duration::from_mins(30))?;
        let completed = scenario.pass(vec![comment.clone()])?;
        assert!(completed.sent_decisions.is_empty());
        assert!(completed.pending_decisions.is_empty());
        assert_eq!(scenario.deliveries()?.len(), 1);
        let state = scenario.store.load_state()?.ok_or("expected state")?;
        assert!(state.active_decision(id).is_none());
        assert_eq!(
            state.historical_decision(id).map(DecisionRecord::status),
            Some(DecisionStatus::Handled)
        );
    }
    assert_eq!(actions.len(), 1);
    Ok(())
}
