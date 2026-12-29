use std::{
    collections::BTreeMap,
    error::Error,
    sync::{Arc, Mutex, atomic::AtomicU16},
};

use agent_supervisor_domain::{
    AgentStatus, ExternalId, HerdrId, NonEmptyText, RepositoryId, SCHEMA_VERSION, Ticket,
    TicketInput, TicketKey, TicketState, Tracker,
};
use agent_supervisor_planning::{
    CapacityCaps, RepositoryPolicy, RepositoryRule, SchedulingMetadata,
};
use agent_supervisor_process::herdr::{
    AgentSnapshot, AgentSnapshotInput, HerdrSnapshot, HerdrSnapshotInput, SnapshotCounters,
};
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{HerdrSource, RunPolicies, RunReport, WakeupDispatcher, run_pass_with_sources},
};
use agent_supervisor_store::store::{RunMode, StateStore};
use agent_supervisor_webhook::{WebhookPayload, WebhookWakeupDispatcher};
use serde_json::json;

use crate::{
    runtime_support::{
        adapter::{StaticAdapter, github_adapter},
        codexbar::StubCodexbar,
        herdr::{StaticHerdr, empty_herdr},
        temp_root::TempRoot,
        ts,
        webhook_transport::{
            RecordedWebhookCall, RecordingWebhookTransport, recording_webhook_dispatcher,
        },
    },
    scheduling::PlannedDispatcher,
};

mod rechecks;
mod retry;
mod uncertain_delivery;

pub(crate) struct Harness {
    _root: TempRoot,
    pub store: StateStore,
    pub policies: RunPolicies,
    calls: Arc<Mutex<Vec<RecordedWebhookCall>>>,
    dispatcher: PlannedDispatcher<Box<WebhookWakeupDispatcher<RecordingWebhookTransport>>>,
}

impl Harness {
    pub(crate) fn new() -> Result<Self, Box<dyn Error>> {
        let root = TempRoot::new("issue-113", "harness")?;
        let store = root.store(RunMode::Live);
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
        let calls = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = PlannedDispatcher(Box::new(recording_webhook_dispatcher(
            "https://webhook.invalid/issue-113",
            "issue-113-synthetic-secret",
            Arc::new(AtomicU16::new(202)),
            &calls,
        )?));
        Ok(Self {
            _root: root,
            store,
            policies: RunPolicies {
                planning,
                ..RunPolicies::default()
            },
            calls,
            dispatcher,
        })
    }

    pub(crate) fn pass(
        &self,
        at: &str,
        herdr: &dyn HerdrSource,
        tickets: Vec<Ticket>,
    ) -> Result<RunReport, Box<dyn Error>> {
        self.pass_with_dispatcher(at, herdr, tickets, &self.dispatcher)
    }

    pub(crate) fn pass_with_dispatcher(
        &self,
        at: &str,
        herdr: &dyn HerdrSource,
        tickets: Vec<Ticket>,
        dispatcher: &dyn WakeupDispatcher,
    ) -> Result<RunReport, Box<dyn Error>> {
        let timestamp = ts(at)?;
        let adapter =
            StaticAdapter::ok(github_adapter(&timestamp, Vec::new(), tickets, Vec::new())?);
        let codexbar = StubCodexbar::codex_eligible();
        Ok(run_pass_with_sources(
            &self.store,
            timestamp,
            herdr,
            &[&adapter],
            &codexbar,
            dispatcher,
            &self.policies,
        )?)
    }

    pub(crate) fn deliveries(&self) -> Vec<WebhookPayload> {
        self.calls
            .lock()
            .map(|guard| guard.iter().map(|call| call.payload.clone()).collect())
            .unwrap_or_default()
    }
}

pub(crate) fn herdr_with_active_issue(key: &str) -> Result<StaticHerdr, Box<dyn Error>> {
    let mut raw = serde_json::to_value(empty_herdr()?)?;
    raw.as_object_mut()
        .ok_or("herdr object")?
        .insert("active_issue_sessions".into(), json!([key]));
    Ok(StaticHerdr::from_snapshot(serde_json::from_value(raw)?))
}

pub(crate) fn herdr_with_agent(
    workspace_id: &str,
    status: AgentStatus,
    issue_key: Option<&str>,
) -> Result<StaticHerdr, Box<dyn Error>> {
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
    Ok(StaticHerdr::from_snapshot(snapshot))
}

pub(crate) fn eligible_issue(
    at: &str,
    state: &str,
    linked_pr: bool,
) -> Result<Ticket, Box<dyn Error>> {
    issue_with_labels(at, state, linked_pr, Vec::new())
}

pub(crate) fn issue_with_labels(
    at: &str,
    state: &str,
    linked_pr: bool,
    labels: Vec<String>,
) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        scheduling: SchedulingMetadata {
            author: Some("acme-user".to_owned()),
            labels,
            complete: true,
            ..Default::default()
        },
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse("11")?,
        key: TicketKey::parse("acme-corp/service#11")?,
        title: NonEmptyText::parse("Structured open issue")?,
        state: TicketState::parse(state)?,
        updated_at: ts(at)?,
        coordinator: None,
        has_open_pull_request: linked_pr,
        comments: Vec::new(),
    })?)
}
