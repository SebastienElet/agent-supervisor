use std::collections::BTreeMap;

use super::{
    model::{
        AttemptOutcome, AttemptRecord, FirstCiOutcome, HumanInterventionKind, TaskOutcome,
        TaskRecord,
    },
    report::{
        AttemptSummary, ElapsedSummary, TaskOutcomeAggregate, TokenUsageStatus, TokenUsageSummary,
    },
};

pub(super) fn aggregate_tasks(tasks: &[&TaskRecord]) -> TaskOutcomeAggregate {
    let sample_size = tasks.len();
    let merged_tasks = tasks
        .iter()
        .filter(|t| t.outcome == TaskOutcome::Merged)
        .count();
    let autonomous_merged_tasks = tasks.iter().filter(|t| t.is_autonomous_merge()).count();
    let manual_review_merged_tasks = tasks.iter().filter(|t| t.is_manual_review_merge()).count();
    let abandoned_tasks = tasks
        .iter()
        .filter(|t| t.outcome == TaskOutcome::Abandoned)
        .count();
    let pending_tasks = tasks
        .iter()
        .filter(|t| t.outcome == TaskOutcome::Pending)
        .count();
    let resolved_tasks = merged_tasks.saturating_add(abandoned_tasks);
    let first_ci_observed_tasks = tasks
        .iter()
        .filter(|t| t.first_ci_outcome.is_some())
        .count();
    let first_ci_passed_tasks = tasks
        .iter()
        .filter(|t| t.first_ci_outcome == Some(FirstCiOutcome::Passed))
        .count();
    let tasks_with_retries = tasks.iter().filter(|t| t.retry_count() > 0).count();
    let total_retries: usize = tasks.iter().map(|t| t.retry_count()).sum();
    let tasks_with_human_intervention = tasks
        .iter()
        .filter(|t| !t.human_interventions.is_empty())
        .count();
    let mut human_interventions_by_kind: BTreeMap<HumanInterventionKind, usize> = BTreeMap::new();
    let mut total_human_interventions = 0usize;
    for task in tasks {
        for &kind in task.human_interventions.values() {
            *human_interventions_by_kind.entry(kind).or_default() += 1;
            total_human_interventions = total_human_interventions.saturating_add(1);
        }
    }
    let resolved_elapsed: Vec<u64> = tasks
        .iter()
        .filter(|t| t.outcome != TaskOutcome::Pending)
        .map(|t| t.elapsed_seconds())
        .collect();
    let all_attempts: Vec<&AttemptRecord> =
        tasks.iter().flat_map(|t| t.attempts.values()).collect();
    let attempts = aggregate_attempts(&all_attempts);
    let token_usage = aggregate_task_token_usage(tasks, &attempts.token_usage);

    TaskOutcomeAggregate {
        sample_size,
        resolved_tasks,
        pending_tasks,
        merged_tasks,
        autonomous_merged_tasks,
        manual_review_merged_tasks,
        abandoned_tasks,
        autonomous_merge_rate: ratio(autonomous_merged_tasks, resolved_tasks),
        merge_rate: ratio(merged_tasks, resolved_tasks),
        first_ci_observed_tasks,
        first_ci_passed_tasks,
        first_ci_pass_rate: ratio(first_ci_passed_tasks, first_ci_observed_tasks),
        tasks_with_retries,
        retry_task_rate: ratio(tasks_with_retries, sample_size),
        total_retries,
        tasks_with_human_intervention,
        human_intervention_rate: ratio(tasks_with_human_intervention, sample_size),
        total_human_interventions,
        human_interventions_by_kind,
        elapsed_seconds: summarize_elapsed(&resolved_elapsed),
        token_usage,
        attempts,
    }
}

pub(super) fn aggregate_attempts(attempts: &[&AttemptRecord]) -> AttemptSummary {
    let mut retry_attempts = 0usize;
    let mut succeeded_attempts = 0usize;
    let mut failed_attempts = 0usize;
    let mut running_attempts = 0usize;
    let mut abandoned_attempts = 0usize;
    let mut elapsed = Vec::with_capacity(attempts.len());
    let mut reported_attempts = 0usize;
    let mut unknown_attempts = 0usize;
    let mut total_input = 0u64;
    let mut total_output = 0u64;
    let mut total_tokens = 0u64;

    for &attempt in attempts {
        if attempt.is_retry {
            retry_attempts = retry_attempts.saturating_add(1);
        }
        match attempt.outcome {
            AttemptOutcome::Running => running_attempts = running_attempts.saturating_add(1),
            AttemptOutcome::Succeeded => succeeded_attempts = succeeded_attempts.saturating_add(1),
            AttemptOutcome::Failed => failed_attempts = failed_attempts.saturating_add(1),
            AttemptOutcome::Abandoned => abandoned_attempts = abandoned_attempts.saturating_add(1),
        }
        elapsed.push(attempt.elapsed_seconds);
        if let Some(usage) = attempt.token_usage {
            reported_attempts = reported_attempts.saturating_add(1);
            total_input = total_input.saturating_add(usage.input_tokens);
            total_output = total_output.saturating_add(usage.output_tokens);
            total_tokens = total_tokens.saturating_add(usage.effective_total_tokens());
        } else {
            unknown_attempts = unknown_attempts.saturating_add(1);
        }
    }

    let status = match (reported_attempts, unknown_attempts) {
        (0, _) => TokenUsageStatus::Unknown,
        (_, 0) => TokenUsageStatus::Reported,
        _ => TokenUsageStatus::Partial,
    };
    let token_usage = TokenUsageSummary {
        status,
        reported_tasks: 0,
        partial_tasks: 0,
        unknown_tasks: 0,
        reported_attempts,
        unknown_attempts,
        total_input_tokens: (reported_attempts > 0).then_some(total_input),
        total_output_tokens: (reported_attempts > 0).then_some(total_output),
        total_tokens: (reported_attempts > 0).then_some(total_tokens),
        mean_tokens_per_reported_attempt: mean_u64(total_tokens, reported_attempts),
        mean_tokens_per_fully_reported_task: None,
    };
    AttemptSummary {
        total_attempts: attempts.len(),
        retry_attempts,
        succeeded_attempts,
        failed_attempts,
        running_attempts,
        abandoned_attempts,
        elapsed_seconds: summarize_elapsed(&elapsed),
        token_usage,
    }
}

fn aggregate_task_token_usage(
    tasks: &[&TaskRecord],
    attempt_usage: &TokenUsageSummary,
) -> TokenUsageSummary {
    let mut reported_tasks = 0usize;
    let mut partial_tasks = 0usize;
    let mut unknown_tasks = 0usize;
    let mut fully_reported_tokens = 0u64;

    for task in tasks {
        if task.attempts.is_empty() {
            unknown_tasks = unknown_tasks.saturating_add(1);
            continue;
        }
        let reported_count = task
            .attempts
            .values()
            .filter(|a| a.token_usage.is_some())
            .count();
        if reported_count == 0 {
            unknown_tasks = unknown_tasks.saturating_add(1);
        } else if reported_count == task.attempts.len() {
            reported_tasks = reported_tasks.saturating_add(1);
            let sum: u64 = task
                .attempts
                .values()
                .filter_map(|a| a.token_usage)
                .fold(0_u64, |acc, usage| {
                    acc.saturating_add(usage.effective_total_tokens())
                });
            fully_reported_tokens = fully_reported_tokens.saturating_add(sum);
        } else {
            partial_tasks = partial_tasks.saturating_add(1);
        }
    }

    let status = if attempt_usage.reported_attempts == 0 {
        TokenUsageStatus::Unknown
    } else if unknown_tasks == 0 && partial_tasks == 0 && attempt_usage.unknown_attempts == 0 {
        TokenUsageStatus::Reported
    } else {
        TokenUsageStatus::Partial
    };
    TokenUsageSummary {
        status,
        reported_tasks,
        partial_tasks,
        unknown_tasks,
        reported_attempts: attempt_usage.reported_attempts,
        unknown_attempts: attempt_usage.unknown_attempts,
        total_input_tokens: attempt_usage.total_input_tokens,
        total_output_tokens: attempt_usage.total_output_tokens,
        total_tokens: attempt_usage.total_tokens,
        mean_tokens_per_reported_attempt: attempt_usage.mean_tokens_per_reported_attempt,
        mean_tokens_per_fully_reported_task: mean_u64(fully_reported_tokens, reported_tasks),
    }
}

fn summarize_elapsed(values: &[u64]) -> ElapsedSummary {
    if values.is_empty() {
        return ElapsedSummary::default();
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let total_seconds = sorted
        .iter()
        .fold(0_u64, |acc, &value| acc.saturating_add(value));
    let mid = sorted.len().div_euclid(2);
    let median_seconds = if sorted.len().rem_euclid(2) == 1 {
        sorted.get(mid).copied()
    } else {
        sorted
            .get(mid.saturating_sub(1))
            .zip(sorted.get(mid))
            .map(|(&a, &b)| a.saturating_add(b).div_euclid(2))
    };
    ElapsedSummary {
        observed_count: sorted.len(),
        total_seconds,
        mean_seconds: mean_u64(total_seconds, sorted.len()),
        median_seconds,
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "telemetry rates are approximate floating point measurements"
)]
fn ratio(numerator: usize, denominator: usize) -> Option<f64> {
    (denominator > 0).then(|| numerator as f64 / denominator as f64)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "telemetry averages are approximate floating point measurements"
)]
fn mean_u64(total: u64, count: usize) -> Option<f64> {
    (count > 0).then(|| total as f64 / count as f64)
}
