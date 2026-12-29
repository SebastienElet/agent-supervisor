use std::{
    collections::BTreeMap,
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
};

use agent_supervisor_config::{SourceScope, WebhookDestinationConfig, WorkflowForge};
use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::plan::PlanPolicy;
use agent_supervisor_webhook::{
    WebhookConfig, WebhookError, WebhookHttpResponse, WebhookPayload, WebhookRequest,
    WebhookSecret, WebhookTransport, WebhookUrl, WebhookWakeupDispatcher,
};

#[derive(Debug, Clone)]
pub(crate) struct RecordedWebhookCall {
    pub url: String,
    pub secret: String,
    pub payload: WebhookPayload,
}

pub(crate) struct RecordingWebhookTransport {
    status: Arc<AtomicU16>,
    calls: Arc<Mutex<Vec<RecordedWebhookCall>>>,
}

impl RecordingWebhookTransport {
    pub(crate) fn new(
        status: Arc<AtomicU16>,
        calls: &Arc<Mutex<Vec<RecordedWebhookCall>>>,
    ) -> Self {
        Self {
            status,
            calls: Arc::clone(calls),
        }
    }
}

impl WebhookTransport for RecordingWebhookTransport {
    fn send(&self, request: &WebhookRequest) -> Result<WebhookHttpResponse, WebhookError> {
        let payload: WebhookPayload =
            serde_json::from_slice(&request.body).map_err(|err| WebhookError::Serialization {
                message: err.to_string(),
            })?;
        let secret = String::from_utf8_lossy(request.secret.as_bytes()).into_owned();
        if let Ok(mut guard) = self.calls.lock() {
            guard.push(RecordedWebhookCall {
                url: request.url.as_str().to_owned(),
                secret,
                payload,
            });
        }
        Ok(WebhookHttpResponse {
            status_code: self.status.load(Ordering::SeqCst),
        })
    }
}

pub(crate) fn recording_webhook_dispatcher(
    url: &str,
    secret: &str,
    status: Arc<AtomicU16>,
    calls: &Arc<Mutex<Vec<RecordedWebhookCall>>>,
) -> Result<WebhookWakeupDispatcher<RecordingWebhookTransport>, Box<dyn Error>> {
    Ok(WebhookWakeupDispatcher::new(
        WebhookConfig::new(WebhookUrl::parse(url)?, WebhookSecret::parse(secret)?),
        RecordingWebhookTransport::new(status, calls),
    ))
}

pub(crate) fn ok_status() -> Arc<AtomicU16> {
    Arc::new(AtomicU16::new(200))
}

pub(crate) fn env_dest(url_env: &str, secret_env: &str) -> WebhookDestinationConfig {
    WebhookDestinationConfig {
        url_env: Some(url_env.to_owned()),
        secret_env: Some(secret_env.to_owned()),
        ..WebhookDestinationConfig::default()
    }
}

pub(crate) fn github_scope(repo: &str) -> BTreeMap<WorkflowForge, SourceScope> {
    BTreeMap::from([(
        WorkflowForge::Github,
        SourceScope {
            repos: vec![repo.to_owned()],
            bots: Vec::new(),
            worktrees: Vec::new(),
        },
    )])
}

pub(crate) fn trusted_repos_policy(
    repos: &[&str],
    new_starts_per_pass: usize,
) -> Result<PlanPolicy, Box<dyn Error>> {
    let mut policy = PlanPolicy::default();
    policy.caps.new_starts_per_pass = new_starts_per_pass;
    for repo in repos {
        policy.repositories.insert(
            RepositoryId::parse(*repo)?,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("octocat".to_owned()),
                active_cap: None,
            },
        );
    }
    Ok(policy)
}
