use serde::{Deserialize, Serialize};

use super::{Classification, Evidence, Incident, IncidentState, Observation};
use agent_supervisor_domain::{RepositoryId, Timestamp};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixScope {
    Harness,
    Repository,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidatedFix {
    pub fingerprint: String,
    pub step: String,
    pub component: String,
    pub source: Option<RepositoryId>,
    pub repository: RepositoryId,
    pub pull_request: u64,
    pub merged_at: Timestamp,
    pub merge_commit: String,
    pub regression_test: String,
    pub scope: FixScope,
    pub fixed_version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixAssessment {
    UpgradeRequired,
    PossibleRecurrence,
    VersionUnknown,
    SimilarBlockage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixLead {
    pub fix: ValidatedFix,
    pub assessment: FixAssessment,
}

#[must_use]
pub fn version(value: &str) -> Option<[u64; 3]> {
    let mut parts = value.split('.');
    let mut parsed = [0; 3];
    for component in &mut parsed {
        let part = parts.next()?;
        if part.is_empty() || (part.len() > 1 && part.starts_with('0')) {
            return None;
        }
        *component = part.parse().ok()?;
        if !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
    }
    parts.next().is_none().then_some(parsed)
}

impl IncidentState {
    /// # Errors
    /// Refuses unqualified originals, conflicting replays and incomplete fix metadata.
    pub fn record_fix(&mut self, id: &str, fix: ValidatedFix) -> Result<(), String> {
        let incident = self.incidents.get(id).ok_or("Unknown incident")?;
        if incident.parent.is_some()
            || incident.evidence.class() != Classification::Harness
            || incident.receipt.is_none()
            || incident.target.as_ref() != Some(&fix.repository)
            || fix.fingerprint != incident.fingerprint
            || fix.component != incident.evidence.component()
            || fix.step != incident.step
            || fix.source != incident.source
        {
            return Err("Fix must match a published original harness incident".into());
        }
        super::validate_repository(&fix.repository)?;
        if fix.pull_request == 0
            || fix.merge_commit.len() != 40
            || !fix
                .merge_commit
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || fix.regression_test.trim().is_empty()
            || fix.regression_test.len() > 512
            || fix.regression_test.chars().any(char::is_control)
            || version(&fix.fixed_version).is_none()
            || (fix.scope == FixScope::Repository && fix.source.is_none())
        {
            return Err("Invalid merged fix metadata".into());
        }
        let key = super::digest(&format!(
            "{}\0{}\0{}",
            fix.fingerprint, fix.repository, fix.pull_request
        ));
        if let Some(existing) = self.fixes.get(&key) {
            return if existing == &fix {
                Ok(())
            } else {
                Err("Conflicting fix metadata; existing memory preserved".into())
            };
        }
        self.fixes.insert(key, fix);
        Ok(())
    }

    #[must_use]
    pub fn consult(&self, observation: &Observation, now: &Timestamp) -> Vec<FixLead> {
        let fingerprint = super::fingerprint(
            observation.evidence.component(),
            &observation.step,
            observation.evidence.fact(),
        );
        self.fixes
            .values()
            .filter(|fix| {
                &fix.merged_at <= now
                    && (fix.scope == FixScope::Harness || fix.source == observation.source)
                    && if observation.evidence == Evidence::Unknown {
                        super::normalize(&fix.step) == super::normalize(&observation.step)
                    } else {
                        fix.fingerprint == fingerprint
                    }
            })
            .map(|fix| FixLead {
                assessment: if observation.evidence == Evidence::Unknown {
                    FixAssessment::SimilarBlockage
                } else {
                    match version(&observation.harness_version).zip(version(&fix.fixed_version)) {
                        Some((installed, fixed)) if installed < fixed => {
                            FixAssessment::UpgradeRequired
                        }
                        Some(_) => FixAssessment::PossibleRecurrence,
                        None => FixAssessment::VersionUnknown,
                    }
                },
                fix: fix.clone(),
            })
            .collect()
    }

    pub(crate) fn refresh_history(&mut self, id: &str) {
        if self.intents.values().any(|intent| intent.incident_id == id) {
            return;
        }
        let Some(incident) = self.incidents.get(id) else {
            return;
        };
        let observation = Observation {
            task: incident.task.clone(),
            epoch: String::new(),
            source: incident.source.clone(),
            step: incident.step.clone(),
            harness_version: incident.harness_version.clone(),
            harness_build_id: incident.harness_build_id.clone(),
            attempts: incident.attempts,
            blocked: !incident.resolved,
            wait: None,
            evidence: incident.evidence,
        };
        let history = self.consult(&observation, &incident.first_seen);
        if let Some(incident) = self.incidents.get_mut(id) {
            incident.history = history;
        }
    }
}

impl Incident {
    #[must_use]
    pub fn is_recurrence(&self) -> bool {
        self.history
            .iter()
            .any(|lead| lead.assessment == FixAssessment::PossibleRecurrence)
    }
}
