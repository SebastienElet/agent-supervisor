use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    error::Error,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor::{
    digest::{GithubRepo, RawGraphqlResponse, parse_graphql_response},
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    plan::{PlanPolicy, Reason, RepositoryPolicy, RepositoryRule, ReservationDelivery},
    route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
    run::{
        AdapterSource, HerdrSource, RunError, RunPolicies, WakeupBatch, WakeupDispatcher,
        WakeupOutcome, run_pass_with_planning,
    },
    state::{AdapterId, AdapterResult, RepositoryId, Timestamp},
    store::{RunLockAcquisition, RunMode, StateStore},
};
use serde_json::{Value, json};

struct Harness {
    root: PathBuf,
    store: StateStore,
    policies: RunPolicies,
}
impl Harness {
    fn new() -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "supervisor-plan-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root)?;
        let store = StateStore::new(&root, RunMode::Live);
        let planning = PlanPolicy {
            repositories: BTreeMap::from([(
                RepositoryId::parse("acme-corp/service")?,
                RepositoryRule {
                    policy: RepositoryPolicy::Assigned,
                    user: Some("acme-user".into()),
                    active_cap: None,
                },
            )]),
            ..PlanPolicy::default()
        };
        Ok(Self {
            root,
            store,
            policies: RunPolicies {
                planning,
                ..RunPolicies::default()
            },
        })
    }
    fn pass(
        &self,
        minute: u8,
        source: &Source,
        dispatcher: &dyn WakeupDispatcher,
    ) -> Result<agent_supervisor::run::RunReport, RunError> {
        run_pass_with_planning(
            &self.store,
            Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))
                .map_err(RunError::Validation)?,
            &EmptyHerdr,
            &[source],
            &Quota,
            dispatcher,
            &self.policies,
        )
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
struct EmptyHerdr;
impl HerdrSource for EmptyHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        parse_snapshot_str(include_str!("fixtures/herdr/snapshot_no_agents.json"))
    }
}
struct Quota;
impl CodexbarRunner for Quota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed(
                "unavailable fixture provider".into(),
            ));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("fixtures/codexbar/codex_usage_ok.json").into(),
            stderr: String::new(),
        })
    }
    fn run_guard(
        &self,
        _provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("fixtures/codexbar/codex_guard_ok.json").into(),
            stderr: String::new(),
        })
    }
}
struct Source {
    scope: Vec<GithubRepo>,
    include_issues: bool,
    body: RefCell<Value>,
    calls: Cell<usize>,
    unassign_at: Option<usize>,
}
impl Source {
    fn new() -> Self {
        let connection = |nodes| json!({"nodes":nodes,"pageInfo":{"hasNextPage":false}});
        Self {
            scope: Vec::new(),
            include_issues: true,
            calls: Cell::new(0),
            unassign_at: None,
            body: RefCell::new(
                json!({"data":{"rateLimit":{"cost":1,"remaining":4999,"limit":5000,"resetAt":"2026-12-15T16:00:00Z"},"r0":{"pullRequests":connection(json!([])),"issues":connection(json!([{"id":"acme-issue-1","number":1,"title":"Expose the result","state":"OPEN","createdAt":"2026-12-14T14:00:00Z","updatedAt":"2026-12-15T14:00:00Z","body":"## Goal\nExpose a deterministic result\n## Acceptance criteria\nThe regression tests pass", "author":{"login":"acme-user"},"assignees":connection(json!([{"login":"acme-user"}])),"labels":connection(json!([])),"blockedBy":connection(json!([])),"projectItems":connection(json!([])),"issueFieldValues":connection(json!([])),"closedByPullRequestsReferences":connection(json!([])),"comments":connection(json!([]))}]))}}}),
            ),
        }
    }
    fn edit(&self, field: &str, value: Value) -> Result<(), Box<dyn Error>> {
        let mut body = self.body.borrow_mut();
        let issue = body
            .pointer_mut("/data/r0/issues/nodes/0")
            .ok_or("issue fixture")?;
        issue[field] = value;
        Ok(())
    }
}
impl AdapterSource for Source {
    fn github_scope(&self) -> Option<(&[GithubRepo], bool)> {
        (!self.scope.is_empty()).then_some((&self.scope, self.include_issues))
    }

    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }
    fn collect(
        &self,
        _previous: Option<&agent_supervisor::state::ApiConsumption>,
        now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        let call = self.calls.get();
        self.calls.set(call + 1);
        if self.unassign_at.is_some_and(|at| call >= at) {
            self.edit(
                "assignees",
                json!({"nodes":[],"pageInfo":{"hasNextPage":false}}),
            )
            .map_err(|error| RunError::SourceConfig {
                message: error.to_string(),
            })?;
        }
        parse_graphql_response(
            &[GithubRepo::parse("acme-corp/service").map_err(RunError::Digest)?],
            &RawGraphqlResponse {
                status_code: 200,
                body: self.body.borrow().to_string(),
            },
            now,
        )
        .map_err(RunError::Digest)
    }
}
struct Dispatcher<'a> {
    store: &'a StateStore,
    calls: Cell<usize>,
    outcome: Option<WakeupOutcome>,
}
impl WakeupDispatcher for Dispatcher<'_> {
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.calls.set(self.calls.get() + 1);
        let persisted =
            self.store
                .load_state()
                .map_err(RunError::Store)?
                .ok_or(RunError::InvalidConfig {
                    reason: "missing pre-launch state",
                })?;
        assert_eq!(persisted.planning().reservations.len(), 1);
        assert!(
            persisted
                .planning()
                .reservations
                .values()
                .all(|reservation| reservation.delivery == ReservationDelivery::Starting)
        );
        assert!(matches!(
            self.store.try_acquire_run_lock().map_err(RunError::Store)?,
            RunLockAcquisition::Busy
        ));
        assert_eq!(batch.decisions.len(), 1);
        self.outcome.ok_or_else(|| RunError::WakeupDispatch {
            message: "acceptance unknown after disconnect".into(),
        })
    }
}

#[test]
fn reserves_atomically_before_delivery_and_rejects_duplicate_passes() -> Result<(), Box<dyn Error>>
{
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    let baseline = h.pass(0, &source, &dispatcher)?;
    assert_eq!(baseline.pending_decisions.len(), 1);
    let sent = h.pass(2, &source, &dispatcher)?;
    assert_eq!(sent.sent_decisions.len(), 1);
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(state.planning().wakeups.len(), 1);
    assert!(
        state
            .planning()
            .reservations
            .values()
            .all(|reservation| reservation.delivery == ReservationDelivery::Dispatched)
    );
    h.pass(14, &source, &dispatcher)?;
    assert_eq!(dispatcher.calls.get(), 1);
    Ok(())
}

#[test]
fn uncertain_launch_keeps_its_slot_and_explicit_relaunch_recovers() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: None,
    };
    h.pass(0, &source, &dispatcher)?;
    assert!(h.pass(2, &source, &dispatcher).is_err());
    let held = h.store.load_state()?.ok_or("state")?;
    assert_eq!(held.planning().reservations.len(), 1);
    let next = h.pass(14, &source, &dispatcher)?;
    assert_eq!(next.counters.wakeups, 0);
    assert_eq!(dispatcher.calls.get(), 1);
    let id = held.decisions().first().ok_or("pending")?.id();
    agent_supervisor::control::relaunch(&h.store, id, &Timestamp::parse("2026-12-15T14:15:00Z")?)?;
    let accepted = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    assert_eq!(h.pass(16, &source, &accepted)?.sent_decisions.len(), 1);
    Ok(())
}

#[test]
fn skipped_launch_releases_only_the_new_reservation() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let skipped = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Skipped),
    };
    h.pass(0, &source, &skipped)?;
    h.pass(2, &source, &skipped)?;
    assert!(
        h.store
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .is_empty()
    );
    let accepted = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    assert_eq!(h.pass(4, &source, &accepted)?.sent_decisions.len(), 1);
    Ok(())
}

#[test]
fn assignment_is_verified_again_immediately_before_dispatch() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source {
        unassign_at: Some(2),
        ..Source::new()
    };
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    let changed = h.pass(2, &source, &dispatcher)?;
    assert_eq!(dispatcher.calls.get(), 0);
    assert!(
        changed
            .plan
            .ok_or("plan")?
            .items
            .iter()
            .all(|item| item.reason == Reason::NotAssigned)
    );
    let dropped = h.pass(4, &source, &dispatcher)?;
    assert!(dropped.pending_decisions.is_empty());
    assert!(!dropped.obsoleted_decisions.is_empty());
    Ok(())
}

#[test]
fn native_dependencies_re_evaluate_on_the_next_pass() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    source.edit(
        "labels",
        json!({"nodes":[{"name":"urgent"}],"pageInfo":{"hasNextPage":false}}),
    )?;
    source.edit("blockedBy",json!({"nodes":[{"number":2,"state":"OPEN","stateReason":null,"repository":{"nameWithOwner":"acme-corp/service"}}],"pageInfo":{"hasNextPage":false}}))?;
    let baseline = h.pass(0, &source, &dispatcher)?;
    assert!(
        baseline
            .plan
            .ok_or("plan")?
            .items
            .iter()
            .all(|item| item.reason == Reason::DependencyOpen)
    );
    h.pass(2, &source, &dispatcher)?;
    assert_eq!(dispatcher.calls.get(), 0);
    source.edit("blockedBy",json!({"nodes":[{"number":2,"state":"CLOSED","stateReason":"NOT_PLANNED","repository":{"nameWithOwner":"acme-corp/service"}}],"pageInfo":{"hasNextPage":false}}))?;
    assert!(
        h.pass(4, &source, &dispatcher)?
            .plan
            .ok_or("plan")?
            .items
            .iter()
            .all(|item| item.reason == Reason::DependencyConfirmation)
    );
    source.edit("blockedBy",json!({"nodes":[{"number":2,"state":"CLOSED","stateReason":"COMPLETED","repository":{"nameWithOwner":"acme-corp/service"}}],"pageInfo":{"hasNextPage":false}}))?;
    assert_eq!(h.pass(6, &source, &dispatcher)?.sent_decisions.len(), 1);
    Ok(())
}

#[test]
fn local_planning_fields_publish_together_and_legacy_state_is_readable()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Skipped),
    };
    h.pass(0, &Source::new(), &dispatcher)?;
    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("lock".into());
    };
    let initial = lock.load_state()?.ok_or("state")?;
    let mut next = initial.clone();
    let until = Timestamp::parse("2026-12-15T15:00:00Z")?;
    next.planning_mut()
        .cooldowns
        .insert("acme-corp/service#1".into(), until.clone());
    next.planning_mut()
        .retry_after
        .insert("acme-corp/service#1".into(), until);
    next.planning_mut()
        .paused_repositories
        .insert(RepositoryId::parse("acme-corp/service")?);
    next.planning_mut().handled_events.insert("event-1".into());
    let staged = lock.stage_state(&next)?;
    assert_eq!(h.store.load_state()?, Some(initial.clone()));
    staged.abort()?;
    assert_eq!(h.store.load_state()?, Some(initial));
    lock.save_state(&next)?;
    assert_eq!(h.store.load_state()?, Some(next.clone()));
    let mut legacy = serde_json::to_value(next)?;
    legacy.as_object_mut().ok_or("object")?.remove("planning");
    let decoded: agent_supervisor::store::MachineState = serde_json::from_value(legacy)?;
    assert_eq!(
        decoded.planning(),
        &agent_supervisor::plan::PlanState::default()
    );
    Ok(())
}

#[test]
fn a_linked_pr_converts_a_starting_slot_to_a_waiting_task() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    h.pass(2, &source, &dispatcher)?;
    source.edit("closedByPullRequestsReferences", json!({"pageInfo":{"hasNextPage":false},"nodes":[{"state":"OPEN","number":3,"repository":{"nameWithOwner":"acme-corp/service"}}]}))?;
    h.pass(14, &source, &dispatcher)?;
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(state.planning().reservations.len(), 1);
    assert!(
        state
            .planning()
            .reservations
            .values()
            .all(|reservation| !reservation.active)
    );
    assert_eq!(dispatcher.calls.get(), 1);
    Ok(())
}

#[test]
fn malformed_persisted_reservations_fail_closed() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    h.pass(2, &source, &dispatcher)?;
    let state = h.store.load_state()?.ok_or("state")?;
    let mut invalid = serde_json::to_value(state)?;
    let reservation = invalid
        .pointer_mut("/planning/reservations/acme-corp~1service#1")
        .ok_or("reservation")?;
    reservation["work_id"] = json!("acme-corp/service#2");
    assert!(serde_json::from_value::<agent_supervisor::store::MachineState>(invalid).is_err());
    Ok(())
}

#[test]
fn completed_work_releases_capacity_only_after_a_complete_read_of_the_same_scope()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let mut source = Source {
        scope: vec![GithubRepo::parse("acme-corp/service")?],
        ..Source::new()
    };
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    h.pass(2, &source, &dispatcher)?;
    *source
        .body
        .borrow_mut()
        .pointer_mut("/data/r0/issues/nodes")
        .ok_or("nodes")? = json!([]);
    source
        .body
        .borrow_mut()
        .as_object_mut()
        .ok_or("body")?
        .insert(
            "errors".into(),
            json!([{"path":["r0","issues"],"message":"temporary failure"}]),
        );
    h.pass(14, &source, &dispatcher)?;
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .len(),
        1
    );
    source
        .body
        .borrow_mut()
        .as_object_mut()
        .ok_or("body")?
        .remove("errors");
    source.include_issues = false;
    h.pass(16, &source, &dispatcher)?;
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .len(),
        1
    );
    source.include_issues = true;
    h.pass(18, &source, &dispatcher)?;
    assert!(
        h.store
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .is_empty()
    );
    assert_eq!(dispatcher.calls.get(), 1);
    Ok(())
}

#[test]
fn an_ignored_issue_does_not_consume_the_next_eligible_start() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    {
        let mut body = source.body.borrow_mut();
        let nodes = body
            .pointer_mut("/data/r0/issues/nodes")
            .and_then(Value::as_array_mut)
            .ok_or("nodes")?;
        let mut second = nodes.first().ok_or("first")?.clone();
        *second.get_mut("id").ok_or("id")? = json!("acme-issue-2");
        *second.get_mut("number").ok_or("number")? = json!(2);
        nodes.push(second);
    }
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    let state = h.store.load_state()?.ok_or("state")?;
    agent_supervisor::control::ignore(&h.store, state.decisions().first().ok_or("decision")?.id())?;
    let report = h.pass(2, &source, &dispatcher)?;
    assert_eq!(report.sent_decisions.len(), 1);
    assert!(
        report
            .plan
            .ok_or("plan")?
            .items
            .iter()
            .any(|item| item.reason == Reason::Ignored)
    );
    assert!(
        h.store
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .contains_key("acme-corp/service#2")
    );
    Ok(())
}

#[path = "plan_run/queue.rs"]
mod queue;

#[path = "plan_run/inspection.rs"]
mod inspection;

#[path = "plan_run/resilience.rs"]
mod resilience;

#[path = "plan_run/metrics.rs"]
mod metrics;

#[path = "plan_run/inspection_controls.rs"]
mod inspection_controls;
