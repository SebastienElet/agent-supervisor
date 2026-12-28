use super::*;
use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::{
    Candidate, CandidateKind, Priority, Readiness, RepositoryRule, StepTrigger,
};
use agent_supervisor_runtime::{
    observations::Observations,
    plan::{PlanPolicy, PlanSnapshot, plan},
    run::RunError,
};
use agent_supervisor_store::{
    planning::PlanState,
    store::{MachineState, RunLockAcquisition, RunMode},
};
use clap::Parser;
use serde_json::{Value, json};
use std::{cell::RefCell, error::Error, fs, path::PathBuf};

#[derive(Parser)]
struct Top {
    #[command(flatten)]
    args: TopArgs,
}

struct Harness {
    root: PathBuf,
    store: StateStore,
    args: TopArgs,
    target: Target,
}
impl Harness {
    fn new() -> Result<Self, Box<dyn Error>> {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "top-actions-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&root)?;
        let store = StateStore::new(&root, RunMode::Live);
        let now = Timestamp::parse("2026-12-15T14:00:00Z")?;
        let state = MachineState::empty(RunMode::Live, now.clone());
        let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
            return Err("busy".into());
        };
        lock.save_state(&state)?;
        let candidate = Candidate {
            id: "issue:acme-corp/service#1".into(),
            work_id: "acme-corp/service#1".into(),
            repository: Some(RepositoryId::parse("acme-corp/service")?),
            human_request: None,
            trigger: StepTrigger::Automatic,
            readiness: Readiness::Ready,
            step_score: None,
            kind: CandidateKind::Issue,
            issue: true,
            resume_authorized: false,
            priority: Priority::P2,
            queued_at: now.clone(),
            author: Some("work-bot".into()),
            assignees: vec![],
            labels: vec![],
            open: true,
            linked_pr: false,
            active_session: false,
            metadata_complete: true,
            dependencies: vec![],
            available: true,
        };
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
            &PlanSnapshot {
                profile_routes: std::collections::BTreeMap::new(),
                unresolved_workflow_events: std::collections::BTreeMap::new(),
                non_launching_steps: std::collections::BTreeMap::new(),
                review_yield_details: std::collections::BTreeMap::new(),
                candidates: vec![candidate],
                workload: vec![],
                quota_used_percent: Some(10.0),
                default_provider_pool: None,
            },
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
        lock.save_observations(&observations)?;
        drop(lock);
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
    fn observe_session(&self) -> Result<(), Box<dyn Error>> {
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
    fn sources(&self, policy: &str) -> Result<(), Box<dyn Error>> {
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
struct Commands {
    calls: RefCell<Vec<(String, Vec<String>)>>,
    responses: RefCell<std::collections::VecDeque<Value>>,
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

#[test]
fn keys_are_distinct_and_ignore_release_and_control_chords() {
    let keys = [
        ('p', Action::Pause),
        ('P', Action::Priority),
        ('n', Action::Start),
        ('?', Action::Explain),
        ('a', Action::Arbitrate),
        ('A', Action::AnswerReview),
        ('i', Action::Ignore),
        ('r', Action::Relaunch),
        ('f', Action::Force),
    ];
    for (key, action) in keys {
        assert_eq!(
            Action::key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)),
            Some(action)
        );
        assert_eq!(
            Action::key(KeyEvent::new_with_kind(
                KeyCode::Char(key),
                KeyModifiers::NONE,
                KeyEventKind::Release
            )),
            None
        );
        assert_eq!(
            Action::key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL)),
            None
        );
    }
    assert_eq!(
        Action::key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        Some(Action::Join)
    );
}

#[test]
fn pause_and_force_keep_their_behavior() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let commands = Commands::default();
    perform(Action::Pause, &h.store, &h.args, &h.target, &commands)?;
    assert!(control::is_paused(h.store.paths())?);
    perform(Action::Pause, &h.store, &h.args, &h.target, &commands)?;
    assert!(!control::is_paused(h.store.paths())?);
    assert!(matches!(
        perform(Action::Force, &h.store, &h.args, &h.target, &commands)?,
        Outcome::Pass(None)
    ));
    assert!(commands.calls.borrow().is_empty());
    Ok(())
}

#[test]
fn observe_execution_guards_block_every_mutation_even_with_a_stale_writable_frame()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    h.sources("observe")?;
    let commands = Commands::default();
    let before = fs::read(h.store.paths().database_file())?;
    for action in [
        Action::Pause,
        Action::Priority,
        Action::Start,
        Action::Ignore,
        Action::Relaunch,
        Action::AnswerReview,
        Action::Force,
    ] {
        let error = perform(action, &h.store, &h.args, &h.target, &commands)
            .err()
            .ok_or("mutation admitted")?;
        assert!(error.contains("DISABLED: observe"), "{error}");
    }
    assert!(write_priority(&h.args, &h.target, Priority::P0, &commands).is_err());
    assert!(submit_review_answer(&h.store, &h.args, &h.target, "Use label A").is_err());
    assert_eq!(before, fs::read(h.store.paths().database_file())?);
    assert!(!h.root.join("paused").exists());
    assert!(!h.root.join("ignored").exists());
    assert!(!h.root.join("relaunch").exists());
    assert!(!h.root.join("review-continue").exists());
    assert!(commands.calls.borrow().is_empty());
    Ok(())
}

#[test]
fn enter_focuses_the_exact_session_and_remains_available_on_observe() -> Result<(), Box<dyn Error>>
{
    let mut h = Harness::new()?;
    h.sources("observe")?;
    h.target.terminal_id = Some("terminal-work-bot".into());
    let commands = Commands::default();
    assert!(perform(Action::Join, &h.store, &h.args, &h.target, &commands).is_err());
    assert!(commands.calls.borrow().is_empty());
    h.observe_session()?;
    perform(Action::Join, &h.store, &h.args, &h.target, &commands)?;
    assert_eq!(
        *commands.calls.borrow(),
        vec![(
            "herdr".into(),
            vec!["agent".into(), "focus".into(), "w1:p1".into()]
        )]
    );
    h.target.terminal_id = None;
    assert!(perform(Action::Join, &h.store, &h.args, &h.target, &commands).is_err());
    assert_eq!(commands.calls.borrow().len(), 1);
    Ok(())
}

#[test]
fn explain_and_arbitration_include_winning_policy_and_never_clear_blockers()
-> Result<(), Box<dyn Error>> {
    let mut h = Harness::new()?;
    let commands = Commands::default();
    for reason in [Reason::NeedsTriage, Reason::Blocked] {
        let item = h.target.item.as_mut().ok_or("item")?;
        item.reason = reason;
        item.explanation = reason.as_str().into();
        for action in [Action::Explain, Action::Arbitrate] {
            let Outcome::Detail(text) = perform(action, &h.store, &h.args, &h.target, &commands)?
            else {
                return Err("detail".into());
            };
            assert!(text.contains(reason.as_str()));
            assert!(text.contains("Arbitration:"));
            assert!(
                text.contains("winning planning rule: planning.repositories[acme-corp/service]")
            );
            assert!(text.contains("n never overrides"));
        }
    }
    assert!(commands.calls.borrow().is_empty());
    Ok(())
}

fn label_responses() -> Vec<Value> {
    vec![
        json!({"data":{"repository":{"issueOrPullRequest":{"projectItems":{"nodes":[],"pageInfo":{"hasNextPage":false}},"issueFieldValues":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}),
        json!({"labels":[{"name":"bug"},{"name":"P3"}]}),
        json!({"labels":[{"name":"bug"},{"name":"P0"}]}),
    ]
}

#[test]
fn priority_writes_to_forge_and_preserves_nonpriority_labels_without_pausing()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let commands = Commands {
        responses: RefCell::new(label_responses().into()),
        ..Default::default()
    };
    write_priority(&h.args, &h.target, Priority::P0, &commands)?;
    let calls = commands.calls.borrow();
    let (_, args) = calls.last().ok_or("write")?;
    assert!(args.contains(&"PATCH".to_owned()));
    assert!(args.contains(&"repos/acme-corp/service/issues/1".to_owned()));
    assert!(args.contains(&"labels[]=bug".to_owned()));
    assert!(args.contains(&"labels[]=P0".to_owned()));
    assert!(!args.contains(&"labels[]=P3".to_owned()));
    assert!(!control::is_paused(h.store.paths())?);
    Ok(())
}

#[test]
fn incomplete_priority_metadata_and_unconfirmed_writes_fail_visibly() -> Result<(), Box<dyn Error>>
{
    let h = Harness::new()?;
    for response in [
        json!({}),
        json!({"errors":[{"message":"unavailable"}]}),
        json!({"data":{"repository":{"issueOrPullRequest":null}}}),
    ] {
        let commands = Commands {
            responses: RefCell::new(vec![response].into()),
            ..Default::default()
        };
        assert!(write_priority(&h.args, &h.target, Priority::P0, &commands).is_err());
        assert_eq!(commands.calls.borrow().len(), 1);
    }
    let mut responses = label_responses();
    responses.pop();
    responses.push(json!({}));
    let commands = Commands {
        responses: RefCell::new(responses.into()),
        ..Default::default()
    };
    let error = write_priority(&h.args, &h.target, Priority::P0, &commands)
        .err()
        .ok_or("accepted")?;
    assert!(error.contains("unconfirmed"));
    Ok(())
}

mod coverage;
mod review_answer;
