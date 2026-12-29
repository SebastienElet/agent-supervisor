use std::{collections::BTreeMap, path::PathBuf};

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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_agents: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_tasks: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_per_repo: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_starts_per_pass: Option<usize>,
}

impl CapOverrides {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.active_agents.is_none()
            && self.open_tasks.is_none()
            && self.active_per_repo.is_none()
            && self.new_starts_per_pass.is_none()
    }

    pub const fn apply(&self, caps: &mut CapacityCaps) {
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub when: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<Action>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_skill: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_skill_args: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_visits: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variables: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_variables: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub next: BTreeMap<String, String>,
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

    pub fn apply(&mut self, patch: &Self) {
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
            prompt_files,
            skills,
            entry_skill,
            entry_skill_args,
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewConfig {
    pub workflow: String,
    pub reviewer: String,
    pub checkout: PathBuf,
    pub agent_home: PathBuf,
    pub tests: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_grok_bot_usage_percent: Option<f64>,
}

impl BudgetConfig {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.max_grok_bot_usage_percent.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SelfUpdateConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkout: Option<PathBuf>,
}

impl Default for SelfUpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            checkout: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewYieldPolicy {
    #[default]
    Disabled,
    Defer,
    Withdraw,
}

impl ReviewYieldPolicy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Defer => "defer",
            Self::Withdraw => "withdraw",
        }
    }

    #[must_use]
    pub const fn is_disabled(self) -> bool {
        matches!(self, Self::Disabled)
    }

    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !self.is_disabled()
    }

    #[must_use]
    pub const fn allows_withdrawal(self) -> bool {
        matches!(self, Self::Withdraw)
    }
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
    #[serde(skip)]
    pub forge_account: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_destination_branches: Vec<agent_supervisor_domain::NonEmptyText>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ci_fix_only_own_pull_requests: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_ci_check_keys: Vec<agent_supervisor_domain::NonEmptyText>,
    #[serde(skip_serializing_if = "is_disabled_review_yield")]
    pub review_yield: ReviewYieldPolicy,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes field references"
)]
pub(crate) const fn is_disabled_review_yield(policy: &ReviewYieldPolicy) -> bool {
    policy.is_disabled()
}
