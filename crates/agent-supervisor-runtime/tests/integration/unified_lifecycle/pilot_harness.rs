use std::{error::Error, path::PathBuf};

use agent_supervisor_config::GithubLifecycleMode;
use agent_supervisor_domain::{
    CommitSha, NonEmptyText,
    lifecycle::{ObservedCheckout, WorkItemCommand, WorkItemId},
};
use agent_supervisor_runtime::{
    lifecycle::{CheckoutInspection, GithubLifecyclePilotReport, GithubLifecycleRuntime},
    plan::PlanPolicy,
    run::RunPassOutcome,
    self_update::{SelfUpdateRunConfig, SelfUpdateRunner},
};
use agent_supervisor_store::store::{RunMode, StateStore};

use super::{
    MapCheckoutInspector, REPO, RecordingDispatcher, RecordingPort, StaticAdapter, StaticHerdr,
    TempRoot, github_issues_adapter,
    pilot_fixtures::{
        github_issues_with_open_pr_adapter, herdr_with_agents, herdr_with_single_agent,
        policy_with_mode, run_lifecycle_pass,
    },
    temp_root, ts,
};

pub(super) struct PilotHarness {
    pub dir: TempRoot,
    pub state_root: PathBuf,
    pub policy: PlanPolicy,
    pub legacy_dispatcher: RecordingDispatcher,
    pub port: RecordingPort,
    pub inspector: MapCheckoutInspector,
}

impl PilotHarness {
    pub(super) fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let dir = temp_root(label)?;
        let state_root = dir.join("state");
        Ok(Self {
            dir,
            state_root,
            policy: policy_with_mode(REPO, GithubLifecycleMode::Pilot)?,
            legacy_dispatcher: RecordingDispatcher::accepting(),
            port: RecordingPort::default(),
            inspector: MapCheckoutInspector::absent(),
        })
    }

    pub(super) fn store(&self) -> StateStore {
        StateStore::new(&self.state_root, RunMode::Live)
    }

    pub(super) fn set_clean_checkout(
        &mut self,
        id: WorkItemId,
        branch: &str,
        head_sha: CommitSha,
    ) -> Result<(), Box<dyn Error>> {
        self.inspector.inspections.insert(
            id,
            CheckoutInspection::Complete(ObservedCheckout::CleanOnExpectedBranch {
                branch: NonEmptyText::parse(branch)?,
                head_sha,
            }),
        );
        Ok(())
    }

    pub(super) fn set_dirty_checkout(
        &mut self,
        id: WorkItemId,
        branch: &str,
    ) -> Result<(), Box<dyn Error>> {
        self.inspector.inspections.insert(
            id,
            CheckoutInspection::Complete(ObservedCheckout::DirtyUnpublishedWork {
                branch: NonEmptyText::parse(branch)?,
            }),
        );
        Ok(())
    }

    pub(super) fn run_pass(
        &self,
        store: &StateStore,
        at: &str,
        herdr: &StaticHerdr,
        gh: &StaticAdapter,
        self_update: Option<(&SelfUpdateRunConfig, &dyn SelfUpdateRunner)>,
    ) -> Result<RunPassOutcome, Box<dyn Error>> {
        let runtime = GithubLifecycleRuntime {
            checkout_inspector: Some(&self.inspector),
            execution_port: Some(&self.port),
            completion_confirm_secs: 300,
            allow_external_effects: true,
            ..GithubLifecycleRuntime::default()
        };
        Ok(run_lifecycle_pass(
            store,
            ts(at)?,
            herdr,
            gh,
            &self.legacy_dispatcher,
            &runtime,
            &self.policy,
            self_update,
        ))
    }

    pub(super) fn issues_adapter(
        numbers: &[u64],
        at: &str,
    ) -> Result<StaticAdapter, Box<dyn Error>> {
        Ok(StaticAdapter::ok(github_issues_adapter(
            REPO,
            numbers,
            ts(at)?,
        )?))
    }

    pub(super) fn open_pr_adapter(
        head: &CommitSha,
        at: &str,
    ) -> Result<StaticAdapter, Box<dyn Error>> {
        Ok(StaticAdapter::ok(github_issues_with_open_pr_adapter(
            REPO,
            &[42, 43],
            42,
            101,
            head.as_str(),
            "OPEN",
            ts(at)?,
        )?))
    }

    pub(super) fn single_agent_herdr(
        terminal_id: &str,
        issue: u64,
        status: &str,
        completion_seq: Option<u64>,
    ) -> Result<StaticHerdr, Box<dyn Error>> {
        Ok(StaticHerdr::from_snapshot(herdr_with_single_agent(
            terminal_id,
            REPO,
            issue,
            status,
            completion_seq,
        )?))
    }

    pub(super) fn multi_agent_herdr(
        entries: &[(&str, u64, &str, Option<u64>)],
    ) -> Result<StaticHerdr, Box<dyn Error>> {
        Ok(StaticHerdr::from_snapshot(herdr_with_agents(
            REPO, entries,
        )?))
    }
}

pub(super) fn has_command(
    pilot: &GithubLifecyclePilotReport,
    issue: u64,
    expected: &WorkItemCommand,
) -> bool {
    let key = format!("{REPO}#{issue}");
    pilot
        .outcomes
        .iter()
        .any(|o| o.work_key == key && o.command.as_ref() == Some(expected))
}
