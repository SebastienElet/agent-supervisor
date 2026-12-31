use std::{env, path::PathBuf};

pub use agent_supervisor_config::WorkflowForge;
pub use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_store::store::default_state_root;
use serde::{Deserialize, Serialize};

use crate::doctor::DoctorReport;

pub const DEFAULT_CONTEXT_NAME: &str = "default";

#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI setup request captures independent user flags"
)]
pub struct SetupRequest {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub context: String,
    pub policy: RepositoryPolicy,
    pub user: Option<String>,
    pub github_repos: Vec<String>,
    pub bitbucket_repos: Vec<String>,
    pub bitbucket_discover: bool,
    pub bkt_context: Option<String>,
    pub linear_team: Option<String>,
    pub linear_workspace: Option<String>,
    pub linear_assignee_id: Option<String>,
    pub linear_discover: bool,
    pub checkout: Option<PathBuf>,
    pub force: bool,
    pub dry_run: bool,
    pub install_service: bool,
    pub service_dir: Option<PathBuf>,
    pub run_doctor: bool,
}

impl SetupRequest {
    #[must_use]
    pub fn new(config_dir: PathBuf, state_dir: PathBuf) -> Self {
        Self {
            config_dir,
            state_dir,
            context: DEFAULT_CONTEXT_NAME.to_owned(),
            policy: RepositoryPolicy::Observe,
            user: None,
            github_repos: Vec::new(),
            bitbucket_repos: Vec::new(),
            bitbucket_discover: false,
            bkt_context: None,
            linear_team: None,
            linear_workspace: None,
            linear_assignee_id: None,
            linear_discover: false,
            checkout: None,
            force: false,
            dry_run: false,
            install_service: false,
            service_dir: None,
            run_doctor: true,
        }
    }

    #[must_use]
    pub const fn has_explicit_sources(&self) -> bool {
        !self.github_repos.is_empty()
            || !self.bitbucket_repos.is_empty()
            || self.bitbucket_discover
            || self.linear_team.is_some()
            || self.linear_discover
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedCheckout {
    pub forge: WorkflowForge,
    pub repo: String,
    pub root: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedEnvironment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_user: Option<String>,
    pub bitbucket_authenticated: bool,
    pub linear_authenticated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd_checkout: Option<DetectedCheckout>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_dirs: Vec<PathBuf>,
    pub binary_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceTarget {
    Launchd,
    Systemd,
}

impl ServiceTarget {
    #[must_use]
    pub const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::Launchd
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self::Systemd
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetupDefaults {
    pub config_dir: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub service_dir: Option<PathBuf>,
}

impl SetupDefaults {
    #[must_use]
    pub fn from_env(target: ServiceTarget) -> Self {
        let config_dir = env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| PathBuf::from(home).join(".config").join("agent-supervisor"));
        let state_dir = default_state_root().ok();
        let service_dir = super::service::default_service_dir(target);
        Self {
            config_dir,
            state_dir,
            service_dir,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupActionKind {
    CreateDirectory,
    WriteConfig,
    WriteServiceUnit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupActionStatus {
    Planned,
    Created,
    Written,
    Preserved,
    WouldWrite,
    WouldPreserve,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupAction {
    pub kind: SetupActionKind,
    pub path: PathBuf,
    pub status: SetupActionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedServiceFile {
    pub path: PathBuf,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServicePlan {
    pub target: ServiceTarget,
    pub files: Vec<RenderedServiceFile>,
    pub activation_command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupPlan {
    pub config_dir: PathBuf,
    pub config_path: PathBuf,
    pub state_dir: PathBuf,
    pub config_toml: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<ServicePlan>,
    pub actions: Vec<SetupAction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupOutcome {
    pub dry_run: bool,
    pub config_dir: PathBuf,
    pub config_path: PathBuf,
    pub state_dir: PathBuf,
    pub config_toml: String,
    pub actions: Vec<SetupAction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_files: Vec<RenderedServiceFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doctor: Option<DoctorReport>,
}
