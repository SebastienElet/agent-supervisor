use std::error::Error;

use agent_supervisor_domain::{ReportedTokenUsage, Timestamp};
use agent_supervisor_store::{
    outcome_metrics::{
        AttemptObservation, AttemptOutcome, AutonomousOutcomeMetrics, FirstCiOutcome,
        HumanInterventionKind, OutcomeMetricsConfig, OutcomeMetricsState, TaskClass,
        TaskObservation, TaskOutcome, TokenUsageStatus,
    },
    store::{MachineState, RunMode},
};

type TestResult = Result<(), Box<dyn Error>>;

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

const fn enabled_config() -> OutcomeMetricsConfig {
    OutcomeMetricsConfig {
        enabled: true,
        window_secs: 30 * 24 * 3600,
        abandoned_after_secs: 3600,
        max_tasks: 64,
        max_attempts_per_task: 16,
    }
}

fn attempt(
    id: &str,
    step: &str,
    profile: Option<&str>,
    is_retry: bool,
    outcome: AttemptOutcome,
    usage: Option<(&str, u64, u64)>,
) -> AttemptObservation {
    AttemptObservation {
        attempt_id: id.to_owned(),
        workflow: Some("ticket".to_owned()),
        step: step.to_owned(),
        profile_name: profile.map(str::to_owned),
        harness: profile.map(|_| "claude".to_owned()),
        model: profile.map(|p| format!("{p}-model")),
        provider_pool: profile.map(|_| "local".to_owned()),
        version: Some("0.4.2".to_owned()),
        is_retry,
        outcome,
        usage_events: usage
            .map(|(evt, input, output)| {
                (
                    evt.to_owned(),
                    ReportedTokenUsage {
                        input_tokens: input,
                        output_tokens: output,
                        cache_read_tokens: None,
                        cache_write_tokens: None,
                        total_tokens: Some(input + output),
                    },
                )
            })
            .into_iter()
            .collect(),
    }
}

fn pending_task(
    task_id: &str,
    task_class: TaskClass,
    linked_pr: Option<&str>,
    first_ci: Option<(&str, FirstCiOutcome)>,
    first_attempt: AttemptObservation,
) -> TaskObservation {
    TaskObservation {
        task_id: task_id.to_owned(),
        task_class: Some(task_class),
        linked_prs: linked_pr.map(str::to_owned).into_iter().collect(),
        version: Some("0.4.2".to_owned()),
        outcome: Some(TaskOutcome::Pending),
        first_ci_head_sha: first_ci.map(|(sha, _)| sha.to_owned()),
        first_ci_outcome: first_ci.map(|(_, outcome)| outcome),
        attempts: vec![first_attempt],
        active_in_pass: true,
        ..TaskObservation::default()
    }
}

fn pass1_observations() -> Vec<TaskObservation> {
    let mut manual_task = pending_task(
        "acme-corp/service#3",
        TaskClass::Bug,
        Some("github:acme-corp/service#103"),
        Some(("sha-3a", FirstCiOutcome::Passed)),
        attempt(
            "ticket:start:1",
            "start",
            Some("codex"),
            false,
            AttemptOutcome::Succeeded,
            None,
        ),
    );
    manual_task.manual_review = true;
    manual_task
        .human_interventions
        .push(("review:rev-1".into(), HumanInterventionKind::ManualReview));

    vec![
        pending_task(
            "acme-corp/service#1",
            TaskClass::Bug,
            Some("github:acme-corp/service#101"),
            Some(("sha-1a", FirstCiOutcome::Passed)),
            attempt(
                "ticket:start:1",
                "start",
                Some("qwen"),
                false,
                AttemptOutcome::Running,
                Some(("evt-1", 1000, 500)),
            ),
        ),
        pending_task(
            "acme-corp/service#2",
            TaskClass::Bug,
            Some("github:acme-corp/service#102"),
            Some(("sha-2a", FirstCiOutcome::Failed)),
            attempt(
                "ticket:start:1",
                "start",
                Some("qwen"),
                false,
                AttemptOutcome::Failed,
                None,
            ),
        ),
        manual_task,
        pending_task(
            "acme-corp/service#4",
            TaskClass::Bug,
            Some("github:acme-corp/service#104"),
            Some(("sha-4a", FirstCiOutcome::Failed)),
            attempt(
                "ticket:start:1",
                "start",
                Some("qwen"),
                false,
                AttemptOutcome::Failed,
                Some(("evt-4a", 800, 200)),
            ),
        ),
        pending_task(
            "acme-corp/service#5",
            TaskClass::Bug,
            Some("github:acme-corp/service#105"),
            None,
            attempt(
                "ticket:start:1",
                "start",
                Some("codex"),
                false,
                AttemptOutcome::Running,
                None,
            ),
        ),
        pending_task(
            "acme-corp/service#6",
            TaskClass::Feature,
            None,
            None,
            attempt(
                "ticket:start:1",
                "start",
                Some("qwen"),
                false,
                AttemptOutcome::Running,
                None,
            ),
        ),
    ]
}

fn pass2_observations() -> Vec<TaskObservation> {
    vec![
        TaskObservation {
            task_id: "acme-corp/service#1".into(),
            linked_prs: vec!["github:acme-corp/service#101".into()],
            outcome: Some(TaskOutcome::Merged),
            automated_merge: true,
            attempts: vec![attempt(
                "ticket:start:1",
                "start",
                Some("qwen"),
                false,
                AttemptOutcome::Succeeded,
                Some(("evt-1", 1000, 500)),
            )],
            ..TaskObservation::default()
        },
        TaskObservation {
            task_id: "acme-corp/service#2".into(),
            linked_prs: vec!["github:acme-corp/service#102".into()],
            outcome: Some(TaskOutcome::Merged),
            first_ci_head_sha: Some("sha-2b".into()),
            first_ci_outcome: Some(FirstCiOutcome::Passed),
            attempts: vec![attempt(
                "ticket:ci_fix:1",
                "ci_fix",
                Some("qwen"),
                true,
                AttemptOutcome::Succeeded,
                None,
            )],
            ..TaskObservation::default()
        },
        TaskObservation {
            task_id: "acme-corp/service#3".into(),
            linked_prs: vec!["github:acme-corp/service#103".into()],
            outcome: Some(TaskOutcome::Merged),
            manual_review: true,
            human_interventions: vec![("review:rev-1".into(), HumanInterventionKind::ManualReview)],
            ..TaskObservation::default()
        },
        TaskObservation {
            task_id: "acme-corp/service#4".into(),
            linked_prs: vec!["github:acme-corp/service#104".into()],
            outcome: Some(TaskOutcome::Merged),
            attempts: vec![attempt(
                "ticket:ci_fix:1",
                "ci_fix",
                Some("codex"),
                true,
                AttemptOutcome::Succeeded,
                Some(("evt-4b", 1200, 300)),
            )],
            ..TaskObservation::default()
        },
        TaskObservation {
            task_id: "acme-corp/service#5".into(),
            linked_prs: vec!["github:acme-corp/service#105".into()],
            outcome: Some(TaskOutcome::Abandoned),
            ..TaskObservation::default()
        },
        TaskObservation {
            task_id: "acme-corp/service#6".into(),
            active_in_pass: true,
            ..TaskObservation::default()
        },
    ]
}

fn assert_profile_and_workload_aggregates(metrics: &AutonomousOutcomeMetrics) -> TestResult {
    let qwen = metrics.by_profile.get("qwen").ok_or("qwen")?;
    assert_eq!(qwen.sample_size, 3);
    assert_eq!(qwen.resolved_tasks, 2);
    assert_eq!(qwen.autonomous_merged_tasks, 2);
    assert_eq!(qwen.autonomous_merge_rate, Some(1.0));

    let codex = metrics.by_profile.get("codex").ok_or("codex")?;
    assert_eq!(codex.sample_size, 2);
    assert_eq!(codex.resolved_tasks, 2);
    assert_eq!(codex.merged_tasks, 1);
    assert_eq!(codex.manual_review_merged_tasks, 1);
    assert_eq!(codex.autonomous_merged_tasks, 0);
    assert_eq!(codex.abandoned_tasks, 1);
    assert_eq!(codex.token_usage.status, TokenUsageStatus::Unknown);
    assert_eq!(codex.token_usage.total_tokens, None);
    assert_eq!(codex.token_usage.mean_tokens_per_reported_attempt, None);

    assert_eq!(metrics.mixed_profiles.overall.sample_size, 1);
    assert_eq!(metrics.mixed_profiles.overall.autonomous_merged_tasks, 1);
    let combo = metrics
        .mixed_profiles
        .by_combination
        .get("codex+qwen")
        .ok_or("codex+qwen")?;
    assert_eq!(combo.sample_size, 1);
    assert_eq!(combo.token_usage.total_tokens, Some(2500));

    let start_step = metrics
        .by_workflow_step
        .get("ticket/start")
        .ok_or("ticket/start")?;
    assert_eq!(start_step.distinct_tasks, 6);
    assert_eq!(start_step.summary.total_attempts, 6);
    let ci_fix_step = metrics
        .by_workflow_step
        .get("ticket/ci_fix")
        .ok_or("ticket/ci_fix")?;
    assert_eq!(ci_fix_step.distinct_tasks, 2);
    assert_eq!(ci_fix_step.summary.retry_attempts, 2);
    assert!(ci_fix_step.by_profile.contains_key("codex"));
    assert!(ci_fix_step.by_profile.contains_key("qwen"));

    assert_eq!(metrics.comparable_workloads.len(), 2);
    let bug_workload = metrics
        .comparable_workloads
        .iter()
        .find(|w| w.task_class == TaskClass::Bug && w.version == "0.4.2")
        .ok_or("bug workload")?;
    assert_eq!(bug_workload.pending_tasks, 0);
    assert_eq!(
        bug_workload.profiles.get("qwen").map(|a| a.resolved_tasks),
        Some(2)
    );
    assert_eq!(
        bug_workload.profiles.get("codex").map(|a| a.resolved_tasks),
        Some(2)
    );
    assert_eq!(
        bug_workload.mixed_profiles.as_ref().map(|a| a.sample_size),
        Some(1)
    );
    Ok(())
}

#[test]
fn config_defaults_disabled_and_validates_bounds() -> TestResult {
    let default = OutcomeMetricsConfig::default();
    assert!(!default.enabled);
    default.validate()?;

    for bad in [
        OutcomeMetricsConfig {
            window_secs: 30,
            ..default
        },
        OutcomeMetricsConfig {
            abandoned_after_secs: 10,
            ..default
        },
        OutcomeMetricsConfig {
            max_tasks: 0,
            ..default
        },
        OutcomeMetricsConfig {
            max_attempts_per_task: 0,
            ..default
        },
    ] {
        assert!(bad.validate().is_err());
    }
    assert!(
        serde_json::from_str::<OutcomeMetricsConfig>(r#"{"enabled": true, "unknown_key": 1}"#)
            .is_err()
    );
    Ok(())
}

#[test]
fn legacy_machine_state_loads_without_outcome_metrics_and_skips_when_empty() -> TestResult {
    let now = ts("2026-12-23T10:00:00Z")?;
    let state = MachineState::empty(RunMode::Live, now);
    let json = serde_json::to_value(&state)?;
    assert!(
        json.pointer("/planning/outcome_metrics").is_none(),
        "empty outcome_metrics must be omitted: {json}"
    );
    let restored: MachineState = serde_json::from_value(json)?;
    assert!(restored.planning().outcome_metrics.is_empty());
    Ok(())
}

#[test]
fn fixtures_cover_retries_duplicates_manual_review_abandoned_mixed_profiles_and_unknown_usage()
-> TestResult {
    let cfg = enabled_config();
    let mut state = OutcomeMetricsState::empty();

    state.record_pass(
        &pass1_observations(),
        &ts("2026-12-23T10:00:00Z")?,
        cfg,
        false,
    );
    state.record_pass(
        &pass2_observations(),
        &ts("2026-12-23T10:10:00Z")?,
        cfg,
        false,
    );

    let pass3 = vec![
        TaskObservation {
            task_id: "pr:github:acme-corp/service#101".into(),
            linked_prs: vec!["github:acme-corp/service#101".into()],
            outcome: Some(TaskOutcome::Merged),
            ..TaskObservation::default()
        },
        TaskObservation {
            task_id: "acme-corp/service#5".into(),
            outcome: Some(TaskOutcome::Abandoned),
            ..TaskObservation::default()
        },
        TaskObservation {
            task_id: "acme-corp/service#6".into(),
            active_in_pass: true,
            ..TaskObservation::default()
        },
    ];
    state.record_pass(&pass3, &ts("2026-12-23T10:15:00Z")?, cfg, false);

    let metrics = state.aggregate();
    assert!(metrics.enabled);
    assert_eq!(metrics.sample_size.total_tasks, 6);
    assert_eq!(metrics.sample_size.resolved_tasks, 5);
    assert_eq!(metrics.sample_size.pending_tasks, 1);
    assert_eq!(metrics.sample_size.merged_tasks, 4);
    assert_eq!(metrics.sample_size.abandoned_tasks, 1);
    assert_eq!(metrics.sample_size.single_profile_tasks, 5);
    assert_eq!(metrics.sample_size.mixed_profile_tasks, 1);
    assert_eq!(metrics.sample_size.unattributed_tasks, 0);
    assert_eq!(metrics.sample_size.total_attempts, 8);

    assert_eq!(metrics.overall.merged_tasks, 4);
    assert_eq!(metrics.overall.autonomous_merged_tasks, 3);
    assert_eq!(metrics.overall.manual_review_merged_tasks, 1);
    assert_eq!(metrics.overall.abandoned_tasks, 1);
    assert_eq!(metrics.overall.autonomous_merge_rate, Some(0.6));
    assert_eq!(metrics.overall.merge_rate, Some(0.8));
    assert_eq!(metrics.overall.first_ci_observed_tasks, 4);
    assert_eq!(metrics.overall.first_ci_passed_tasks, 2);
    assert_eq!(metrics.overall.first_ci_pass_rate, Some(0.5));
    assert_eq!(metrics.overall.tasks_with_retries, 2);
    assert_eq!(metrics.overall.total_retries, 2);
    assert_eq!(metrics.overall.tasks_with_human_intervention, 1);
    assert_eq!(metrics.overall.total_human_interventions, 1);

    assert_eq!(
        metrics.overall.token_usage.status,
        TokenUsageStatus::Partial
    );
    assert_eq!(metrics.overall.token_usage.reported_tasks, 2);
    assert_eq!(metrics.overall.token_usage.unknown_tasks, 4);
    assert_eq!(metrics.overall.token_usage.reported_attempts, 3);
    assert_eq!(metrics.overall.token_usage.unknown_attempts, 5);
    assert_eq!(metrics.overall.token_usage.total_tokens, Some(4000));
    assert_eq!(
        metrics
            .overall
            .token_usage
            .mean_tokens_per_fully_reported_task,
        Some(2000.0)
    );

    assert_profile_and_workload_aggregates(&metrics)?;
    assert_eq!(metrics.pending_work.count, 1);
    assert_eq!(
        metrics.pending_work.by_task_class.get(&TaskClass::Feature),
        Some(&1)
    );
    assert_eq!(
        metrics.observation_window.start,
        Some(ts("2026-12-23T10:00:00Z")?)
    );
    assert_eq!(
        metrics.observation_window.end,
        Some(ts("2026-12-23T10:15:00Z")?)
    );
    assert_eq!(metrics.observation_window.observed_span_secs, 900);
    Ok(())
}

#[test]
fn inactivity_marks_abandoned_only_on_complete_reads_and_retention_evicts_bounded() -> TestResult {
    let cfg = OutcomeMetricsConfig {
        enabled: true,
        window_secs: 7200,
        abandoned_after_secs: 1800,
        max_tasks: 2,
        max_attempts_per_task: 2,
    };
    let mut state = OutcomeMetricsState::empty();
    let t0 = ts("2026-12-23T10:00:00Z")?;
    state.record_pass(
        &[TaskObservation {
            task_id: "acme-corp/service#10".into(),
            task_class: Some(TaskClass::Bug),
            version: Some("0.4.2".into()),
            active_in_pass: true,
            ..TaskObservation::default()
        }],
        &t0,
        cfg,
        false,
    );
    state.record_pass(&[], &ts("2026-12-23T10:45:00Z")?, cfg, true);
    assert_eq!(
        state.tasks.get("acme-corp/service#10").map(|t| t.outcome),
        Some(TaskOutcome::Pending)
    );
    assert_eq!(state.partial_read_passes, 1);

    state.record_pass(&[], &ts("2026-12-23T10:50:00Z")?, cfg, false);
    assert_eq!(
        state.tasks.get("acme-corp/service#10").map(|t| t.outcome),
        Some(TaskOutcome::Abandoned)
    );

    state.record_pass(
        &[
            TaskObservation {
                task_id: "acme-corp/service#11".into(),
                active_in_pass: true,
                ..TaskObservation::default()
            },
            TaskObservation {
                task_id: "acme-corp/service#12".into(),
                active_in_pass: true,
                ..TaskObservation::default()
            },
        ],
        &ts("2026-12-23T11:00:00Z")?,
        cfg,
        false,
    );
    assert_eq!(state.tasks.len(), 2);
    assert!(!state.tasks.contains_key("acme-corp/service#10"));
    assert_eq!(state.evicted_tasks, 1);
    Ok(())
}

#[test]
fn task_class_classification_handles_prefixes_conflicts_and_incident_fixes() {
    assert_eq!(
        TaskClass::classify(&["type:bug".into()], false, None),
        TaskClass::Bug
    );
    assert_eq!(
        TaskClass::classify(&["enhancement".into()], false, None),
        TaskClass::Feature
    );
    assert_eq!(
        TaskClass::classify(&["bug".into(), "feature".into()], false, None),
        TaskClass::Unknown
    );
    assert_eq!(
        TaskClass::classify(&["feature".into()], true, None),
        TaskClass::IncidentFix
    );
    assert_eq!(
        TaskClass::classify(&[], false, Some(TaskClass::CiFix)),
        TaskClass::CiFix
    );
}
