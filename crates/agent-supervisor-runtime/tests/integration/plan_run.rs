use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    error::Error,
};

use agent_supervisor_collect::github::{GithubRepo, RawGraphqlResponse, parse_graphql_response};
use agent_supervisor_domain::{AdapterId, AdapterResult, RepositoryId, Timestamp};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{
        AdapterSource, RunError, RunPolicies, RunReport, WakeupBatch, WakeupDispatcher,
        WakeupOutcome, run_pass_with_planning,
    },
};
use agent_supervisor_store::store::{RunLockAcquisition, RunMode, StateStore};
use serde_json::{Value, json};

use crate::runtime_support::{codexbar::StubCodexbar, herdr::StaticHerdr, temp_root::TempRoot};

mod capacity;
mod delivery;
mod dependencies;
mod linear_and_issues;
mod manual_sessions;
mod pr_lifecycle;
mod preview;
mod queue;
mod reservations;
mod resilience;
mod upgrade;

pub(crate) struct Harness {
    pub root: TempRoot,
    pub store: StateStore,
    pub policies: RunPolicies,
}

impl Harness {
    pub(crate) fn new() -> Result<Self, Box<dyn Error>> {
        let root = TempRoot::new("plan-run", "harness")?;
        let store = root.store(RunMode::Live);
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

    pub(crate) fn pass(
        &self,
        minute: u8,
        source: &dyn AdapterSource,
        dispatcher: &dyn WakeupDispatcher,
    ) -> Result<RunReport, RunError> {
        let herdr = StaticHerdr::ok().map_err(|error| RunError::SourceConfig {
            message: error.to_string(),
        })?;
        let codexbar = StubCodexbar::codex_eligible();
        run_pass_with_planning(
            &self.store,
            Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))
                .map_err(RunError::Validation)?,
            &herdr,
            &[source],
            &codexbar,
            dispatcher,
            &self.policies,
        )
    }
}

pub(crate) struct Source {
    pub scope: Vec<GithubRepo>,
    pub include_issues: bool,
    pub body: RefCell<Value>,
    pub calls: Cell<usize>,
    pub unassign_at: Option<usize>,
}

impl Source {
    pub(crate) fn new() -> Self {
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

    pub(crate) fn with_second_issue() -> Result<Self, Box<dyn Error>> {
        let source = Self::new();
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
        Ok(source)
    }

    pub(crate) fn edit(&self, field: &str, value: Value) -> Result<(), Box<dyn Error>> {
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

pub(crate) struct Dispatcher<'a> {
    pub store: &'a StateStore,
    pub calls: Cell<usize>,
    pub outcome: Option<WakeupOutcome>,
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
