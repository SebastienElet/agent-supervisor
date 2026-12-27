use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{RepositoryId, Timestamp};

use crate::claims::elapsed_seconds;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    Unknown,
    StartUnverified,
    MissingPullRequest,
    FixBlocked,
    InfrastructureUnavailable,
    RegressionFailed,
}

impl Evidence {
    #[must_use]
    pub const fn component(self) -> &'static str {
        match self {
            Self::Unknown | Self::FixBlocked => "agent",
            Self::StartUnverified | Self::MissingPullRequest => "dispatch",
            Self::InfrastructureUnavailable => "infrastructure",
            Self::RegressionFailed => "project",
        }
    }

    #[must_use]
    pub const fn class(self) -> Classification {
        match self {
            Self::Unknown => Classification::Uncertain,
            Self::StartUnverified | Self::MissingPullRequest | Self::FixBlocked => {
                Classification::Harness
            }
            Self::InfrastructureUnavailable => Classification::Environment,
            Self::RegressionFailed => Classification::Project,
        }
    }

    #[must_use]
    pub const fn fact(self) -> &'static str {
        match self {
            Self::Unknown => "Blocked without a qualified observable fact",
            Self::FixBlocked => "An incident fix entered a blocked state",
            Self::StartUnverified => "Submitted workflow execution has no verified agent start",
            Self::MissingPullRequest => "Completed workflow execution has no expected pull request",
            Self::InfrastructureUnavailable => "Required infrastructure is unavailable",
            Self::RegressionFailed => "A regression test failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Classification {
    Project,
    Environment,
    Harness,
    Uncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    Ci,
    Dependency,
    Quota,
    Review,
}

#[derive(Debug, Clone)]
pub struct Observation {
    pub task: String,
    pub epoch: String,
    pub source: Option<RepositoryId>,
    pub step: String,
    pub harness_version: String,
    pub harness_build_id: Option<String>,
    pub attempts: u32,
    pub blocked: bool,
    pub wait: Option<Wait>,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Publication {
    Local,
    Arbitration,
    Suspended,
    Published,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub issue: u64,
    pub revision: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Incident {
    pub id: String,
    pub task: String,
    pub source: Option<RepositoryId>,
    pub step: String,
    pub harness_version: String,
    #[serde(default)]
    pub harness_build_id: Option<String>,
    pub attempts: u32,
    pub evidence: Evidence,
    pub filtered_errors: Vec<String>,
    pub fingerprint: String,
    pub first_seen: Timestamp,
    pub last_seen: Timestamp,
    pub blocked_seconds: u64,
    #[serde(default)]
    pub unobserved_gap_seconds: u64,
    #[serde(default)]
    pub unobserved_gaps: usize,
    pub resolved: bool,
    pub parent: Option<String>,
    pub publication: Publication,
    pub receipt: Option<Receipt>,
    pub target: Option<RepositoryId>,
    #[serde(default)]
    pub history: Vec<super::FixLead>,
}

impl Incident {
    #[must_use]
    pub fn elapsed_seconds(&self) -> u64 {
        elapsed_seconds(&self.first_seen, &self.last_seen).unwrap_or(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Create,
    Append,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub incident_id: String,
    pub action: Action,
    pub target: RepositoryId,
    pub issue: Option<u64>,
    pub marker: String,
    pub body: String,
    pub frequency: usize,
    pub attempts: u32,
    pub blocked_seconds: u64,
    pub result: Option<Receipt>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IncidentState {
    pub incidents: BTreeMap<String, Incident>,
    pub active: BTreeMap<String, String>,
    pub intents: BTreeMap<String, Intent>,
    pub fix_work: BTreeMap<String, String>,
    pub fixes: BTreeMap<String, super::ValidatedFix>,
    pub tasks_by_version: BTreeMap<String, std::collections::BTreeSet<String>>,
    pub tasks_by_build: BTreeMap<String, std::collections::BTreeSet<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationConfig {
    pub target: RepositoryId,
    pub allowed_sources: Vec<RepositoryId>,
}
