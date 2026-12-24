mod memory;
mod metrics;
mod model;
use agent_supervisor_domain::{RepositoryId, Timestamp};

use crate::claims::elapsed_seconds;
pub use memory::{FixAssessment, FixLead, FixScope, ValidatedFix, version};
pub use metrics::{
    BuildMetrics, DEFAULT_MAX_OBSERVATION_GAP_SECS, IncidentMetrics, IncidentTimeDefinition,
    VersionMetrics,
};
pub use model::*;

#[must_use]
pub fn fingerprint(component: &str, step: &str, error: &str) -> String {
    digest(&format!(
        "{}\0{}\0{}",
        normalize(component),
        normalize(step),
        normalize(error)
    ))
}

fn normalize(value: &str) -> String {
    value
        .split_whitespace()
        .map(|word| {
            if word.contains(['/', '\\', ':', '=']) || word.chars().any(|c| c.is_ascii_digit()) {
                "<variable>".to_owned()
            } else {
                word.trim_matches(|c: char| !c.is_ascii_alphabetic())
                    .to_ascii_lowercase()
            }
        })
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn digest(value: &str) -> String {
    use std::fmt::Write as _;
    agent_supervisor_domain::sha256(value.as_bytes())
        .iter()
        .fold(String::new(), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

impl IncidentState {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            incidents: std::collections::BTreeMap::new(),
            active: std::collections::BTreeMap::new(),
            intents: std::collections::BTreeMap::new(),
            fix_work: std::collections::BTreeMap::new(),
            fixes: std::collections::BTreeMap::new(),
            tasks_by_version: std::collections::BTreeMap::new(),
            tasks_by_build: std::collections::BTreeMap::new(),
        }
    }

    /// # Errors
    /// Refuses a regressing clock before changing runtime state.
    pub fn observe(&mut self, observations: &[Observation], now: &Timestamp) -> Result<(), String> {
        if self
            .incidents
            .values()
            .any(|incident| &incident.last_seen > now)
        {
            return Err("Incident clock regressed".into());
        }
        for observation in observations {
            let build_id = observation
                .harness_build_id
                .as_deref()
                .and_then(agent_supervisor_domain::normalize_build_id);
            self.record_task_for_build(
                &observation.task,
                &observation.harness_version,
                build_id.as_deref(),
            );
            let build_changed = self
                .active
                .get(&observation.task)
                .and_then(|id| self.incidents.get(id))
                .is_some_and(|incident| {
                    incident.harness_version != observation.harness_version
                        || incident
                            .harness_build_id
                            .as_deref()
                            .and_then(agent_supervisor_domain::normalize_build_id)
                            != build_id
                });
            if !observation.blocked || observation.wait.is_some() {
                self.resolve(&observation.task, now);
                continue;
            }
            if build_changed {
                self.close_for_build_change(&observation.task, now);
            }
            if self.update_active_incident(observation, now)? {
                continue;
            }
            self.open_incident(observation, build_id, now);
        }
        Ok(())
    }

    fn update_active_incident(
        &mut self,
        observation: &Observation,
        now: &Timestamp,
    ) -> Result<bool, String> {
        let Some(id) = self.active.get(&observation.task).cloned() else {
            return Ok(false);
        };
        let has_intent = self.intents.values().any(|intent| intent.incident_id == id);
        let Some(incident) = self.incidents.get_mut(&id) else {
            return Ok(false);
        };
        record_blocked_step(incident, now, DEFAULT_MAX_OBSERVATION_GAP_SECS);
        incident.attempts = incident.attempts.max(observation.attempts);
        if incident.source.is_none() && observation.source.is_some() && !has_intent {
            incident.source.clone_from(&observation.source);
        }
        if incident.evidence == Evidence::Unknown
            && observation.evidence != Evidence::Unknown
            && !has_intent
        {
            incident.evidence = observation.evidence;
            incident.filtered_errors = vec![observation.evidence.fact().into()];
            incident.fingerprint = fingerprint(
                observation.evidence.component(),
                &incident.step,
                observation.evidence.fact(),
            );
            self.refresh_history(&id);
            let incident = self.incidents.get_mut(&id).ok_or("Missing incident")?;
            incident.publication = if incident.parent.is_some() {
                Publication::Arbitration
            } else {
                Publication::Local
            };
        }
        Ok(true)
    }

    fn open_incident(
        &mut self,
        observation: &Observation,
        build_id: Option<String>,
        now: &Timestamp,
    ) {
        let id = build_id.as_deref().map_or_else(
            || {
                digest(&format!(
                    "{}\0{}\0{}\0{now}",
                    observation.task, observation.epoch, observation.harness_version
                ))
            },
            |build| {
                digest(&format!(
                    "{}\0{}\0{}\0{build}\0{now}",
                    observation.task, observation.epoch, observation.harness_version
                ))
            },
        );
        self.active.insert(observation.task.clone(), id.clone());
        let parent = self.fix_work.get(&observation.task).cloned();
        let evidence = if parent.is_some() && observation.evidence == Evidence::Unknown {
            Evidence::FixBlocked
        } else {
            observation.evidence
        };
        let mut qualified = observation.clone();
        qualified.evidence = evidence;
        let history = self.consult(&qualified, now);
        self.incidents
            .entry(id.clone())
            .or_insert_with(|| Incident {
                id,
                task: observation.task.clone(),
                source: observation.source.clone(),
                step: observation.step.clone(),
                harness_version: observation.harness_version.clone(),
                harness_build_id: build_id,
                attempts: observation.attempts,
                evidence,
                filtered_errors: vec![evidence.fact().into()],
                fingerprint: fingerprint(evidence.component(), &observation.step, evidence.fact()),
                first_seen: now.clone(),
                last_seen: now.clone(),
                blocked_seconds: 0,
                unobserved_gap_seconds: 0,
                unobserved_gaps: 0,
                resolved: false,
                parent: parent.clone(),
                publication: if parent.is_some() || evidence == Evidence::Unknown {
                    Publication::Arbitration
                } else {
                    Publication::Local
                },
                receipt: None,
                target: None,
                history,
            });
    }

    pub fn resolve(&mut self, task: &str, now: &Timestamp) {
        if let Some(id) = self.active.remove(task)
            && let Some(incident) = self.incidents.get_mut(&id)
        {
            record_recovery_step(incident, now, DEFAULT_MAX_OBSERVATION_GAP_SECS);
        }
    }

    fn close_for_build_change(&mut self, task: &str, now: &Timestamp) {
        if let Some(id) = self.active.remove(task)
            && let Some(incident) = self.incidents.get_mut(&id)
        {
            record_blocked_step(incident, now, DEFAULT_MAX_OBSERVATION_GAP_SECS);
            incident.resolved = true;
        }
    }

    /// # Errors
    /// Refuses missing or unpublished originals, invalid work keys and conflicting bindings.
    pub fn bind_fix(&mut self, id: &str, work: &str) -> Result<(), String> {
        let incident = self.incidents.get(id).ok_or("Unknown incident")?;
        if incident.receipt.is_none() || incident.parent.is_some() {
            return Err("Fix work must reference a published original incident".into());
        }
        let (repository, number) = work
            .rsplit_once('#')
            .ok_or("Fix work requires OWNER/REPO#NUMBER")?;
        let repository = RepositoryId::parse(repository).map_err(|_| "Invalid fix repository")?;
        validate_repository(&repository)?;
        if number.starts_with('0') || !number.parse::<u64>().is_ok_and(|number| number > 0) {
            return Err("Invalid fix work number".into());
        }
        if self
            .fix_work
            .get(work)
            .is_some_and(|existing| existing != id)
        {
            return Err("Fix work is already bound to another incident".into());
        }
        self.fix_work.insert(work.to_owned(), id.to_owned());
        Ok(())
    }

    /// # Errors
    /// Refuses unknown incidents and changes to already journaled or published evidence.
    pub fn qualify(&mut self, id: &str, evidence: Evidence) -> Result<(), String> {
        if self.intents.values().any(|intent| intent.incident_id == id) {
            return Err("Journaled evidence cannot be changed".into());
        }
        let incident = self.incidents.get_mut(id).ok_or("Unknown incident")?;
        if incident.receipt.is_some() {
            return Err("Published evidence cannot be changed".into());
        }
        incident.evidence = evidence;
        incident.filtered_errors = vec![evidence.fact().into()];
        incident.fingerprint = fingerprint(evidence.component(), &incident.step, evidence.fact());
        incident.publication = if evidence == Evidence::Unknown || incident.parent.is_some() {
            Publication::Arbitration
        } else {
            Publication::Local
        };
        self.refresh_history(id);
        Ok(())
    }

    #[must_use]
    pub fn filter_incidents(&self, keep: impl Fn(&Incident) -> bool) -> Self {
        let incidents: std::collections::BTreeMap<_, _> = self
            .incidents
            .iter()
            .filter(|(_, incident)| keep(incident))
            .map(|(id, incident)| (id.clone(), incident.clone()))
            .collect();
        let active = self
            .active
            .iter()
            .filter(|(_, id)| incidents.contains_key(*id))
            .map(|(task, id)| (task.clone(), id.clone()))
            .collect();
        let intents = self
            .intents
            .iter()
            .filter(|(_, intent)| incidents.contains_key(&intent.incident_id))
            .map(|(key, intent)| (key.clone(), intent.clone()))
            .collect();
        let fix_work = self
            .fix_work
            .iter()
            .filter(|(_, id)| incidents.contains_key(*id))
            .map(|(work, id)| (work.clone(), id.clone()))
            .collect();
        Self {
            incidents,
            active,
            intents,
            fix_work,
            fixes: self.fixes.clone(),
            tasks_by_version: self.tasks_by_version.clone(),
            tasks_by_build: self.tasks_by_build.clone(),
        }
    }
}

fn record_blocked_step(incident: &mut Incident, now: &Timestamp, max_gap_secs: u64) {
    if let Some(delta) = elapsed_seconds(&incident.last_seen, now)
        && delta > 0
    {
        if delta <= max_gap_secs {
            incident.blocked_seconds = incident.blocked_seconds.saturating_add(delta);
        } else {
            incident.unobserved_gap_seconds = incident.unobserved_gap_seconds.saturating_add(delta);
            incident.unobserved_gaps = incident.unobserved_gaps.saturating_add(1);
        }
        incident.last_seen = now.clone();
    }
}

fn record_recovery_step(incident: &mut Incident, now: &Timestamp, max_gap_secs: u64) {
    if let Some(delta) = elapsed_seconds(&incident.last_seen, now)
        && delta > 0
    {
        if delta > max_gap_secs {
            incident.unobserved_gap_seconds = incident.unobserved_gap_seconds.saturating_add(delta);
            incident.unobserved_gaps = incident.unobserved_gaps.saturating_add(1);
        }
        incident.last_seen = now.clone();
    }
    incident.resolved = true;
}

fn validate_repository(repository: &RepositoryId) -> Result<(), String> {
    if repository.as_str().split('/').count() == 2 {
        Ok(())
    } else {
        Err("Invalid fix repository".into())
    }
}
