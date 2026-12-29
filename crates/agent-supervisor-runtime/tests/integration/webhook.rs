use crate::runtime_support::{
    adapter::{StaticAdapter as StubAdapter, github_adapter},
    codexbar::StubCodexbar,
    fixtures::{PrBuilder, ci_run as support_ci_run, comment},
    herdr::StaticHerdr,
    temp_root::TempRoot,
    ts,
    webhook_server::{LocalWebhookServer, PlannedHttpResponse, RecordedHttpRequest},
};
use crate::scheduling;
use scheduling::run_pass;
use std::{env, error::Error, net::TcpListener, num::NonZeroU64, process::Command, time::Duration};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun, CiStatus,
    Comment, ConsumptionUnit, ErrorCode, Forge, NonEmptyText, PartialError, PartialErrorScope,
    PullRequestNumber, RepositoryId, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_process::route::{Agent, Provider};
use agent_supervisor_runtime::run::{
    KIND_CI_FAILURE, KIND_PR_COMMENT, RunError, RunReport, RunStatus, WakeupBatch, WakeupDispatcher,
};
use agent_supervisor_runtime::webhook::{
    DEFAULT_SENT_ACK_TIMEOUT, EnvWebhookDispatcher, reconcile_unacknowledged_sent,
};
use agent_supervisor_store::clock::{Clock, ManualClock};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DecisionStatus, RunLockAcquisition, RunMode,
    StateStore,
};
use agent_supervisor_webhook::{
    CurlWebhookTransport, WEBHOOK_SCHEMA_VERSION, WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV,
    WebhookConfig, WebhookError, WebhookHttpResponse, WebhookPayload, WebhookRequest,
    WebhookSecret, WebhookTransport, WebhookUrl, WebhookWakeupDispatcher, parse_http_status_code,
};

fn temp_dir(label: &str) -> Result<TempRoot, Box<dyn Error>> {
    TempRoot::new("webhook", label)
}

fn ephemeral_test_key(label: &str) -> String {
    format!("unit-test-key-{label}-{}", std::process::id())
}

fn ci_run(
    id: &str,
    attempt: u32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    at: &Timestamp,
) -> Result<CiRun, Box<dyn Error>> {
    support_ci_run(id, "ci", attempt, status, conclusion, Some(at.clone()))
}

fn pr_snapshot(
    at: &Timestamp,
    ci_runs: Vec<CiRun>,
    comments: Vec<Comment>,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, Box<dyn Error>> {
    let mut pr = PrBuilder::open(42, 'a', at.clone()).title("PR #42 Confidential Title");
    for run in ci_runs {
        pr = pr.ci(run);
    }
    for item in comments {
        pr = pr.comment(item);
    }
    github_adapter(at, vec![pr.build()?], Vec::new(), partial_errors)
}

fn dispatcher_for_server(
    url: &str,
    secret: &str,
    timeout: Duration,
) -> Result<
    scheduling::PlannedDispatcher<Box<WebhookWakeupDispatcher<CurlWebhookTransport>>>,
    Box<dyn Error>,
> {
    let config = WebhookConfig::new(WebhookUrl::parse(url)?, WebhookSecret::parse(secret)?)
        .with_timeout(timeout)?;
    Ok(scheduling::PlannedDispatcher(Box::new(
        WebhookWakeupDispatcher::with_curl(config)?,
    )))
}

mod dispatch_meta;
mod http;
mod http_failures;
mod payload;
mod resend;
mod resend_obsolete;
use http::{assert_single_decision_status, run_pr_pass};
mod lifecycle;
mod retry_limits;
