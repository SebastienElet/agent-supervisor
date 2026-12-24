use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{is_valid_build_id, normalize_build_id};
use serde::Serialize;

use super::IncidentState;

pub const DEFAULT_MAX_OBSERVATION_GAP_SECS: u64 = 10 * 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IncidentTimeDefinition {
    pub basis: &'static str,
    pub max_observation_gap_seconds: u64,
    pub blocked_seconds: &'static str,
    pub unobserved_gap_seconds: &'static str,
    pub elapsed_seconds: &'static str,
}

impl Default for IncidentTimeDefinition {
    fn default() -> Self {
        Self {
            basis: "observed_blocked_time",
            max_observation_gap_seconds: DEFAULT_MAX_OBSERVATION_GAP_SECS,
            blocked_seconds: "sum of confirmed blocked intervals between consecutive blocked polls within max_observation_gap_seconds; stops at the last confirmed blocked observation and never extrapolates across unobserved gaps or recovery",
            unobserved_gap_seconds: "sum of polling gaps exceeding max_observation_gap_seconds before a continued blocked observation or observed recovery (missing coverage, not confirmed blockage)",
            elapsed_seconds: "wall-clock span from first_seen to last_seen across incidents, including unobserved gaps and the final recovery poll interval",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct IncidentMetrics {
    pub distinct_incidents: usize,
    pub occurrences: usize,
    pub blocked_seconds: u64,
    pub unobserved_gap_seconds: u64,
    pub unobserved_gaps: usize,
    pub elapsed_seconds: u64,
    pub time_definition: IncidentTimeDefinition,
    pub post_deployment_recurrences: usize,
    pub by_version: BTreeMap<String, VersionMetrics>,
    pub by_build: Vec<BuildMetrics>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct VersionMetrics {
    pub distinct_incidents: usize,
    pub occurrences: usize,
    pub tasks: usize,
    pub incidents_per_100_tasks: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct BuildMetrics {
    pub version: String,
    pub build_id: Option<String>,
    pub distinct_incidents: usize,
    pub occurrences: usize,
    pub tasks: usize,
    pub incidents_per_100_tasks: Option<f64>,
}

fn build_key(version: &str, build_id: Option<&str>) -> String {
    build_id.map_or_else(|| version.to_owned(), |build| format!("{version}+{build}"))
}

fn parse_build_key(key: &str) -> Option<(String, Option<String>)> {
    if let Some((version, build_id)) = key.split_once('+') {
        if super::memory::version(version).is_some() && is_valid_build_id(build_id) {
            Some((version.to_owned(), Some(build_id.to_owned())))
        } else {
            None
        }
    } else if super::memory::version(key).is_some() {
        Some((key.to_owned(), None))
    } else {
        None
    }
}

impl IncidentState {
    pub fn record_task(&mut self, task: &str, version: &str) {
        self.record_task_for_build(task, version, None);
    }

    pub fn record_task_for_build(&mut self, task: &str, version: &str, build_id: Option<&str>) {
        if super::memory::version(version).is_some() {
            let task_digest = super::digest(task);
            self.tasks_by_version
                .entry(version.to_owned())
                .or_default()
                .insert(task_digest.clone());
            let normalized = build_id.and_then(normalize_build_id);
            self.tasks_by_build
                .entry(build_key(version, normalized.as_deref()))
                .or_default()
                .insert(task_digest);
        }
    }

    #[must_use]
    pub fn metrics(&self) -> IncidentMetrics {
        let mut metrics = IncidentMetrics {
            distinct_incidents: self
                .incidents
                .values()
                .map(|incident| &incident.fingerprint)
                .collect::<BTreeSet<_>>()
                .len(),
            occurrences: self.incidents.len(),
            blocked_seconds: self.incidents.values().fold(0_u64, |sum, incident| {
                sum.saturating_add(incident.blocked_seconds)
            }),
            unobserved_gap_seconds: self.incidents.values().fold(0_u64, |sum, incident| {
                sum.saturating_add(incident.unobserved_gap_seconds)
            }),
            unobserved_gaps: self.incidents.values().fold(0_usize, |sum, incident| {
                sum.saturating_add(incident.unobserved_gaps)
            }),
            elapsed_seconds: self.incidents.values().fold(0_u64, |sum, incident| {
                sum.saturating_add(incident.elapsed_seconds())
            }),
            time_definition: IncidentTimeDefinition::default(),
            post_deployment_recurrences: self
                .incidents
                .values()
                .filter(|incident| incident.is_recurrence())
                .count(),
            by_version: BTreeMap::new(),
            by_build: Vec::new(),
        };
        let versions: BTreeSet<_> = self
            .tasks_by_version
            .keys()
            .chain(
                self.incidents
                    .values()
                    .map(|incident| &incident.harness_version),
            )
            .filter(|version| super::memory::version(version).is_some())
            .collect();
        for version in versions {
            let incidents: Vec<_> = self
                .incidents
                .values()
                .filter(|incident| &incident.harness_version == version)
                .collect();
            let tasks = self.tasks_by_version.get(version);
            metrics
                .by_version
                .insert(version.clone(), compute_version_metrics(&incidents, tasks));
        }

        let builds: BTreeSet<(String, Option<String>)> = self
            .tasks_by_build
            .keys()
            .filter_map(|key| parse_build_key(key))
            .chain(
                self.incidents
                    .values()
                    .filter(|incident| super::memory::version(&incident.harness_version).is_some())
                    .map(|incident| {
                        (
                            incident.harness_version.clone(),
                            incident
                                .harness_build_id
                                .as_deref()
                                .and_then(normalize_build_id),
                        )
                    }),
            )
            .collect();
        for (version, build_id) in builds {
            let incidents: Vec<_> = self
                .incidents
                .values()
                .filter(|incident| {
                    incident.harness_version == version
                        && incident
                            .harness_build_id
                            .as_deref()
                            .and_then(normalize_build_id)
                            == build_id
                })
                .collect();
            let tasks = self
                .tasks_by_build
                .get(&build_key(&version, build_id.as_deref()));
            let group = compute_version_metrics(&incidents, tasks);
            metrics.by_build.push(BuildMetrics {
                version,
                build_id,
                distinct_incidents: group.distinct_incidents,
                occurrences: group.occurrences,
                tasks: group.tasks,
                incidents_per_100_tasks: group.incidents_per_100_tasks,
            });
        }
        metrics
    }
}

fn compute_version_metrics(
    incidents: &[&super::Incident],
    tasks: Option<&BTreeSet<String>>,
) -> VersionMetrics {
    let observed: Vec<_> = incidents
        .iter()
        .filter(|incident| {
            tasks.is_some_and(|tasks| tasks.contains(&super::digest(&incident.task)))
        })
        .collect();
    let count = tasks.map_or(0, BTreeSet::len);
    #[expect(
        clippy::cast_precision_loss,
        reason = "telemetry ratios are approximate floating point measurements"
    )]
    let rate = (count > 0).then(|| {
        (observed
            .iter()
            .map(|incident| &incident.fingerprint)
            .collect::<BTreeSet<_>>()
            .len() as f64)
            * 100.0
            / count as f64
    });
    VersionMetrics {
        distinct_incidents: incidents
            .iter()
            .map(|incident| &incident.fingerprint)
            .collect::<BTreeSet<_>>()
            .len(),
        occurrences: incidents.len(),
        tasks: count,
        incidents_per_100_tasks: rate,
    }
}
