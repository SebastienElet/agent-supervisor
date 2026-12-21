use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::IncidentState;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct IncidentMetrics {
    pub distinct_incidents: usize,
    pub occurrences: usize,
    pub blocked_seconds: u64,
    pub post_deployment_recurrences: usize,
    pub by_version: BTreeMap<String, VersionMetrics>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct VersionMetrics {
    pub distinct_incidents: usize,
    pub occurrences: usize,
    pub tasks: usize,
    pub incidents_per_100_tasks: Option<f64>,
}

impl IncidentState {
    pub fn record_task(&mut self, task: &str, version: &str) {
        if super::memory::version(version).is_some() {
            self.tasks_by_version
                .entry(version.to_owned())
                .or_default()
                .insert(super::digest(task));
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
            post_deployment_recurrences: self
                .incidents
                .values()
                .filter(|incident| incident.is_recurrence())
                .count(),
            by_version: BTreeMap::new(),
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
            metrics.by_version.insert(
                version.clone(),
                VersionMetrics {
                    distinct_incidents: incidents
                        .iter()
                        .map(|incident| &incident.fingerprint)
                        .collect::<BTreeSet<_>>()
                        .len(),
                    occurrences: incidents.len(),
                    tasks: count,
                    incidents_per_100_tasks: rate,
                },
            );
        }
        metrics
    }
}
