use std::{collections::BTreeMap, error::Error, fs, num::NonZeroU32, path::PathBuf};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, Forge,
    NonEmptyText, PartialError, PartialErrorScope, RepositoryId, Timestamp,
};
use agent_supervisor_planning::{
    CandidateKind, Reason, RepositoryPolicy, RepositoryRule, wakeup::WakeupPolicy,
};
use agent_supervisor_process::{
    command::{CommandOutput, RunnerError},
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    route::{CodexbarRunner, GuardWindow, Provider},
};
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{
        AdapterSource, BlockedConfig, BlockedScope, DisabledWakeupDispatcher, HerdrSource,
        RunError, RunPassOptions,
        dispatch::{DEFAULT_COMPLETION_CONFIRM_SECS, DispatchConfig, DispatchRepository},
        execute_run_pass,
    },
};
use agent_supervisor_store::store::{RunMode, StateStore};
use serde_json::{Value, json};

use super::super::{
    Snapshot, status_digest,
    tui::{RenderState, render_to_string},
};
use super::support::temp_dir;

struct StaticAdapter(AdapterResult);

impl AdapterSource for StaticAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.0.adapter()
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

struct EmptyHerdr;

impl HerdrSource for EmptyHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        parse_snapshot_str(include_str!(
            "../../../tests/fixtures/herdr/snapshot_no_agents.json"
        ))
    }
}

struct HealthyQuota;

impl CodexbarRunner for HealthyQuota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("fixture unavailable".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../tests/fixtures/codexbar/codex_usage_ok.json").to_owned(),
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
            stdout: include_str!("../../../tests/fixtures/codexbar/codex_guard_ok.json").to_owned(),
            stderr: String::new(),
        })
    }
}

fn pr_json(number: u64, author: &str, destination: &str, check_name: &str, at: &str) -> Value {
    json!({
        "forge": "github",
        "repository": "demo/repo",
        "number": number,
        "title": format!("PR #{number}"),
        "state": "open",
        "is_draft": false,
        "head_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "author": author,
        "destination_branch": destination,
        "updated_at": at,
        "ci_runs": [{
            "id": format!("check-{number}"),
            "name": check_name,
            "attempt": 1,
            "status": "completed",
            "conclusion": "failure",
            "updated_at": null
        }],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": [],
        "requested_reviewers": []
    })
}

fn build_policy(root: &std::path::Path) -> Result<PlanPolicy, Box<dyn Error>> {
    let prompts_dir = root.join("prompts");
    fs::create_dir_all(&prompts_dir)?;
    fs::write(prompts_dir.join("fix_ci.md"), "Fix CI for {{repo}}.")?;
    fs::write(
        root.join("config.toml"),
        r#"version = 1
skills = ["implement", "tdd"]

[profiles.codex]
harness = "codex"
provider_pool = "codex"

[workflows.ticket.steps.fix_ci]
on = ["ci_failed"]
priority = 90
action = "agent"
profile = "codex"
prompt = "prompts/fix_ci.md"
variables = ["repo"]

[contexts.work.repositories."demo/repo"]
forge = "github"
bot = "work-bot"
user = "work-bot"
checkout = "/tmp/demo/repo"
policy = "assigned"
ci_fix_only_own_pull_requests = true
exclude_ci_check_keys = ["advisory"]
exclude_destination_branches = ["main"]
workflows = ["ticket"]
"#,
    )?;
    let dispatch = DispatchConfig {
        config_dir: root.to_path_buf(),
        config_path: None,
        repositories: BTreeMap::from([(
            RepositoryId::parse("demo/repo")?,
            DispatchRepository {
                context: "work".to_owned(),
                forge: agent_supervisor_config::WorkflowForge::Github,
                bot: Some("work-bot".to_owned()),
                user: Some("work-bot".to_owned()),
                checkout: PathBuf::from("/tmp/demo/repo"),
                herdr_runtime: agent_supervisor_config::HerdrRuntime::Tui,
            },
        )]),
        completion_confirm_secs: NonZeroU32::new(DEFAULT_COMPLETION_CONFIRM_SECS)
            .ok_or("default completion confirm secs")?,
        bkt_context: None,
        linear_workspace: None,
    };
    let mut policy = PlanPolicy::default();
    policy.repositories.insert(
        RepositoryId::parse("demo/repo")?,
        RepositoryRule {
            policy: RepositoryPolicy::Assigned,
            user: Some("work-bot".to_owned()),
            active_cap: None,
        },
    );
    dispatch.configure_policy(&mut policy)?;
    Ok(policy)
}

fn pass_options<'a>(
    policy: &'a PlanPolicy,
    wakeup: &'a WakeupPolicy,
    scope: &'a BlockedScope,
) -> RunPassOptions<'a> {
    RunPassOptions {
        planning: policy,
        cleanup: None,
        self_update: None,
        policy: wakeup,
        blocked_config: BlockedConfig::default(),
        blocked_scope: Some(scope),
        budget_policy: None,
    }
}

fn run_baseline_pass(
    store: &StateStore,
    at: &str,
    consumption: ApiConsumption,
    options: RunPassOptions<'_>,
) -> Result<(), Box<dyn Error>> {
    let empty_adapter = StaticAdapter(AdapterResult::new(AdapterResultInput {
        schema_version: 1,
        adapter: AdapterId::Github,
        collected_at: Timestamp::parse(at)?,
        api_consumption: consumption,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    })?);
    execute_run_pass(
        store,
        Timestamp::parse(at)?,
        &EmptyHerdr,
        &[&empty_adapter],
        &HealthyQuota,
        &DisabledWakeupDispatcher,
        options,
    )?;
    Ok(())
}

#[test]
fn status_hides_policy_excluded_ci_fixes_without_degraded_flag() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("status-policy-exclusions")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let policy = build_policy(&root)?;
    let wakeup = WakeupPolicy::default();
    let scope = BlockedScope::default();
    let options = pass_options(&policy, &wakeup, &scope);

    let consumption = ApiConsumption::new(ConsumptionUnit::Requests, 0, None, None, None)?;
    run_baseline_pass(&store, "2026-12-23T13:55:00Z", consumption.clone(), options)?;

    let t1 = "2026-12-23T14:00:00Z";
    let excluded_adapter = StaticAdapter(AdapterResult::new(AdapterResultInput {
        schema_version: 1,
        adapter: AdapterId::Github,
        collected_at: Timestamp::parse(t1)?,
        api_consumption: consumption,
        pull_requests: vec![
            serde_json::from_value(pr_json(1, "other-author", "develop", "test", t1))?,
            serde_json::from_value(pr_json(2, "work-bot", "develop", "advisory", t1))?,
            serde_json::from_value(pr_json(3, "work-bot", "main", "test", t1))?,
        ],
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    })?);

    let pass = execute_run_pass(
        &store,
        Timestamp::parse(t1)?,
        &EmptyHerdr,
        &[&excluded_adapter],
        &HealthyQuota,
        &DisabledWakeupDispatcher,
        options,
    )?;
    let plan = pass.plan.ok_or("plan")?;
    assert!(
        plan.items.is_empty(),
        "policy-excluded PRs must yield no planned items: {:?}",
        plan.items
    );

    let snapshot = Snapshot::read_at(&store, Some(t1))?;
    let digest = status_digest::render(&snapshot);
    assert!(digest.contains("AGENT SUPERVISOR [LIVE]"), "{digest}");
    assert!(!digest.contains("DEGRADED"), "{digest}");
    assert!(
        digest.contains("No active work items or alerts."),
        "{digest}"
    );
    for excluded_pr in ["demo/repo#1", "demo/repo#2", "demo/repo#3"] {
        assert!(!digest.contains(excluded_pr), "{digest}");
    }
    let tui_wide = render_to_string(&snapshot, &RenderState::default(), 120, 30)?;
    assert!(!tui_wide.contains("DEGRADED"), "{tui_wide}");

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn status_reports_degraded_for_real_adapter_outage() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("status-real-outage")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let policy = build_policy(&root)?;
    let wakeup = WakeupPolicy::default();
    let scope = BlockedScope::default();
    let options = pass_options(&policy, &wakeup, &scope);

    let consumption = ApiConsumption::new(ConsumptionUnit::Requests, 0, None, None, None)?;
    run_baseline_pass(&store, "2026-12-23T14:00:00Z", consumption.clone(), options)?;

    let t1 = "2026-12-23T14:05:00Z";
    let own_pr_input = AdapterResultInput {
        schema_version: 1,
        adapter: AdapterId::Github,
        collected_at: Timestamp::parse(t1)?,
        api_consumption: consumption,
        pull_requests: vec![serde_json::from_value(pr_json(
            4, "work-bot", "develop", "test", t1,
        ))?],
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    };
    let own_pr_adapter = StaticAdapter(AdapterResult::new(own_pr_input.clone())?);
    let healthy_pass = execute_run_pass(
        &store,
        Timestamp::parse(t1)?,
        &EmptyHerdr,
        &[&own_pr_adapter],
        &HealthyQuota,
        &DisabledWakeupDispatcher,
        options,
    )?;
    let healthy_plan = healthy_pass.plan.ok_or("healthy plan")?;
    assert!(
        healthy_plan.items.iter().any(|item| {
            item.candidate.kind == CandidateKind::CiFix && item.reason == Reason::Selected
        }),
        "expected healthy own PR to be Selected: {:?}",
        healthy_plan.items
    );

    let t2 = "2026-12-23T14:10:00Z";
    let mut outage_input = own_pr_input;
    outage_input.collected_at = Timestamp::parse(t2)?;
    outage_input.pull_requests.clear();
    outage_input.partial_errors.push(PartialError::new(
        PartialErrorScope::Repository {
            forge: Forge::Github,
            repository: RepositoryId::parse("demo/repo")?,
        },
        None,
        NonEmptyText::parse("GitHub API 503 service unavailable")?,
    ));
    let outage_adapter = StaticAdapter(AdapterResult::new(outage_input)?);
    execute_run_pass(
        &store,
        Timestamp::parse(t2)?,
        &EmptyHerdr,
        &[&outage_adapter],
        &HealthyQuota,
        &DisabledWakeupDispatcher,
        options,
    )?;

    let degraded_snapshot = Snapshot::read_at(&store, Some(t2))?;
    assert!(
        degraded_snapshot
            .planned
            .items
            .iter()
            .any(|item| item.candidate.kind == CandidateKind::CiFix
                && item.reason == Reason::Degraded)
    );
    let degraded_digest = status_digest::render(&degraded_snapshot);
    assert!(
        degraded_digest.contains("AGENT SUPERVISOR [LIVE · DEGRADED]"),
        "{degraded_digest}"
    );

    fs::remove_dir_all(root)?;
    Ok(())
}
