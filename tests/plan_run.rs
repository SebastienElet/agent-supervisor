use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    error::Error,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_collect::github::{GithubRepo, RawGraphqlResponse, parse_graphql_response};
use agent_supervisor_domain::{AdapterId, AdapterResult, RepositoryId, Timestamp};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
};
use agent_supervisor_runtime::plan::PlanPolicy;
use agent_supervisor_runtime::run::{
    AdapterSource, HerdrSource, RunError, RunPolicies, WakeupBatch, WakeupDispatcher,
    WakeupOutcome, run_pass_with_planning,
};
use agent_supervisor_store::store::{RunLockAcquisition, RunMode, StateStore};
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
        source: &dyn AdapterSource,
        dispatcher: &dyn WakeupDispatcher,
    ) -> Result<agent_supervisor_runtime::run::RunReport, RunError> {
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
        _previous: Option<&agent_supervisor_domain::ApiConsumption>,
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
        assert!(persisted.planning().reservations.is_empty());
        assert!(batch.decisions.iter().all(|decision| {
            persisted
                .planning()
                .retry_after
                .contains_key(decision.id().as_str())
        }));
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

#[path = "plan_run/inspection.rs"]
mod inspection;

#[path = "plan_run/metrics.rs"]
mod metrics;

#[path = "plan_run/inspection_controls.rs"]
mod inspection_controls;
