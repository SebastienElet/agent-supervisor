use std::{cell::RefCell, collections::VecDeque, error::Error, fs, path::PathBuf};

use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::{Priority, Readiness, RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::{
    observations::Observations,
    plan::{PlanInput, PlanPolicy, plan},
    run::{RunError, dispatch::DispatchCommand},
};
use agent_supervisor_store::{
    planning::PlanState,
    store::{MachineState, RunLockAcquisition, RunMode, StateStore},
};
use clap::Parser;
use serde_json::{Value, json};

use crate::inspect::{
    action_context::Target,
    tests::support::{empty_plan_snapshot, issue_candidate, save_state_and_observations, temp_dir},
    tui::TopArgs,
};

#[derive(Parser)]
struct Top {
    #[command(flatten)]
    args: TopArgs,
}

pub(super) struct Harness {
    pub root: PathBuf,
    pub store: StateStore,
    pub args: TopArgs,
    pub target: Target,
}

impl Harness {
    pub(super) fn new() -> Result<Self, Box<dyn Error>> {
        let root = temp_dir("top-actions")?;
        let store = StateStore::new(&root, RunMode::Live);
        let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
        let state = MachineState::empty(RunMode::Live, now.clone());
        let candidate = issue_candidate(
            "acme-corp/service",
            1,
            Priority::P2,
            Readiness::Ready,
            "work-bot",
            now.clone(),
        )?;
        let mut policy = PlanPolicy::default();
        policy.repositories.insert(
            RepositoryId::parse("acme-corp/service")?,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("work-bot".into()),
                active_cap: None,
            },
        );
        let planned = plan(
            &empty_plan_snapshot(vec![candidate], Some(10.0)),
            &policy,
            &PlanState::default(),
            &now,
        )?;
        let target = Target::from_item(planned.items.first().ok_or("item")?, None);
        let observations = Observations {
            plan: Some(planned),
            state_updated_at: Some(now),
            ..Default::default()
        };
        save_state_and_observations(&store, &state, &observations)?;
        let args = Top::try_parse_from([
            "top",
            "--at",
            "2026-12-15T14:00:00Z",
            "--config",
            root.join("config.toml").to_str().ok_or("path")?,
        ])?
        .args;
        let h = Self {
            root,
            store,
            args,
            target,
        };
        h.sources("trusted")?;
        Ok(h)
    }

    pub(super) fn observe_session(&self) -> Result<(), Box<dyn Error>> {
        let RunLockAcquisition::Acquired(lock) = self.store.try_acquire_run_lock()? else {
            return Err("busy".into());
        };
        let mut observations = Observations::load(self.store.paths())?;
        observations.agents = serde_json::from_value(json!([{
            "terminal_id":"terminal-work-bot", "workspace_id":"w1", "tab_id":"w1:t1",
            "pane_id":"w1:p1", "agent":"codex", "status":"blocked",
            "focused":false, "revision":1, "state_change_seq":1, "completion_seq":null
        }]))?;
        lock.save_observations(&observations)?;
        Ok(())
    }

    pub(super) fn sources(&self, policy: &str) -> Result<(), Box<dyn Error>> {
        fs::write(
            self.root.join("config.toml"),
            format!(
                "version = 1\n\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"github\"\npolicy = \"{policy}\"\nuser = \"work-bot\"\n"
            ),
        )?;
        Ok(())
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[derive(Default)]
pub(super) struct Commands {
    pub calls: RefCell<Vec<(String, Vec<String>)>>,
    pub responses: RefCell<VecDeque<Value>>,
}

impl DispatchCommand for Commands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let response = self
            .responses
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| json!({"ok":true}));
        if let Some(message) = response.get("failure").and_then(Value::as_str) {
            return Err(RunError::WakeupDispatch {
                message: message.to_owned(),
            });
        }
        Ok(response)
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        Err(RunError::WakeupDispatch {
            message: format!("unexpected text command {program} {args:?}"),
        })
    }
}

pub(super) fn label_responses() -> Vec<Value> {
    vec![
        json!({"data":{"repository":{"issueOrPullRequest":{"projectItems":{"nodes":[],"pageInfo":{"hasNextPage":false}},"issueFieldValues":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}),
        json!({"labels":[{"name":"bug"},{"name":"P3"}]}),
        json!({"labels":[{"name":"bug"},{"name":"P0"}]}),
    ]
}

pub(super) fn dispatch(h: &Harness) -> Result<(), Box<dyn Error>> {
    let path = h.root.join("config.toml");
    let updated = format!(
        r#"version = 1

[defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"

[contexts.work]
bot = "work-bot"

[contexts.work.repositories."acme-corp/service"]
forge = "github"
checkout = "{}"
policy = "trusted"
user = "work-bot"

[contexts.work.repositories."acme-corp/service".steps.ticket.start]
priority = 100
"#,
        h.root.display(),
    );
    fs::write(path, updated)?;
    fs::create_dir_all(h.root.join("prompts"))?;
    fs::write(
        h.root.join("prompts/start.md"),
        "Implement the selected ticket.",
    )?;
    Ok(())
}

pub(super) fn update_plan(
    h: &Harness,
    change: impl FnOnce(&mut PlanInput),
) -> Result<(), Box<dyn Error>> {
    let mut observations = Observations::load(h.store.paths())?;
    change(
        observations
            .plan
            .as_mut()
            .and_then(|plan| plan.input.as_mut())
            .ok_or("input")?,
    );
    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_observations(&observations)?;
    Ok(())
}
