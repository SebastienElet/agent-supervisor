use agent_supervisor_domain::{RepositoryId, Timestamp, lifecycle::WorkItemCommand};
use serde::{Deserialize, Serialize};

const MAX_RECORDED_DIVERGENCES: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShadowAction {
    Launch,
    Cleanup,
    Escalate,
    Suspend,
    NoOp,
}

impl ShadowAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Cleanup => "cleanup",
            Self::Escalate => "escalate",
            Self::Suspend => "suspend",
            Self::NoOp => "no_op",
        }
    }

    #[must_use]
    pub const fn has_external_effect(self) -> bool {
        matches!(self, Self::Launch | Self::Cleanup)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShadowDivergenceSeverity {
    Critical,
    Advisory,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowItemComparison {
    pub work_item_id: String,
    pub work_key: String,
    pub repository: RepositoryId,
    pub legacy_action: ShadowAction,
    pub legacy_detail: String,
    pub unified_action: ShadowAction,
    pub unified_command: WorkItemCommand,
    pub diverged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowDivergence {
    pub work_item_id: String,
    pub work_key: String,
    pub repository: RepositoryId,
    pub severity: ShadowDivergenceSeverity,
    pub legacy_action: ShadowAction,
    pub legacy_detail: String,
    pub unified_action: ShadowAction,
    pub unified_command: WorkItemCommand,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GithubLifecycleShadowReport {
    pub repositories: Vec<RepositoryId>,
    pub evaluated_items: usize,
    pub matching_items: usize,
    pub divergence_count: usize,
    pub critical_divergence_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ShadowItemComparison>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub divergences: Vec<ShadowDivergence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedShadowDivergence {
    pub at: Timestamp,
    pub divergence: ShadowDivergence,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GithubLifecycleShadowHistory {
    pub total_passes: u64,
    pub total_items_evaluated: u64,
    pub total_matching_items: u64,
    pub total_divergences: u64,
    pub total_critical_divergences: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pass_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pass: Option<GithubLifecycleShadowReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_divergences: Vec<RecordedShadowDivergence>,
}

impl GithubLifecycleShadowHistory {
    pub(in crate::lifecycle) fn record_pass(
        &mut self,
        at: &Timestamp,
        report: &GithubLifecycleShadowReport,
    ) {
        self.total_passes = self.total_passes.saturating_add(1);
        self.total_items_evaluated = self
            .total_items_evaluated
            .saturating_add(report.evaluated_items as u64);
        self.total_matching_items = self
            .total_matching_items
            .saturating_add(report.matching_items as u64);
        self.total_divergences = self
            .total_divergences
            .saturating_add(report.divergence_count as u64);
        self.total_critical_divergences = self
            .total_critical_divergences
            .saturating_add(report.critical_divergence_count as u64);
        self.last_pass_at = Some(at.clone());
        self.last_pass = Some(report.clone());
        for divergence in &report.divergences {
            self.recent_divergences.push(RecordedShadowDivergence {
                at: at.clone(),
                divergence: divergence.clone(),
            });
        }
        if self.recent_divergences.len() > MAX_RECORDED_DIVERGENCES {
            let overflow = self.recent_divergences.len() - MAX_RECORDED_DIVERGENCES;
            self.recent_divergences.drain(..overflow);
        }
    }
}
