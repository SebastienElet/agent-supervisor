use std::collections::BTreeMap;

use agent_supervisor_domain::Timestamp;
use serde::{Deserialize, Serialize};

use super::model::{HumanInterventionKind, TaskClass};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationWindow {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<Timestamp>,
    pub window_secs: u64,
    pub observed_span_secs: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleSizeSummary {
    pub total_tasks: usize,
    pub resolved_tasks: usize,
    pub pending_tasks: usize,
    pub merged_tasks: usize,
    pub abandoned_tasks: usize,
    pub total_attempts: usize,
    pub single_profile_tasks: usize,
    pub mixed_profile_tasks: usize,
    pub unattributed_tasks: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingWorkSummary {
    pub count: usize,
    pub by_task_class: BTreeMap<TaskClass, usize>,
    pub by_profile: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingCoverageSummary {
    pub tasks_without_profile: usize,
    pub tasks_without_version: usize,
    pub tasks_with_mixed_version: usize,
    pub tasks_without_task_class: usize,
    pub tasks_without_ci_observation: usize,
    pub tasks_without_token_usage: usize,
    pub tasks_with_partial_token_usage: usize,
    pub attempts_without_token_usage: usize,
    pub tasks_with_truncated_attempts: usize,
    pub partial_read_passes: u64,
    pub evicted_tasks: u64,
    pub notes: Vec<String>,
}

impl MissingCoverageSummary {
    #[must_use]
    pub const fn gap_count(&self) -> usize {
        self.tasks_without_profile
            .saturating_add(self.tasks_without_version)
            .saturating_add(self.tasks_with_mixed_version)
            .saturating_add(self.tasks_without_task_class)
            .saturating_add(self.tasks_without_ci_observation)
            .saturating_add(self.tasks_without_token_usage)
            .saturating_add(self.tasks_with_partial_token_usage)
            .saturating_add(self.tasks_with_truncated_attempts)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DenominatorDocumentation {
    pub autonomous_merge_rate: String,
    pub merge_rate: String,
    pub first_ci_pass_rate: String,
    pub retry_task_rate: String,
    pub human_intervention_rate: String,
    pub token_usage: String,
}

impl Default for DenominatorDocumentation {
    fn default() -> Self {
        Self {
            autonomous_merge_rate: "autonomous_merged_tasks / resolved_tasks (merged + abandoned; pending tasks excluded; null when resolved_tasks == 0)".to_owned(),
            merge_rate: "merged_tasks / resolved_tasks (merged + abandoned; pending tasks excluded; null when resolved_tasks == 0)".to_owned(),
            first_ci_pass_rate: "first_ci_passed_tasks / first_ci_observed_tasks (tasks with a completed first CI outcome; null when 0)".to_owned(),
            retry_task_rate: "tasks_with_retries / sample_size (all observed tasks in bucket; null when sample_size == 0)".to_owned(),
            human_intervention_rate: "tasks_with_human_intervention / sample_size (all observed tasks in bucket; null when sample_size == 0)".to_owned(),
            token_usage: "totals and means computed strictly over reported attempts/tasks; unknown token usage stays unknown/null and is never treated as zero".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenUsageStatus {
    Reported,
    Partial,
    #[default]
    Unknown,
}

impl TokenUsageStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reported => "reported",
            Self::Partial => "partial",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenUsageSummary {
    pub status: TokenUsageStatus,
    pub reported_tasks: usize,
    pub partial_tasks: usize,
    pub unknown_tasks: usize,
    pub reported_attempts: usize,
    pub unknown_attempts: usize,
    pub total_input_tokens: Option<u64>,
    pub total_output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub mean_tokens_per_reported_attempt: Option<f64>,
    pub mean_tokens_per_fully_reported_task: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ElapsedSummary {
    pub observed_count: usize,
    pub total_seconds: u64,
    pub mean_seconds: Option<f64>,
    pub median_seconds: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AttemptSummary {
    pub total_attempts: usize,
    pub retry_attempts: usize,
    pub succeeded_attempts: usize,
    pub failed_attempts: usize,
    pub running_attempts: usize,
    pub abandoned_attempts: usize,
    pub elapsed_seconds: ElapsedSummary,
    pub token_usage: TokenUsageSummary,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskOutcomeAggregate {
    pub sample_size: usize,
    pub resolved_tasks: usize,
    pub pending_tasks: usize,
    pub merged_tasks: usize,
    pub autonomous_merged_tasks: usize,
    pub manual_review_merged_tasks: usize,
    pub abandoned_tasks: usize,
    pub autonomous_merge_rate: Option<f64>,
    pub merge_rate: Option<f64>,
    pub first_ci_observed_tasks: usize,
    pub first_ci_passed_tasks: usize,
    pub first_ci_pass_rate: Option<f64>,
    pub tasks_with_retries: usize,
    pub retry_task_rate: Option<f64>,
    pub total_retries: usize,
    pub tasks_with_human_intervention: usize,
    pub human_intervention_rate: Option<f64>,
    pub total_human_interventions: usize,
    pub human_interventions_by_kind: BTreeMap<HumanInterventionKind, usize>,
    pub elapsed_seconds: ElapsedSummary,
    pub token_usage: TokenUsageSummary,
    pub attempts: AttemptSummary,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MixedProfileAggregates {
    pub overall: TaskOutcomeAggregate,
    pub by_combination: BTreeMap<String, TaskOutcomeAggregate>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepAttemptAggregate {
    pub workflow_step: String,
    pub distinct_tasks: usize,
    pub summary: AttemptSummary,
    pub by_profile: BTreeMap<String, AttemptSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparableWorkload {
    pub task_class: TaskClass,
    pub version: String,
    pub pending_tasks: usize,
    pub profiles: BTreeMap<String, TaskOutcomeAggregate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mixed_profiles: Option<TaskOutcomeAggregate>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutonomousOutcomeMetrics {
    pub enabled: bool,
    pub observation_window: ObservationWindow,
    pub sample_size: SampleSizeSummary,
    pub pending_work: PendingWorkSummary,
    pub missing_coverage: MissingCoverageSummary,
    pub denominators: DenominatorDocumentation,
    pub overall: TaskOutcomeAggregate,
    pub by_profile: BTreeMap<String, TaskOutcomeAggregate>,
    pub mixed_profiles: MixedProfileAggregates,
    pub by_version: BTreeMap<String, TaskOutcomeAggregate>,
    pub by_task_class: BTreeMap<TaskClass, TaskOutcomeAggregate>,
    pub by_workflow_step: BTreeMap<String, StepAttemptAggregate>,
    pub comparable_workloads: Vec<ComparableWorkload>,
    pub comparison_guidance: String,
}
