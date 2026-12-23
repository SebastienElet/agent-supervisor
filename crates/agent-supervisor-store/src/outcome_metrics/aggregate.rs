use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::elapsed_seconds;

use super::{
    OutcomeMetricsState,
    model::{AttemptRecord, ProfileAttribution, TaskClass, TaskOutcome, TaskRecord},
    report::{
        AutonomousOutcomeMetrics, ComparableWorkload, DenominatorDocumentation,
        MissingCoverageSummary, MixedProfileAggregates, ObservationWindow, PendingWorkSummary,
        SampleSizeSummary, StepAttemptAggregate, TaskOutcomeAggregate,
    },
    summary::{aggregate_attempts, aggregate_tasks},
};

impl OutcomeMetricsState {
    #[must_use]
    pub fn aggregate(&self) -> AutonomousOutcomeMetrics {
        let tasks: Vec<&TaskRecord> = self.tasks.values().collect();
        let overall = aggregate_tasks(&tasks);
        let (by_profile, mixed_profiles, sample_size, pending_work) =
            partition_by_profile(&tasks, &overall);
        let by_version = aggregate_by_version(&tasks);
        let by_task_class = aggregate_by_task_class(&tasks);
        let by_workflow_step = aggregate_by_workflow_step(&tasks);
        let comparable_workloads = build_comparable_workloads(&tasks);
        let missing_coverage = build_missing_coverage(self, &tasks, &overall);
        let observation_window = build_observation_window(self, &tasks);

        AutonomousOutcomeMetrics {
            enabled: self.enabled,
            observation_window,
            sample_size,
            pending_work,
            missing_coverage,
            denominators: DenominatorDocumentation::default(),
            overall,
            by_profile,
            mixed_profiles,
            by_version,
            by_task_class,
            by_workflow_step,
            comparable_workloads,
            comparison_guidance: "Compare profiles only within the same comparable_workloads bucket (identical task_class and supervisor version) with sufficient sample size; mixed-profile tasks are attributed separately and never credited to a single profile. Metrics are observation-only and never alter routing or send external telemetry.".to_owned(),
        }
    }
}

fn build_observation_window(
    state: &OutcomeMetricsState,
    tasks: &[&TaskRecord],
) -> ObservationWindow {
    let start = tasks
        .iter()
        .map(|task| &task.first_observed_at)
        .min()
        .cloned()
        .or_else(|| state.window_started_at.clone());
    let end = state.last_observed_at.clone().or_else(|| {
        tasks
            .iter()
            .map(|task| &task.last_observed_at)
            .max()
            .cloned()
    });
    let observed_span_secs = start
        .as_ref()
        .zip(end.as_ref())
        .and_then(|(s, e)| elapsed_seconds(s, e))
        .unwrap_or(0);
    ObservationWindow {
        start,
        end,
        window_secs: state.window_secs,
        observed_span_secs,
    }
}

fn build_missing_coverage(
    state: &OutcomeMetricsState,
    tasks: &[&TaskRecord],
    overall: &TaskOutcomeAggregate,
) -> MissingCoverageSummary {
    let mut coverage = MissingCoverageSummary {
        tasks_without_profile: tasks
            .iter()
            .filter(|t| matches!(t.profile_attribution(), ProfileAttribution::Unattributed))
            .count(),
        tasks_without_version: tasks.iter().filter(|t| t.versions.is_empty()).count(),
        tasks_with_mixed_version: tasks.iter().filter(|t| t.has_mixed_versions()).count(),
        tasks_without_task_class: tasks
            .iter()
            .filter(|t| t.task_class == TaskClass::Unknown)
            .count(),
        tasks_without_ci_observation: tasks
            .iter()
            .filter(|t| t.first_ci_outcome.is_none())
            .count(),
        tasks_without_token_usage: overall.token_usage.unknown_tasks,
        tasks_with_partial_token_usage: overall.token_usage.partial_tasks,
        attempts_without_token_usage: overall.token_usage.unknown_attempts,
        tasks_with_truncated_attempts: tasks.iter().filter(|t| t.attempts_truncated).count(),
        partial_read_passes: state.partial_read_passes,
        evicted_tasks: state.evicted_tasks,
        notes: Vec::new(),
    };
    if !state.enabled && tasks.is_empty() {
        coverage.notes.push(
            "Autonomous outcome metrics are opt-in and disabled (enable outcome_metrics in sources.json)."
                .to_owned(),
        );
    }
    if coverage.tasks_without_profile > 0 {
        coverage.notes.push(format!(
            "{} task(s) lack profile attribution and are excluded from single-profile aggregates.",
            coverage.tasks_without_profile
        ));
    }
    if coverage.tasks_without_task_class > 0 {
        coverage.notes.push(format!(
            "{} task(s) have unknown task_class and are excluded from comparable_workloads.",
            coverage.tasks_without_task_class
        ));
    }
    if coverage.tasks_without_version > 0 || coverage.tasks_with_mixed_version > 0 {
        coverage.notes.push(format!(
            "{} task(s) lack a version and {} spanned multiple versions; both are excluded from single-version comparable_workloads.",
            coverage.tasks_without_version, coverage.tasks_with_mixed_version
        ));
    }
    if coverage.attempts_without_token_usage > 0 {
        coverage.notes.push(format!(
            "{} attempt(s) have no reported token usage; unknown usage stays unknown.",
            coverage.attempts_without_token_usage
        ));
    }
    if coverage.partial_read_passes > 0 {
        coverage.notes.push(format!(
            "{} pass(es) encountered partial adapter reads.",
            coverage.partial_read_passes
        ));
    }
    if coverage.evicted_tasks > 0 {
        coverage.notes.push(format!(
            "{} historical task(s) were evicted by retention bounds.",
            coverage.evicted_tasks
        ));
    }
    coverage
}

fn partition_by_profile(
    tasks: &[&TaskRecord],
    overall: &TaskOutcomeAggregate,
) -> (
    BTreeMap<String, TaskOutcomeAggregate>,
    MixedProfileAggregates,
    SampleSizeSummary,
    PendingWorkSummary,
) {
    let mut single_buckets: BTreeMap<String, Vec<&TaskRecord>> = BTreeMap::new();
    let mut mixed_all: Vec<&TaskRecord> = Vec::new();
    let mut mixed_by_combo: BTreeMap<String, Vec<&TaskRecord>> = BTreeMap::new();
    let mut unattributed_tasks = 0usize;
    let mut pending_work = PendingWorkSummary::default();

    for &task in tasks {
        let profile_label = match task.profile_attribution() {
            ProfileAttribution::Single(name) => {
                single_buckets.entry(name.clone()).or_default().push(task);
                name
            }
            ProfileAttribution::Mixed { combination } => {
                mixed_all.push(task);
                mixed_by_combo.entry(combination).or_default().push(task);
                "mixed".to_owned()
            }
            ProfileAttribution::Unattributed => {
                unattributed_tasks = unattributed_tasks.saturating_add(1);
                "unattributed".to_owned()
            }
        };
        if task.outcome == TaskOutcome::Pending {
            pending_work.count = pending_work.count.saturating_add(1);
            *pending_work
                .by_task_class
                .entry(task.task_class)
                .or_default() += 1;
            *pending_work.by_profile.entry(profile_label).or_default() += 1;
        }
    }

    let single_profile_tasks: usize = single_buckets.values().map(Vec::len).sum();
    let by_profile = single_buckets
        .into_iter()
        .map(|(name, bucket)| (name, aggregate_tasks(&bucket)))
        .collect();
    let mixed_profiles = MixedProfileAggregates {
        overall: aggregate_tasks(&mixed_all),
        by_combination: mixed_by_combo
            .into_iter()
            .map(|(combo, bucket)| (combo, aggregate_tasks(&bucket)))
            .collect(),
    };
    let sample_size = SampleSizeSummary {
        total_tasks: overall.sample_size,
        resolved_tasks: overall.resolved_tasks,
        pending_tasks: overall.pending_tasks,
        merged_tasks: overall.merged_tasks,
        abandoned_tasks: overall.abandoned_tasks,
        total_attempts: overall.attempts.total_attempts,
        single_profile_tasks,
        mixed_profile_tasks: mixed_all.len(),
        unattributed_tasks,
    };
    (by_profile, mixed_profiles, sample_size, pending_work)
}

fn aggregate_by_version(tasks: &[&TaskRecord]) -> BTreeMap<String, TaskOutcomeAggregate> {
    let mut buckets: BTreeMap<String, Vec<&TaskRecord>> = BTreeMap::new();
    for &task in tasks {
        let key = task.single_version().map_or_else(
            || {
                if task.has_mixed_versions() {
                    "mixed".to_owned()
                } else {
                    "unknown".to_owned()
                }
            },
            str::to_owned,
        );
        buckets.entry(key).or_default().push(task);
    }
    buckets
        .into_iter()
        .map(|(k, v)| (k, aggregate_tasks(&v)))
        .collect()
}

fn aggregate_by_task_class(tasks: &[&TaskRecord]) -> BTreeMap<TaskClass, TaskOutcomeAggregate> {
    let mut buckets: BTreeMap<TaskClass, Vec<&TaskRecord>> = BTreeMap::new();
    for &task in tasks {
        buckets.entry(task.task_class).or_default().push(task);
    }
    buckets
        .into_iter()
        .map(|(k, v)| (k, aggregate_tasks(&v)))
        .collect()
}

fn aggregate_by_workflow_step(tasks: &[&TaskRecord]) -> BTreeMap<String, StepAttemptAggregate> {
    let mut step_attempts: BTreeMap<String, Vec<(&str, &AttemptRecord)>> = BTreeMap::new();
    for &task in tasks {
        for attempt in task.attempts.values() {
            step_attempts
                .entry(attempt.workflow_step_key())
                .or_default()
                .push((task.task_id.as_str(), attempt));
        }
    }
    let mut out = BTreeMap::new();
    for (workflow_step, entries) in step_attempts {
        let distinct_tasks: BTreeSet<&str> = entries.iter().map(|(id, _)| *id).collect();
        let all_attempts: Vec<&AttemptRecord> = entries.iter().map(|(_, a)| *a).collect();
        let mut per_profile: BTreeMap<String, Vec<&AttemptRecord>> = BTreeMap::new();
        for &attempt in &all_attempts {
            let key = attempt
                .profile_name
                .clone()
                .unwrap_or_else(|| "unattributed".to_owned());
            per_profile.entry(key).or_default().push(attempt);
        }
        out.insert(
            workflow_step.clone(),
            StepAttemptAggregate {
                workflow_step,
                distinct_tasks: distinct_tasks.len(),
                summary: aggregate_attempts(&all_attempts),
                by_profile: per_profile
                    .into_iter()
                    .map(|(k, v)| (k, aggregate_attempts(&v)))
                    .collect(),
            },
        );
    }
    out
}

fn build_comparable_workloads(tasks: &[&TaskRecord]) -> Vec<ComparableWorkload> {
    let mut grouped: BTreeMap<(TaskClass, String), Vec<&TaskRecord>> = BTreeMap::new();
    for &task in tasks {
        if task.task_class == TaskClass::Unknown {
            continue;
        }
        let Some(version) = task.single_version() else {
            continue;
        };
        grouped
            .entry((task.task_class, version.to_owned()))
            .or_default()
            .push(task);
    }
    grouped
        .into_iter()
        .map(|((task_class, version), bucket)| {
            let mut single: BTreeMap<String, Vec<&TaskRecord>> = BTreeMap::new();
            let mut mixed: Vec<&TaskRecord> = Vec::new();
            let mut pending_tasks = 0usize;
            for task in bucket {
                if task.outcome == TaskOutcome::Pending {
                    pending_tasks = pending_tasks.saturating_add(1);
                }
                match task.profile_attribution() {
                    ProfileAttribution::Single(name) => single.entry(name).or_default().push(task),
                    ProfileAttribution::Mixed { .. } => mixed.push(task),
                    ProfileAttribution::Unattributed => {}
                }
            }
            ComparableWorkload {
                task_class,
                version,
                pending_tasks,
                profiles: single
                    .into_iter()
                    .map(|(k, v)| (k, aggregate_tasks(&v)))
                    .collect(),
                mixed_profiles: (!mixed.is_empty()).then(|| aggregate_tasks(&mixed)),
            }
        })
        .collect()
}
