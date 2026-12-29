use std::{collections::HashMap, error::Error, sync::Mutex};

use agent_supervisor_collect::github::DigestError;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, SCHEMA_VERSION,
    Timestamp,
};
use agent_supervisor_process::{
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
};
use agent_supervisor_runtime::run::{
    AdapterSource, HerdrSource, RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome,
};

pub(crate) const HERDR_EMPTY_FIXTURE: &str =
    include_str!("../fixtures/herdr/snapshot_no_agents.json");
pub(crate) const GITHUB_COMPLETE_FIXTURE: &str =
    include_str!("../fixtures/github_graphql_complete.json");
pub(crate) const CODEX_USAGE_OK: &str = include_str!("../fixtures/codexbar/codex_usage_ok.json");
pub(crate) const CODEX_GUARD_OK: &str = include_str!("../fixtures/codexbar/codex_guard_ok.json");
pub(crate) const CURSOR_USAGE_OK: &str = include_str!("../fixtures/codexbar/cursor_usage_ok.json");

pub(crate) struct StaticHerdr {
    snapshot: Result<HerdrSnapshot, String>,
}

impl StaticHerdr {
    pub(crate) fn ok() -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            snapshot: Ok(parse_snapshot_str(HERDR_EMPTY_FIXTURE)?),
        })
    }

    pub(crate) const fn from_snapshot(snapshot: HerdrSnapshot) -> Self {
        Self {
            snapshot: Ok(snapshot),
        }
    }

    pub(crate) fn failing(message: &str) -> Self {
        Self {
            snapshot: Err(message.to_owned()),
        }
    }
}

impl HerdrSource for StaticHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        match &self.snapshot {
            Ok(snapshot) => Ok(snapshot.clone()),
            Err(message) => Err(HerdrError::CommandFailed {
                status_code: Some(1),
                stderr: message.clone(),
            }),
        }
    }
}

pub(crate) struct StubCodexbar {
    usage: HashMap<Provider, Result<CommandOutput, RunnerError>>,
    guard: HashMap<(Provider, GuardWindow), Result<CommandOutput, RunnerError>>,
}

impl StubCodexbar {
    pub(crate) fn all_unavailable() -> Self {
        Self {
            usage: HashMap::new(),
            guard: HashMap::new(),
        }
    }

    pub(crate) fn codex_eligible() -> Self {
        let mut usage = HashMap::new();
        usage.insert(
            Provider::Codex,
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: CODEX_USAGE_OK.to_owned(),
                stderr: String::new(),
            }),
        );
        let mut guard = HashMap::new();
        guard.insert(
            (Provider::Codex, GuardWindow::Weekly),
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: CODEX_GUARD_OK.to_owned(),
                stderr: String::new(),
            }),
        );
        Self { usage, guard }
    }
}

impl CodexbarRunner for StubCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        self.usage
            .get(&provider)
            .cloned()
            .unwrap_or_else(|| Err(RunnerError::SpawnFailed("codexbar unavailable".to_owned())))
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        self.guard
            .get(&(provider, window))
            .cloned()
            .unwrap_or_else(|| Err(RunnerError::SpawnFailed("codexbar unavailable".to_owned())))
    }
}

pub(crate) struct StubAdapter {
    adapter: AdapterId,
    result: Result<AdapterResult, String>,
}

impl StubAdapter {
    pub(crate) const fn ok(result: AdapterResult) -> Self {
        Self {
            adapter: result.adapter(),
            result: Ok(result),
        }
    }

    pub(crate) fn failing(adapter: AdapterId, message: &str) -> Self {
        Self {
            adapter,
            result: Err(message.to_owned()),
        }
    }
}

impl AdapterSource for StubAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.adapter
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        match &self.result {
            Ok(result) => Ok(result.clone()),
            Err(message) => Err(RunError::Digest(DigestError::CommandFailed {
                exit_code: Some(1),
                stderr: message.clone(),
            })),
        }
    }
}

pub(crate) struct RecordingDispatcher {
    outcome: Result<WakeupOutcome, String>,
    batches: Mutex<Vec<WakeupBatch>>,
}

impl RecordingDispatcher {
    pub(crate) const fn accepting() -> Self {
        Self {
            outcome: Ok(WakeupOutcome::Sent),
            batches: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn failing(message: &str) -> Self {
        Self {
            outcome: Err(message.to_owned()),
            batches: Mutex::new(Vec::new()),
        }
    }
}

impl WakeupDispatcher for RecordingDispatcher {
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        if let Ok(mut guard) = self.batches.lock() {
            guard.push(batch.clone());
        }
        match &self.outcome {
            Ok(outcome) => Ok(*outcome),
            Err(message) => Err(RunError::WakeupDispatch {
                message: message.clone(),
            }),
        }
    }
}

pub(crate) fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

pub(crate) fn ephemeral_test_key(label: &str) -> String {
    format!("unit-test-key-{label}-{}", std::process::id())
}

pub(crate) fn empty_github_adapter(
    collected_at: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            0,
            Some(5000),
            Some(5000),
            None,
        )?,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    })?)
}
