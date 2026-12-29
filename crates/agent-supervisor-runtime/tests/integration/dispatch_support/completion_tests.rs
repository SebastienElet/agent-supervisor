#[path = "completion_tests/alerts_and_resume.rs"]
mod alerts_and_resume;
#[path = "completion_tests/confirmation.rs"]
mod confirmation;
#[path = "completion_tests/partial_publication_questions.rs"]
mod partial_publication_questions;
#[path = "completion_tests/questions.rs"]
mod questions;

use std::{
    cell::{Cell, RefCell},
    num::NonZeroU32,
    rc::Rc,
};

use agent_supervisor_domain::{AdapterId, NonEmptyText, Timestamp};
use agent_supervisor_process::herdr::{AgentSnapshot, HerdrError, HerdrSnapshot};
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, HerdrSource, RunError, RunReport, dispatch::WorkflowDispatcher,
};
use agent_supervisor_store::store::{DecisionId, DecisionStatus, RunLockAcquisition, StateStore};
use serde_json::{Value, json};

use super::{
    dispatch_support::harness::{MutableAdapter, SpyNotifications, run_pass_at},
    *,
};

struct CompletionFixture {
    h: Harness,
    source: MutableAdapter,
    sent_webhooks: Rc<RefCell<Vec<String>>>,
    dispatcher: WorkflowDispatcher<Commands>,
}

impl CompletionFixture {
    fn new(confirm_secs: Option<u32>, spy: bool) -> Result<Self, Box<dyn std::error::Error>> {
        let h = Harness::new(false)?;
        let initial = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
        let source = MutableAdapter::new(initial);
        let sent_webhooks = Rc::new(RefCell::new(Vec::new()));
        let mut config = h.config()?;
        if let Some(secs) = confirm_secs {
            config.completion_confirm_secs = NonZeroU32::new(secs).ok_or("nonzero")?;
        }
        let notifications: Box<dyn WakeupDispatcher> = if spy {
            Box::new(SpyNotifications(Rc::clone(&sent_webhooks)))
        } else {
            Box::new(DisabledWakeupDispatcher)
        };
        let dispatcher = WorkflowDispatcher {
            config,
            commands: Commands::default(),
            notifications,
        };
        Ok(Self {
            h,
            source,
            sent_webhooks,
            dispatcher,
        })
    }

    fn launched(confirm_secs: Option<u32>, spy: bool) -> Result<Self, Box<dyn std::error::Error>> {
        let fixture = Self::new(confirm_secs, spy)?;
        fixture.pass_at("2026-12-15T14:00:00Z")?;
        assert_eq!(
            fixture
                .pass_at("2026-12-15T14:02:00Z")?
                .sent_decisions
                .len(),
            1
        );
        Ok(fixture)
    }

    fn pass_at(&self, timestamp: &str) -> Result<RunReport, RunError> {
        run_pass_at(
            &self.h,
            Timestamp::parse(timestamp).map_err(RunError::Validation)?,
            &self.dispatcher.commands,
            &[&self.source],
            &self.dispatcher,
        )
    }

    fn pass_with_pane(
        &self,
        pane: &PaneOutput<'_>,
        timestamp: &str,
    ) -> Result<RunReport, RunError> {
        run_pass_at(
            &self.h,
            Timestamp::parse(timestamp).map_err(RunError::Validation)?,
            pane,
            &[&self.source],
            &self.dispatcher,
        )
    }

    fn mark_done(&self, completion_seq: u64, seq: u64) {
        self.dispatcher
            .commands
            .completion
            .set(Some(completion_seq));
        self.dispatcher.commands.seq.set(seq);
        "done".clone_into(&mut self.dispatcher.commands.status.borrow_mut());
    }

    fn mark_status(&self, status: &str, seq: u64) {
        self.dispatcher.commands.seq.set(seq);
        status.clone_into(&mut self.dispatcher.commands.status.borrow_mut());
    }
}

struct PaneOutput<'a> {
    commands: &'a Commands,
    output: Option<&'a str>,
    reads: Cell<usize>,
}

impl HerdrSource for PaneOutput<'_> {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        self.commands.read_snapshot()
    }

    fn read_recent_agent_output(&self, agent: &AgentSnapshot) -> Option<String> {
        assert_eq!(agent.pane_id().as_str(), "pane-1");
        assert_eq!(agent.terminal_id().as_str(), "term-1");
        self.reads.set(self.reads.get() + 1);
        self.output.map(str::to_owned)
    }
}

fn dispatch_snapshot_json(status: &str, seq: u64, completion_seq: Option<u64>) -> Value {
    json!({
        "result": {
            "snapshot": {
                "workspaces": [{"workspace_id": "w1", "worktree": {"checkout_path": "/tmp/acme-corp/service"}}],
                "panes": [{"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-1"}],
                "agents": [{
                    "terminal_id": "term-1",
                    "pane_id": "pane-1",
                    "agent": "codex",
                    "agent_status": status,
                    "state_change_seq": seq,
                    "completion_seq": completion_seq
                }]
            }
        }
    })
}

fn save_origin_question(store: &StateStore, work: &str, question: &str) -> TestResult {
    let mut state = store.load_state()?.ok_or("state")?;
    let origin_id = state
        .planning()
        .executions
        .get(work)
        .ok_or("execution")?
        .decision_id
        .clone();
    state.record_agent_question(
        &DecisionId::parse(&origin_id)?,
        NonEmptyText::parse(question)?,
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}
