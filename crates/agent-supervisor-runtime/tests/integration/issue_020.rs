use std::{
    error::Error,
    sync::{Arc, Mutex, atomic::AtomicU16},
    time::Duration,
};

use agent_supervisor_domain::Comment;
use agent_supervisor_runtime::run::RunReport;
use agent_supervisor_store::{
    clock::{Clock, ManualClock},
    store::{DecisionId, DecisionRecord, DecisionStatus, DeliveryChannel, RunMode, StateStore},
};
use agent_supervisor_webhook::{WebhookPayload, WebhookWakeupDispatcher};

use crate::{
    runtime_support::{
        adapter::{StaticAdapter, github_adapter},
        codexbar::StubCodexbar,
        fixtures::{PrBuilder, comment},
        herdr::StaticHerdr,
        temp_root::TempRoot,
        ts,
        webhook_transport::{
            RecordedWebhookCall, RecordingWebhookTransport, recording_webhook_dispatcher,
        },
    },
    scheduling::{PlannedDispatcher, run_pass},
};

struct Scenario {
    _root: TempRoot,
    clock: ManualClock,
    store: StateStore,
    calls: Arc<Mutex<Vec<RecordedWebhookCall>>>,
    dispatcher: PlannedDispatcher<Box<WebhookWakeupDispatcher<RecordingWebhookTransport>>>,
}

impl Scenario {
    fn new(status_code: u16) -> Result<Self, Box<dyn Error>> {
        let root = TempRoot::new("issue-020", "scenario")?;
        let store = root.store(RunMode::Live);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = PlannedDispatcher(Box::new(recording_webhook_dispatcher(
            "https://webhook.invalid/routine",
            "issue-020-synthetic-secret",
            Arc::new(AtomicU16::new(status_code)),
            &calls,
        )?));
        let scenario = Self {
            _root: root,
            clock: ManualClock::new(ts("2026-12-15T10:00:00Z")?),
            store,
            calls,
            dispatcher,
        };
        scenario.pass(Vec::new())?;
        scenario.clock.advance(Duration::from_mins(2))?;
        Ok(scenario)
    }

    fn comment(&self) -> Result<Comment, Box<dyn Error>> {
        let now = self.clock.now()?;
        comment("comment-needing-reply", "reviewer", &now)
    }

    fn pass(&self, comments: Vec<Comment>) -> Result<RunReport, Box<dyn Error>> {
        let now = self.clock.now()?;
        let mut builder = PrBuilder::open(42, 'a', now.clone())
            .title("Review requested")
            .author("author");
        for item in comments {
            builder = builder.comment(item);
        }
        let adapter = StaticAdapter::ok(github_adapter(
            &now,
            vec![builder.build()?],
            Vec::new(),
            Vec::new(),
        )?);
        let herdr = StaticHerdr::ok()?;
        let codexbar = StubCodexbar::codex_eligible();
        Ok(run_pass(
            &self.store,
            now,
            &herdr,
            &adapter,
            &codexbar,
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

    fn deliveries(&self) -> Vec<WebhookPayload> {
        self.calls
            .lock()
            .map(|guard| guard.iter().map(|call| call.payload.clone()).collect())
            .unwrap_or_default()
    }
}

#[test]
fn accepted_without_acknowledgement_stays_sent_until_30_minutes_then_retries()
-> Result<(), Box<dyn Error>> {
    for status_code in [200, 202, 204] {
        let scenario = Scenario::new(status_code)?;
        let item = scenario.comment()?;
        let sent = scenario.pass(vec![item.clone()])?;
        let id = sent
            .sent_decisions
            .first()
            .ok_or("expected sent decision")?;
        assert_eq!(sent.sent_decisions.len(), 1);
        assert_eq!(scenario.deliveries().len(), 1);
        assert_eq!(scenario.active_decision(id)?.status(), DecisionStatus::Sent);
        assert_eq!(
            scenario.active_decision(id)?.delivery_channel(),
            Some(DeliveryChannel::Webhook)
        );

        for elapsed in [Duration::from_secs(1), Duration::from_secs(1798)] {
            scenario.clock.advance(elapsed)?;
            let waiting = scenario.pass(vec![item.clone()])?;
            assert!(waiting.sent_decisions.is_empty());
            assert!(waiting.pending_decisions.is_empty());
            assert_eq!(scenario.active_decision(id)?.status(), DecisionStatus::Sent);
            assert_eq!(
                scenario.active_decision(id)?.delivery_channel(),
                Some(DeliveryChannel::Webhook)
            );
            assert_eq!(scenario.deliveries().len(), 1);
        }

        scenario.clock.advance(Duration::from_secs(1))?;
        let retried = scenario.pass(vec![item.clone()])?;
        assert_eq!(retried.sent_decisions, vec![id.clone()]);
        let deliveries = scenario.deliveries();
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

        scenario.clock.advance(Duration::from_secs(1))?;
        let waiting_again = scenario.pass(vec![item])?;
        assert!(waiting_again.sent_decisions.is_empty());
        assert_eq!(scenario.deliveries().len(), 2);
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
    assert_eq!(scenario.deliveries().len(), 1);
    let state = scenario.store.load_state()?.ok_or("expected state")?;
    assert!(state.active_decision(id).is_none());
    assert_eq!(
        state.historical_decision(id).map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    Ok(())
}
