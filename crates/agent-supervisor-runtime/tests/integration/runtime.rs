use std::{
    cell::Cell,
    error::Error,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
    CiStatus, CommitSha, ConsumptionUnit, ExternalId, Forge, NonEmptyText, PullRequest,
    PullRequestInput, PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_process::{
    command::{CommandOutput, RunnerError},
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    route::{CodexbarRunner, GuardWindow, Provider},
};
use agent_supervisor_runtime::{
    control,
    observations::Observations,
    projection::{decision_rows, history_rows, queue_rows},
    run::{
        AdapterSource, DisabledWakeupDispatcher, HerdrSource, RunError, RunPolicies, RunStatus,
        WakeupBatch, WakeupDispatcher, WakeupOutcome, preview_pass, run_pass,
        sources::{RunSources, SourceOverrides},
    },
};
use agent_supervisor_store::store::{RunLockAcquisition, RunMode, StateStore};

type TestResult = Result<(), Box<dyn Error>>;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "runtime-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct StaticHerdr(HerdrSnapshot);

impl HerdrSource for StaticHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.0.clone())
    }
}

struct StaticAdapter(AdapterResult);

impl AdapterSource for StaticAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.0.adapter()
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

struct UnavailableCodexbar;

impl CodexbarRunner for UnavailableCodexbar {
    fn run_usage(&self, _provider: Provider) -> Result<CommandOutput, RunnerError> {
        Err(RunnerError::SpawnFailed("stub codexbar".to_owned()))
    }

    fn run_guard(
        &self,
        _provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        Err(RunnerError::SpawnFailed("stub codexbar".to_owned()))
    }
}

struct CountingDispatcher(Cell<usize>);

impl WakeupDispatcher for CountingDispatcher {
    fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.0.set(self.0.get() + 1);
        Ok(WakeupOutcome::Skipped)
    }
}

fn empty_herdr() -> Result<HerdrSnapshot, Box<dyn Error>> {
    Ok(parse_snapshot_str(include_str!(
        "../../../../tests/fixtures/herdr/snapshot_no_agents.json"
    ))?)
}

fn github_result(
    collected_at: &str,
    conclusion: Option<CiConclusion>,
) -> Result<AdapterResult, Box<dyn Error>> {
    let at = Timestamp::parse(collected_at)?;
    let ci_runs = match conclusion {
        Some(conclusion) => vec![CiRun::new(
            ExternalId::parse("check-1")?,
            NonEmptyText::parse("ci")?,
            1,
            CiStatus::Completed,
            Some(conclusion),
            Some(at.clone()),
        )?],
        None => Vec::new(),
    };
    let pr = PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme-corp/service")?,
        number: PullRequestNumber::new(7)?,
        title: NonEmptyText::parse("Stabilize runtime boundary")?,
        author: ActorId::parse("octocat")?,
        source_branch: None,
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")?,
        updated_at: at.clone(),
        ci_runs,
        reviews: Vec::new(),
        requested_reviewers: None,
        reviewer_assignments: None,
        review_viewer: None,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?;
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: at,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            1,
            Some(4999),
            Some(5000),
            None,
        )?,
        partial_errors: Vec::new(),
        pull_requests: vec![pr],
        tickets: Vec::new(),
    })?)
}

#[test]
fn runtime_pass_records_durable_observations_and_serves_read_projections() -> TestResult {
    let temp = TempRoot::new("pass-observations")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let herdr = StaticHerdr(empty_herdr()?);
    let codexbar = UnavailableCodexbar;
    let dispatcher = DisabledWakeupDispatcher;

    let t1 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let baseline = run_pass(
        &store,
        t1,
        &herdr,
        &StaticAdapter(github_result("2026-12-15T14:00:00Z", None)?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);

    let t2 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let evaluated = run_pass(
        &store,
        t2.clone(),
        &herdr,
        &StaticAdapter(github_result(
            "2026-12-15T14:05:00Z",
            Some(CiConclusion::Failure),
        )?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(evaluated.status, RunStatus::Evaluated);
    assert_eq!(evaluated.created_decisions.len(), 1);

    let mut state = store.load_state()?.ok_or("persisted state")?;
    let observations = Observations::load(store.paths())?;
    assert_eq!(observations.passes.len(), 2);
    assert_eq!(observations.state_updated_at.as_ref(), Some(&t2));
    assert_eq!(observations.adapters.len(), 1);
    state.set_live_adapters(&observations.adapters);

    let decisions = decision_rows(&state, &store, &t2, &observations)?;
    assert_eq!(decisions.len(), 1);
    let first = decisions.first().ok_or("first decision row")?;
    assert_eq!(first.kind, "ci_failure");
    assert_eq!(first.status, "pending");

    let queue = queue_rows(&state, &decisions);
    assert_eq!(queue.len(), 1);
    assert!(history_rows(&state, &store)?.is_empty());
    Ok(())
}

#[test]
fn preview_pass_leaves_store_and_dispatcher_untouched() -> TestResult {
    let temp = TempRoot::new("preview")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let herdr = StaticHerdr(empty_herdr()?);
    let adapter = StaticAdapter(github_result(
        "2026-12-15T14:00:00Z",
        Some(CiConclusion::Failure),
    )?);
    let codexbar = UnavailableCodexbar;
    let policies = RunPolicies::default();

    let report = preview_pass(
        &store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &herdr,
        &[&adapter],
        &codexbar,
        &policies,
    )?;
    assert!(report.preview);
    assert_eq!(report.status, RunStatus::Evaluated);
    assert!(!store.paths().state_file().exists());
    assert!(!store.paths().state_dir().join("observations.json").exists());
    Ok(())
}

#[test]
fn lock_contention_and_pause_control_short_circuit_without_dispatch() -> TestResult {
    let temp = TempRoot::new("lock-pause")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let herdr = StaticHerdr(empty_herdr()?);
    let adapter = StaticAdapter(github_result("2026-12-15T14:00:00Z", None)?);
    let codexbar = UnavailableCodexbar;
    let dispatcher = CountingDispatcher(Cell::new(0));
    let now = Timestamp::parse("2026-12-15T14:00:00Z")?;

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock acquisition".into());
    };
    let busy = run_pass(
        &store,
        now.clone(),
        &herdr,
        &adapter,
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(busy.status, RunStatus::LockedBusy);
    assert_eq!(dispatcher.0.get(), 0);
    lock.release()?;

    control::set_paused(store.paths(), true)?;
    assert!(control::is_paused(store.paths())?);
    let paused = run_pass(&store, now, &herdr, &adapter, &codexbar, &dispatcher)?;
    assert_eq!(paused.status, RunStatus::Paused);
    assert_eq!(dispatcher.0.get(), 0);
    Ok(())
}

#[test]
fn source_overrides_validate_configuration_without_cli_parser() -> TestResult {
    let temp = TempRoot::new("sources")?;
    let missing_sources = temp.0.join("empty.toml");
    fs::write(&missing_sources, "version = 1\n")?;
    assert!(
        RunSources::load(&SourceOverrides {
            config: Some(missing_sources.clone()),
            ..SourceOverrides::default()
        })
        .is_err()
    );
    let combined_toml = temp.0.join("combined.toml");
    fs::write(
        &combined_toml,
        "version = 1\n[linear]\nteam = \"ENG\"\nworkspace = \"work\"\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"github\"\n",
    )?;
    let loaded_file = RunSources::load_file(&combined_toml)?;
    assert_eq!(
        loaded_file.github_repos,
        vec!["acme-corp/service".to_owned()]
    );
    assert_eq!(loaded_file.linear_team.as_deref(), Some("ENG"));
    assert_eq!(loaded_file.linear_workspace.as_deref(), Some("work"));

    let combined_overrides = RunSources::load(&SourceOverrides {
        config: Some(missing_sources.clone()),
        repos: vec!["acme-corp/service".to_owned()],
        linear_team: Some("ENG".to_owned()),
        ..SourceOverrides::default()
    })?;
    assert_eq!(
        combined_overrides.github_repos,
        vec!["acme-corp/service".to_owned()]
    );
    assert_eq!(combined_overrides.linear_team.as_deref(), Some("ENG"));

    assert!(
        RunSources::load(&SourceOverrides {
            config: Some(missing_sources.clone()),
            repos: vec!["acme-corp/service".to_owned()],
            linear_workspace: Some("work".to_owned()),
            ..SourceOverrides::default()
        })
        .is_err()
    );

    let loaded = RunSources::load(&SourceOverrides {
        config: Some(missing_sources),
        repos: vec!["acme-corp/service".to_owned()],
        ..SourceOverrides::default()
    })?;
    assert_eq!(loaded.github_repos, vec!["acme-corp/service".to_owned()]);
    assert!(loaded.linear_team.is_none());
    Ok(())
}
