use std::collections::BTreeMap;

use agent_supervisor_planning::CapacityCaps;
use serde::{Deserialize, Serialize};

pub use agent_supervisor_domain::{Permission, ProviderPoolPolicy, ProviderPoolQuota};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowForge {
    Github,
    Bitbucket,
}

impl From<WorkflowForge> for agent_supervisor_domain::Forge {
    fn from(value: WorkflowForge) -> Self {
        match value {
            WorkflowForge::Github => Self::Github,
            WorkflowForge::Bitbucket => Self::Bitbucket,
        }
    }
}

impl TryFrom<agent_supervisor_domain::Forge> for WorkflowForge {
    type Error = super::ConfigError;

    fn try_from(value: agent_supervisor_domain::Forge) -> Result<Self, Self::Error> {
        match value {
            agent_supervisor_domain::Forge::Github => Ok(Self::Github),
            agent_supervisor_domain::Forge::Bitbucket => Ok(Self::Bitbucket),
            agent_supervisor_domain::Forge::Gitlab => {
                super::fail("unsupported workflow forge \"gitlab\"")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Agent,
    Wait,
    Human,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CapOverrides {
    pub active_agents: Option<usize>,
    pub open_tasks: Option<usize>,
    pub active_per_repo: Option<usize>,
    pub new_starts_per_pass: Option<usize>,
}

impl CapOverrides {
    pub(super) const fn apply(&self, caps: &mut CapacityCaps) {
        if let Some(value) = self.active_agents {
            caps.active_agents = value;
        }
        if let Some(value) = self.open_tasks {
            caps.open_tasks = value;
        }
        if let Some(value) = self.active_per_repo {
            caps.active_per_repo = value;
        }
        if let Some(value) = self.new_starts_per_pass {
            caps.new_starts_per_pass = value;
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Step {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<String>>,
    pub on: Option<Vec<String>>,
    pub when: Option<Vec<String>>,
    pub priority: Option<i64>,
    pub action: Option<Action>,
    pub prompt: Option<String>,
    pub skills: Option<Vec<String>>,
    pub next: BTreeMap<String, String>,
    pub max_visits: Option<u32>,
    pub variables: Option<Vec<String>>,
    pub required_variables: Option<Vec<String>>,
}

impl Step {
    #[must_use]
    pub const fn profile_names(&self) -> &[String] {
        match (&self.profiles, &self.profile) {
            (Some(profiles), _) => profiles.as_slice(),
            (None, Some(profile)) => std::slice::from_ref(profile),
            (None, None) => &[],
        }
    }

    pub(super) fn apply(&mut self, patch: &Self) {
        if patch.profile.is_some() {
            self.profile.clone_from(&patch.profile);
            self.profiles = None;
        } else if patch.profiles.is_some() {
            self.profiles.clone_from(&patch.profiles);
            self.profile = None;
        }
        macro_rules! replace {
            ($($field:ident),+) => { $(
                if patch.$field.is_some() {
                    self.$field.clone_from(&patch.$field);
                }
            )+ };
        }
        replace!(
            on,
            when,
            priority,
            action,
            prompt,
            skills,
            max_visits,
            variables,
            required_variables
        );
        self.next.extend(patch.next.clone());
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Workflow {
    pub steps: BTreeMap<String, Step>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub caps: CapOverrides,
    pub workflows: Option<Vec<String>>,
    pub permissions: Option<Vec<Permission>>,
    pub review: Option<ReviewConfig>,
    pub steps: BTreeMap<String, BTreeMap<String, Step>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewConfig {
    pub workflow: String,
    pub reviewer: String,
    pub checkout: std::path::PathBuf,
    pub agent_home: std::path::PathBuf,
    pub tests: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_grok_bot_usage_percent: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SelfUpdateConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkout: Option<std::path::PathBuf>,
}

impl Default for SelfUpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            checkout: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Global {
    pub caps: CapOverrides,
    pub budget: BudgetConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_update: Option<SelfUpdateConfig>,
    pub prohibited: Vec<Permission>,
    pub defaults: Settings,
}

impl Global {
    pub(super) fn effective_caps(&self) -> CapacityCaps {
        let mut caps = CapacityCaps::default();
        self.caps.apply(&mut caps);
        caps
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub context: String,
    pub forge: WorkflowForge,
    pub repo: String,
    pub bot: Option<String>,
    #[serde(default)]
    pub config: Settings,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub version: u32,
    #[serde(default)]
    pub global: Global,
    #[serde(default)]
    pub skills: Vec<String>,
    pub workflows: BTreeMap<String, Workflow>,
    #[serde(default)]
    pub profiles: BTreeMap<String, super::Profile>,
    #[serde(default)]
    pub provider_pools: BTreeMap<String, ProviderPoolPolicy>,
    #[serde(default)]
    pub webhooks: BTreeMap<String, super::WebhookDestinationConfig>,
    #[serde(default)]
    pub contexts: BTreeMap<String, super::ContextConfig>,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedWorkflowConfig {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, super::Profile>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_pools: BTreeMap<String, ProviderPoolPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook: Option<String>,
    pub caps: CapacityCaps,
    pub workflows: BTreeMap<String, Workflow>,
    pub permissions: Vec<Permission>,
    pub review: Option<ReviewConfig>,
}
