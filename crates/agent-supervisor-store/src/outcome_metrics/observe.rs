use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{Timestamp, elapsed_seconds};

use super::{
    OutcomeMetricsConfig, OutcomeMetricsState, is_valid_semver,
    model::{
        AttemptObservation, AttemptOutcome, AttemptRecord, TaskClass, TaskObservation, TaskOutcome,
        TaskRecord,
    },
};

impl OutcomeMetricsState {
    /// Applies one pass of normalized task observations idempotently and enforces retention bounds.
    pub fn record_pass(
        &mut self,
        observations: &[TaskObservation],
        now: &Timestamp,
        config: OutcomeMetricsConfig,
        had_partial_reads: bool,
    ) {
        self.enabled = config.enabled;
        self.window_secs = config.window_secs;
        if self.window_started_at.is_none() {
            self.window_started_at = Some(now.clone());
        }
        if self
            .last_observed_at
            .as_ref()
            .is_none_or(|previous| now >= previous)
        {
            self.last_observed_at = Some(now.clone());
        }
        if had_partial_reads {
            self.partial_read_passes = self.partial_read_passes.saturating_add(1);
        }

        let mut active_tasks = BTreeSet::new();
        for observation in observations {
            let task_id = self.canonical_task_id(observation);
            if observation.active_in_pass {
                active_tasks.insert(task_id.clone());
            }
            for pr in &observation.linked_prs {
                self.pr_to_task.insert(pr.clone(), task_id.clone());
            }
            let record = self
                .tasks
                .entry(task_id.clone())
                .or_insert_with(|| TaskRecord {
                    task_id,
                    task_class: TaskClass::Unknown,
                    linked_prs: BTreeSet::new(),
                    first_observed_at: now.clone(),
                    last_observed_at: now.clone(),
                    terminal_at: None,
                    outcome: TaskOutcome::Pending,
                    manual_review: false,
                    automated_merge: false,
                    first_ci_head_sha: None,
                    first_ci_outcome: None,
                    human_interventions: BTreeMap::new(),
                    attempts: BTreeMap::new(),
                    attempts_truncated: false,
                    versions: BTreeSet::new(),
                });
            apply_task_observation(record, observation, now, config.max_attempts_per_task);
        }

        if !had_partial_reads {
            for (task_id, record) in &mut self.tasks {
                if record.outcome == TaskOutcome::Pending
                    && !active_tasks.contains(task_id)
                    && elapsed_seconds(&record.last_observed_at, now)
                        .is_some_and(|age| age >= config.abandoned_after_secs)
                {
                    record.outcome = TaskOutcome::Abandoned;
                    record.terminal_at = Some(now.clone());
                    for attempt in record.attempts.values_mut() {
                        if attempt.outcome == AttemptOutcome::Running {
                            attempt.outcome = AttemptOutcome::Abandoned;
                            attempt.ended_at = Some(now.clone());
                        }
                    }
                }
            }
        }

        self.enforce_retention(now, config);
    }

    fn canonical_task_id(&self, observation: &TaskObservation) -> String {
        if self.tasks.contains_key(&observation.task_id) {
            return observation.task_id.clone();
        }
        for pr in &observation.linked_prs {
            if let Some(existing) = self.pr_to_task.get(pr)
                && self.tasks.contains_key(existing)
            {
                return existing.clone();
            }
        }
        observation.task_id.clone()
    }

    fn enforce_retention(&mut self, now: &Timestamp, config: OutcomeMetricsConfig) {
        let expired: Vec<String> = self
            .tasks
            .iter()
            .filter(|(_, task)| {
                task.outcome != TaskOutcome::Pending
                    && elapsed_seconds(&task.last_observed_at, now)
                        .is_some_and(|age| age > config.window_secs)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.tasks.remove(&id);
            self.evicted_tasks = self.evicted_tasks.saturating_add(1);
        }

        if self.tasks.len() > config.max_tasks {
            let overflow = self.tasks.len().saturating_sub(config.max_tasks);
            let mut ordered: Vec<(bool, Timestamp, String)> = self
                .tasks
                .iter()
                .map(|(id, task)| {
                    (
                        task.outcome == TaskOutcome::Pending,
                        task.last_observed_at.clone(),
                        id.clone(),
                    )
                })
                .collect();
            ordered.sort();
            for (_, _, id) in ordered.into_iter().take(overflow) {
                self.tasks.remove(&id);
                self.evicted_tasks = self.evicted_tasks.saturating_add(1);
            }
        }

        let live_ids: BTreeSet<&String> = self.tasks.keys().collect();
        self.pr_to_task
            .retain(|_, task_id| live_ids.contains(task_id));
    }
}

fn apply_task_observation(
    record: &mut TaskRecord,
    obs: &TaskObservation,
    now: &Timestamp,
    max_attempts: usize,
) {
    if now > &record.last_observed_at {
        record.last_observed_at = now.clone();
    }
    if let Some(class) = obs.task_class
        && (class != TaskClass::Unknown || record.task_class == TaskClass::Unknown)
        && (record.task_class == TaskClass::Unknown || class == TaskClass::IncidentFix)
    {
        record.task_class = class;
    }
    for pr in &obs.linked_prs {
        record.linked_prs.insert(pr.clone());
    }
    if let Some(version) = &obs.version
        && is_valid_semver(version)
    {
        record.versions.insert(version.clone());
    }
    record.manual_review |= obs.manual_review;
    record.automated_merge |= obs.automated_merge;
    for (id, kind) in &obs.human_interventions {
        record.human_interventions.insert(id.clone(), *kind);
    }
    if record.first_ci_outcome.is_none()
        && let Some(head) = &obs.first_ci_head_sha
    {
        match &record.first_ci_head_sha {
            None => {
                record.first_ci_head_sha = Some(head.clone());
                record.first_ci_outcome = obs.first_ci_outcome;
            }
            Some(first_head) if first_head == head => {
                if let Some(ci_outcome) = obs.first_ci_outcome {
                    record.first_ci_outcome = Some(ci_outcome);
                }
            }
            Some(_) => {}
        }
    }
    for attempt_obs in &obs.attempts {
        apply_attempt_observation(record, attempt_obs, now, max_attempts);
    }
    apply_task_outcome_transition(record, obs.outcome, now);
}

fn apply_attempt_observation(
    record: &mut TaskRecord,
    obs: &AttemptObservation,
    now: &Timestamp,
    max_attempts: usize,
) {
    if !record.attempts.contains_key(&obs.attempt_id) && record.attempts.len() >= max_attempts {
        record.attempts_truncated = true;
        return;
    }
    let attempt = record
        .attempts
        .entry(obs.attempt_id.clone())
        .or_insert_with(|| AttemptRecord {
            attempt_id: obs.attempt_id.clone(),
            workflow: obs.workflow.clone(),
            step: obs.step.clone(),
            profile_name: obs.profile_name.clone(),
            harness: obs.harness.clone(),
            model: obs.model.clone(),
            provider_pool: obs.provider_pool.clone(),
            version: obs.version.clone().filter(|v| is_valid_semver(v)),
            started_at: now.clone(),
            last_seen_at: now.clone(),
            ended_at: None,
            elapsed_seconds: 0,
            is_retry: obs.is_retry,
            outcome: obs.outcome,
            token_usage: None,
            seen_usage_event_ids: BTreeSet::new(),
        });
    if attempt.workflow.is_none() {
        attempt.workflow.clone_from(&obs.workflow);
    }
    if attempt.profile_name.is_none() {
        attempt.profile_name.clone_from(&obs.profile_name);
    }
    if attempt.harness.is_none() {
        attempt.harness.clone_from(&obs.harness);
    }
    if attempt.model.is_none() {
        attempt.model.clone_from(&obs.model);
    }
    if attempt.provider_pool.is_none() {
        attempt.provider_pool.clone_from(&obs.provider_pool);
    }
    if let Some(version) = &obs.version
        && is_valid_semver(version)
    {
        if attempt.version.is_none() {
            attempt.version = Some(version.clone());
        }
        record.versions.insert(version.clone());
    }
    attempt.is_retry |= obs.is_retry;
    if attempt.ended_at.is_none() && now > &attempt.last_seen_at {
        attempt.last_seen_at = now.clone();
        attempt.elapsed_seconds =
            elapsed_seconds(&attempt.started_at, &attempt.last_seen_at).unwrap_or(0);
    }
    if attempt.outcome == AttemptOutcome::Running && obs.outcome != AttemptOutcome::Running {
        attempt.outcome = obs.outcome;
        attempt.ended_at = Some(now.clone());
        attempt.last_seen_at = now.clone();
        attempt.elapsed_seconds =
            elapsed_seconds(&attempt.started_at, &attempt.last_seen_at).unwrap_or(0);
    }
    for (event_id, usage) in &obs.usage_events {
        if usage.validate().is_ok() && attempt.seen_usage_event_ids.insert(event_id.clone()) {
            attempt.token_usage = Some(
                attempt
                    .token_usage
                    .map_or(*usage, |existing| existing.saturating_add(*usage)),
            );
        }
    }
}

fn apply_task_outcome_transition(
    record: &mut TaskRecord,
    observed: Option<TaskOutcome>,
    now: &Timestamp,
) {
    let Some(next) = observed else { return };
    match (record.outcome, next) {
        (TaskOutcome::Merged, _)
        | (TaskOutcome::Pending, TaskOutcome::Pending)
        | (TaskOutcome::Abandoned, TaskOutcome::Abandoned) => {}
        (_, TaskOutcome::Merged) => {
            record.outcome = TaskOutcome::Merged;
            record.terminal_at = Some(now.clone());
            for attempt in record.attempts.values_mut() {
                if attempt.outcome == AttemptOutcome::Running {
                    attempt.outcome = AttemptOutcome::Succeeded;
                    attempt.ended_at = Some(now.clone());
                    attempt.last_seen_at = now.clone();
                    attempt.elapsed_seconds =
                        elapsed_seconds(&attempt.started_at, &attempt.last_seen_at).unwrap_or(0);
                }
            }
        }
        (TaskOutcome::Pending, TaskOutcome::Abandoned) => {
            record.outcome = TaskOutcome::Abandoned;
            record.terminal_at = Some(now.clone());
            for attempt in record.attempts.values_mut() {
                if attempt.outcome == AttemptOutcome::Running {
                    attempt.outcome = AttemptOutcome::Abandoned;
                    attempt.ended_at = Some(now.clone());
                    attempt.last_seen_at = now.clone();
                    attempt.elapsed_seconds =
                        elapsed_seconds(&attempt.started_at, &attempt.last_seen_at).unwrap_or(0);
                }
            }
        }
        (TaskOutcome::Abandoned, TaskOutcome::Pending) => {
            record.outcome = TaskOutcome::Pending;
            record.terminal_at = None;
        }
    }
}
