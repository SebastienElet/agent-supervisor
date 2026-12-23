use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{ReportedTokenUsage, Timestamp};
use serde::{Deserialize, Serialize};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TaskClass {
    Bug,
    Feature,
    Refactor,
    Docs,
    CiFix,
    Review,
    IncidentFix,
    #[default]
    Unknown,
}

impl TaskClass {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bug => "bug",
            Self::Feature => "feature",
            Self::Refactor => "refactor",
            Self::Docs => "docs",
            Self::CiFix => "ci_fix",
            Self::Review => "review",
            Self::IncidentFix => "incident_fix",
            Self::Unknown => "unknown",
        }
    }

    #[must_use]
    pub fn classify(labels: &[String], is_incident_fix: bool, fallback: Option<Self>) -> Self {
        if is_incident_fix {
            return Self::IncidentFix;
        }
        let mut matched = BTreeSet::new();
        for label in labels {
            if let Some(class) = Self::from_label(label) {
                matched.insert(class);
            }
        }
        if matched.len() == 1
            && let Some(&only) = matched.iter().next()
        {
            return only;
        }
        if matched.len() > 1 {
            return Self::Unknown;
        }
        fallback.unwrap_or(Self::Unknown)
    }

    fn from_label(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        let trimmed = normalized
            .strip_prefix("type:")
            .or_else(|| normalized.strip_prefix("task:"))
            .or_else(|| normalized.strip_prefix("kind:"))
            .unwrap_or(&normalized);
        match trimmed {
            "bug" | "defect" | "fix" | "regression" => Some(Self::Bug),
            "feature" | "feat" | "enhancement" => Some(Self::Feature),
            "refactor" | "refactoring" | "cleanup" | "tech-debt" | "chore" => Some(Self::Refactor),
            "docs" | "doc" | "documentation" => Some(Self::Docs),
            "incident" | "incident_fix" | "incident-fix" => Some(Self::IncidentFix),
            _ => None,
        }
    }
}

impl std::fmt::Display for TaskClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskOutcome {
    #[default]
    Pending,
    Merged,
    Abandoned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirstCiOutcome {
    Passed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanInterventionKind {
    ManualReview,
    PermissionWait,
    WorkflowHumanStep,
    AwaitingHumanDecision,
    IncidentArbitration,
    OperatorControl,
}

impl HumanInterventionKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ManualReview => "manual_review",
            Self::PermissionWait => "permission_wait",
            Self::WorkflowHumanStep => "workflow_human_step",
            Self::AwaitingHumanDecision => "awaiting_human_decision",
            Self::IncidentArbitration => "incident_arbitration",
            Self::OperatorControl => "operator_control",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    #[default]
    Running,
    Succeeded,
    Failed,
    Abandoned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptRecord {
    pub attempt_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    pub step: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_pool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub started_at: Timestamp,
    pub last_seen_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
    #[serde(default)]
    pub elapsed_seconds: u64,
    #[serde(default)]
    pub is_retry: bool,
    pub outcome: AttemptOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<ReportedTokenUsage>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub seen_usage_event_ids: BTreeSet<String>,
}

impl AttemptRecord {
    #[must_use]
    pub fn workflow_step_key(&self) -> String {
        match &self.workflow {
            Some(workflow) if !workflow.trim().is_empty() => format!("{workflow}/{}", self.step),
            _ => self.step.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileAttribution {
    Single(String),
    Mixed { combination: String },
    Unattributed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskRecord {
    pub task_id: String,
    #[serde(default)]
    pub task_class: TaskClass,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub linked_prs: BTreeSet<String>,
    pub first_observed_at: Timestamp,
    pub last_observed_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_at: Option<Timestamp>,
    #[serde(default)]
    pub outcome: TaskOutcome,
    #[serde(default)]
    pub manual_review: bool,
    #[serde(default)]
    pub automated_merge: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_ci_head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_ci_outcome: Option<FirstCiOutcome>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub human_interventions: BTreeMap<String, HumanInterventionKind>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attempts: BTreeMap<String, AttemptRecord>,
    #[serde(default)]
    pub attempts_truncated: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub versions: BTreeSet<String>,
}

impl TaskRecord {
    #[must_use]
    pub fn profile_attribution(&self) -> ProfileAttribution {
        let mut profiles = BTreeSet::new();
        let mut has_unattributed = false;
        for attempt in self.attempts.values() {
            match &attempt.profile_name {
                Some(name) if !name.trim().is_empty() => {
                    profiles.insert(name.clone());
                }
                _ => {
                    has_unattributed = true;
                }
            }
        }
        match (profiles.len(), has_unattributed) {
            (0, _) => ProfileAttribution::Unattributed,
            (1, false) => profiles
                .into_iter()
                .next()
                .map_or(ProfileAttribution::Unattributed, ProfileAttribution::Single),
            _ => {
                let mut parts: Vec<String> = profiles.into_iter().collect();
                if has_unattributed {
                    parts.push("unknown".to_owned());
                }
                ProfileAttribution::Mixed {
                    combination: parts.join("+"),
                }
            }
        }
    }

    #[must_use]
    pub fn single_version(&self) -> Option<&str> {
        if self.versions.len() == 1 {
            self.versions.iter().next().map(String::as_str)
        } else {
            None
        }
    }

    #[must_use]
    pub fn has_mixed_versions(&self) -> bool {
        self.versions.len() > 1
    }

    #[must_use]
    pub fn is_autonomous_merge(&self) -> bool {
        self.outcome == TaskOutcome::Merged
            && !self.attempts.is_empty()
            && !self.manual_review
            && self.human_interventions.is_empty()
            && self.task_class != TaskClass::IncidentFix
    }

    #[must_use]
    pub const fn is_manual_review_merge(&self) -> bool {
        matches!(self.outcome, TaskOutcome::Merged) && self.manual_review
    }

    #[must_use]
    pub fn retry_count(&self) -> usize {
        self.attempts
            .values()
            .filter(|attempt| attempt.is_retry)
            .count()
    }

    #[must_use]
    pub fn elapsed_seconds(&self) -> u64 {
        let end = self.terminal_at.as_ref().unwrap_or(&self.last_observed_at);
        agent_supervisor_domain::elapsed_seconds(&self.first_observed_at, end).unwrap_or(0)
    }
}

#[derive(Debug, Clone, Default)]
pub struct AttemptObservation {
    pub attempt_id: String,
    pub workflow: Option<String>,
    pub step: String,
    pub profile_name: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub provider_pool: Option<String>,
    pub version: Option<String>,
    pub is_retry: bool,
    pub outcome: AttemptOutcome,
    pub usage_events: Vec<(String, ReportedTokenUsage)>,
}

#[derive(Debug, Clone, Default)]
pub struct TaskObservation {
    pub task_id: String,
    pub task_class: Option<TaskClass>,
    pub linked_prs: Vec<String>,
    pub version: Option<String>,
    pub outcome: Option<TaskOutcome>,
    pub manual_review: bool,
    pub automated_merge: bool,
    pub first_ci_head_sha: Option<String>,
    pub first_ci_outcome: Option<FirstCiOutcome>,
    pub human_interventions: Vec<(String, HumanInterventionKind)>,
    pub attempts: Vec<AttemptObservation>,
    pub active_in_pass: bool,
}
