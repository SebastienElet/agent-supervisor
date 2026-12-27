use std::{collections::BTreeMap, num::NonZeroU32, path::PathBuf};

use agent_supervisor_domain::{NonEmptyText, RepositoryId};
use agent_supervisor_planning::{CapacityCaps, RepositoryPolicy, StepScores, wakeup::WakeupPolicy};
use agent_supervisor_store::{
    incidents::PublicationConfig, loop_detection::LoopDetectionConfig,
    outcome_metrics::OutcomeMetricsConfig, session_events::SessionEventConfig,
};
use serde::{Deserialize, Serialize};

use super::{
    BudgetConfig, CapOverrides, DecisionRetryPolicy, Permission, Profile, ProviderPoolPolicy,
    ReviewConfig, SelfUpdateConfig, Step, WebhookDestinationConfig, Workflow, WorkflowForge,
    WorktreeOverlapConfig, model::Settings,
};

pub const DEFAULT_COMPLETION_CONFIRM_SECS: u32 = 300;

fn default_completion_confirm_secs() -> NonZeroU32 {
    NonZeroU32::new(DEFAULT_COMPLETION_CONFIRM_SECS).unwrap_or(NonZeroU32::MIN)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DispatchSettings {
    #[serde(default = "default_completion_confirm_secs")]
    pub completion_confirm_secs: NonZeroU32,
}

impl Default for DispatchSettings {
    fn default() -> Self {
        Self {
            completion_confirm_secs: default_completion_confirm_secs(),
        }
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes field references"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BitbucketSettings {
    #[serde(skip_serializing_if = "is_false")]
    pub discover: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bkt_context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll_interval_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests_per_hour: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_requests_per_pass: Option<u64>,
}

impl BitbucketSettings {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.discover
            && self.bkt_context.is_none()
            && self.poll_interval_secs.is_none()
            && self.requests_per_hour.is_none()
            && self.max_requests_per_pass.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinearSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee_id: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub discover: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub teams: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub team_targets: BTreeMap<String, RepositoryId>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_tickets: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_labels: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub targets: BTreeMap<String, Vec<RepositoryId>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DefaultSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflows: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, BTreeMap<String, Step>>,
}

impl DefaultSettings {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.workflows.is_none() && self.steps.is_empty()
    }

    pub(crate) fn as_settings(&self) -> Settings {
        Settings {
            workflows: self.workflows.clone(),
            steps: self.steps.clone(),
            ..Settings::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct OwnerOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflows: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "CapOverrides::is_empty")]
    pub caps: CapOverrides,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, BTreeMap<String, Step>>,
}

impl OwnerOverride {
    pub(crate) fn as_settings(&self) -> Settings {
        Settings {
            workflows: self.workflows.clone(),
            caps: self.caps.clone(),
            steps: self.steps.clone(),
            ..Settings::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BotOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflows: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<Permission>>,
    #[serde(default, skip_serializing_if = "CapOverrides::is_empty")]
    pub caps: CapOverrides,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, BTreeMap<String, Step>>,
}

impl BotOverride {
    pub(crate) fn as_settings(&self) -> Settings {
        Settings {
            workflows: self.workflows.clone(),
            permissions: self.permissions.clone(),
            caps: self.caps.clone(),
            review: self.review.clone(),
            steps: self.steps.clone(),
        }
    }
}

const fn default_true() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes field references"
)]
const fn is_true(value: &bool) -> bool {
    *value
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes field references"
)]
const fn is_observe_policy(policy: &RepositoryPolicy) -> bool {
    matches!(policy, RepositoryPolicy::Observe)
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryConfig {
    pub forge: WorkflowForge,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub collect: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "is_observe_policy")]
    pub policy: RepositoryPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_destination_branches: Vec<NonEmptyText>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ci_fix_only_own_pull_requests: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_ci_check_keys: Vec<NonEmptyText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflows: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "CapOverrides::is_empty")]
    pub caps: CapOverrides,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, BTreeMap<String, Step>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bots: BTreeMap<String, BotOverride>,
}

impl RepositoryConfig {
    pub(crate) fn as_settings(&self) -> Settings {
        Settings {
            workflows: self.workflows.clone(),
            caps: self.caps.clone(),
            steps: self.steps.clone(),
            ..Settings::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContextDefinition {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bots: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worktrees: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflows: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "CapOverrides::is_empty")]
    pub caps: CapOverrides,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, BTreeMap<String, Step>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owners: BTreeMap<String, OwnerOverride>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub repositories: BTreeMap<String, RepositoryConfig>,
}

impl ContextDefinition {
    pub(crate) fn as_settings(&self) -> Settings {
        Settings {
            workflows: self.workflows.clone(),
            caps: self.caps.clone(),
            steps: self.steps.clone(),
            ..Settings::default()
        }
    }

    pub(crate) fn declared_bots_for(&self, repo: &RepositoryConfig) -> Vec<String> {
        let mut set = std::collections::BTreeSet::new();
        if let Some(bot) = &self.bot {
            set.insert(bot.clone());
        }
        for bot in &self.bots {
            set.insert(bot.clone());
        }
        if let Some(bot) = &repo.bot {
            set.insert(bot.clone());
        }
        for bot in repo.bots.keys() {
            set.insert(bot.clone());
        }
        set.into_iter().collect()
    }
}

fn is_default_wakeup(wakeup: &WakeupPolicy) -> bool {
    *wakeup == WakeupPolicy::default()
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes field references"
)]
fn is_default_webhook_retry(retry: &DecisionRetryPolicy) -> bool {
    *retry == DecisionRetryPolicy::default()
}

fn is_default_step_scores(scores: &StepScores) -> bool {
    *scores == StepScores::default()
}

fn is_default_session_events(config: &SessionEventConfig) -> bool {
    *config == SessionEventConfig::default()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigDocument {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prohibited: Vec<Permission>,
    #[serde(default, skip_serializing_if = "CapOverrides::is_empty")]
    pub caps: CapOverrides,
    #[serde(default, skip_serializing_if = "BudgetConfig::is_empty")]
    pub budget: BudgetConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_update: Option<SelfUpdateConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<DispatchSettings>,
    #[serde(default, skip_serializing_if = "is_default_wakeup")]
    pub wakeup: WakeupPolicy,
    #[serde(default, skip_serializing_if = "is_default_webhook_retry")]
    pub webhook_retry: DecisionRetryPolicy,
    #[serde(default, skip_serializing_if = "is_default_step_scores")]
    pub step_scores: StepScores,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitbucket: Option<BitbucketSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linear: Option<LinearSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook: Option<WebhookDestinationConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub webhooks: BTreeMap<String, WebhookDestinationConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, Profile>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_pools: BTreeMap<String, ProviderPoolPolicy>,
    #[serde(default, skip_serializing_if = "DefaultSettings::is_empty")]
    pub defaults: DefaultSettings,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workflows: BTreeMap<String, Workflow>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub contexts: BTreeMap<String, ContextDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incidents: Option<PublicationConfig>,
    #[serde(default, skip_serializing_if = "is_default_session_events")]
    pub session_events: SessionEventConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_overlaps: Option<WorktreeOverlapConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_detection: Option<LoopDetectionConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_metrics: Option<OutcomeMetricsConfig>,
}

impl ConfigDocument {
    #[must_use]
    pub fn effective_caps(&self) -> CapacityCaps {
        let mut caps = CapacityCaps::default();
        self.caps.apply(&mut caps);
        caps
    }
}

impl Default for ConfigDocument {
    fn default() -> Self {
        Self {
            version: 1,
            skills: Vec::new(),
            prohibited: Vec::new(),
            caps: CapOverrides::default(),
            budget: BudgetConfig::default(),
            self_update: None,
            dispatch: None,
            wakeup: WakeupPolicy::default(),
            webhook_retry: DecisionRetryPolicy::default(),
            step_scores: StepScores::default(),
            bitbucket: None,
            linear: None,
            webhook: None,
            webhooks: BTreeMap::new(),
            profiles: BTreeMap::new(),
            provider_pools: BTreeMap::new(),
            defaults: DefaultSettings::default(),
            workflows: BTreeMap::new(),
            contexts: BTreeMap::new(),
            incidents: None,
            session_events: SessionEventConfig::default(),
            worktree_overlaps: None,
            loop_detection: None,
            outcome_metrics: None,
        }
    }
}
