mod bridge;
mod execute;
mod live_ports;
mod observe;
mod pilot;
mod ports;
mod shadow;

pub use bridge::{
    GithubLifecyclePassOutcome, lifecycle_capacity_workloads, run_github_lifecycle_pass,
    sync_github_pass_lifecycles,
};
pub use execute::{
    BatchExecutionReport, BatchItemInput, ExecutedItemOutcome, LifecyclePassConfig,
    execute_github_lifecycle_batch, recover_crashed_dispatched_intentions,
};
pub use observe::{
    CheckoutInspection, CheckoutInspector, GitCheckoutInspector, GithubObservationContext,
    absorb_observations, default_github_branch, github_ticket_work_key, github_work_item_id,
    inspect_git_checkout, project_github_observations,
};
pub use pilot::{
    GithubLifecyclePilotHistory, GithubLifecyclePilotReport, GithubLifecycleRuntime,
    PilotItemOutcome,
};
pub(crate) use pilot::{
    execute_github_pilot_pass, legacy_cleanup_excluded_by_pilot, legacy_decision_excluded_by_pilot,
    legacy_ticket_excluded_by_lifecycle,
};
pub use ports::{
    CleanupEffectOutcome, CleanupEffectRequest, ExternalProbeResult, LaunchEffectOutcome,
    LaunchEffectRequest, LifecycleExecutionPort, LiveGithubLifecyclePort, ProbeRequest,
};
pub(crate) use shadow::evaluate_github_shadow_pass;
pub use shadow::{
    GithubLifecycleShadowHistory, GithubLifecycleShadowReport, RecordedShadowDivergence,
    ShadowAction, ShadowDivergence, ShadowDivergenceSeverity, ShadowItemComparison,
};

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct GithubLifecycleObservationHistory {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow: Option<GithubLifecycleShadowHistory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pilot: Option<GithubLifecyclePilotHistory>,
}

pub(crate) fn record_observation_history(
    target: &mut Option<GithubLifecycleObservationHistory>,
    now: &agent_supervisor_domain::Timestamp,
    shadow: Option<&GithubLifecycleShadowReport>,
    pilot: Option<&GithubLifecyclePilotReport>,
) {
    if shadow.is_none() && pilot.is_none() {
        return;
    }
    let history = target.get_or_insert_with(Default::default);
    if let Some(report) = shadow {
        history
            .shadow
            .get_or_insert_with(Default::default)
            .record_pass(now, report);
    }
    if let Some(report) = pilot {
        history
            .pilot
            .get_or_insert_with(Default::default)
            .record_pass(now, report);
    }
}
