mod bitbucket_reviews;
mod bitbucket_workflow;
mod commands;
mod discovery;
mod finished_pr;
mod finished_without_pr_recovery;
mod fixtures;
mod linear_dispatch;
mod poll_interval_verification;
mod post_merge_validation;
mod snapshots;
mod step_log_resilience;
mod transports;
mod verification_errors;

pub(crate) use std::{cell::Cell, error::Error, fs, rc::Rc};

pub(crate) use agent_supervisor_collect::{
    bitbucket::{BitbucketConfig, BktTransport, digest_bitbucket},
    linear::LinearConfig,
    polling::POLL_INTERVAL_CODE,
};
pub(crate) use agent_supervisor_domain::{
    AdapterId, AdapterResult, ApiConsumption, ErrorCode, Forge, NonEmptyText, PartialError,
    PartialErrorScope, PullRequestKey, PullRequestNumber, RepositoryId, Timestamp,
};
pub(crate) use agent_supervisor_planning::Reason;
pub(crate) use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot};
pub(crate) use agent_supervisor_runtime::run::{
    AdapterSource, BitbucketAdapterSource, DisabledWakeupDispatcher, HerdrSource, RunError,
    RunPolicies, WakeupDispatcher, dispatch::WorkflowDispatcher, preview_pass,
    run_pass_with_planning,
};
pub(crate) use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, RunMode, StateStore,
};
pub(crate) use serde_json::{Value, json};

use crate::dispatch::dispatch_support::{
    TestResult,
    harness::{EmptyHerdr, Quota},
    ts,
};
use commands::DispatchFixtureCommands;
use fixtures::{
    acquire_lock, bb_adapter_from, bitbucket_pass, linear_pass, load_sources, review_pr_fixture,
    temp_dir, write_bitbucket_linear_config,
};
use snapshots::{
    bitbucket_responses_json, bitbucket_review_snapshot, bitbucket_snapshot, linear_error_result,
    linear_response_body_with_comments, linear_snapshot,
};
use transports::{CountingHerdr, CountingLinearTransport, SequenceLinearAdapter, StubBktTransport};

const REPO: &str = "acme-corp/service";
const FULL_SHA: &str = "a1b2c3d4e5f60123456789abcdef0123456789ab";
const SHORT_SHA: &str = "a1b2c3d4e5f6";
const PIPELINE_UUID: &str = "{11111111-2222-3333-4444-555555555555}";
const STEP_UUID: &str = "{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}";

struct StaticAdapter {
    id: AdapterId,
    result: AdapterResult,
}

impl AdapterSource for StaticAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.id
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.result.clone())
    }
}
