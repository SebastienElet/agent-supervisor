use std::fmt::Write as _;

use agent_supervisor_collect::github::GithubRepo;
use agent_supervisor_domain::RepositoryId;
use agent_supervisor_forge::incidents::IssueForge;
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_store::incidents::{
    Action, Classification, Evidence, FixAssessment, Incident, IncidentState, Intent, Publication,
    PublicationConfig, version,
};

use crate::plan::PlanPolicy;

fn target_observed(target: &RepositoryId, policy: &PlanPolicy) -> bool {
    policy.repositories.iter().any(|(repo, rule)| {
        repo.as_str().eq_ignore_ascii_case(target.as_str())
            && rule.policy == RepositoryPolicy::Observe
    })
}

fn authorize_target(
    target: &RepositoryId,
    policy: &PlanPolicy,
    has_pending: bool,
) -> Result<(), String> {
    GithubRepo::from_repository_id(target)
        .map_err(|_| "Incident target must be a GitHub OWNER/REPO")?;
    if target_observed(target, policy) {
        return Err(if has_pending {
            "Pending publication target policy is observe; writes are disabled; arbitration required"
        } else {
            "Incident target policy is observe; publication writes are disabled"
        }
        .into());
    }
    Ok(())
}

fn permitted(incident: &Incident, config: &PublicationConfig, policy: &PlanPolicy) -> bool {
    incident.source.as_ref().is_some_and(|source| {
        config.allowed_sources.contains(source)
            && policy
                .repositories
                .get(source)
                .is_some_and(|rule| rule.policy != RepositoryPolicy::Observe)
    })
}

fn sanitized(incident: &Incident) -> bool {
    incident.id.len() == 64
        && incident.id.bytes().all(|b| b.is_ascii_hexdigit())
        && incident.fingerprint.len() == 64
        && incident.fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
        && incident.evidence != Evidence::Unknown
        && incident.filtered_errors == [incident.evidence.fact()]
        && incident.harness_version.split('.').count() == 3
        && incident
            .harness_version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn body(incident: &Incident, frequency: usize, seconds: u64, target: &RepositoryId) -> String {
    let (expected, repro, hypothesis, fix, regression) = match incident.evidence {
        Evidence::StartUnverified => (
            "A submitted execution produces a verified agent start.",
            "Submit a workflow step to a neutral fake agent that never acknowledges its start; restart the supervisor.",
            "Delivery confirmation may precede the effective agent start.",
            "Reconcile the existing session and require observable start evidence.",
            "An unacknowledged start remains blocked across restart without a duplicate session.",
        ),
        Evidence::MissingPullRequest => (
            "A completed execution that expects a pull request produces one.",
            "Complete a neutral workflow step configured to expect a pull request without creating one.",
            "Completion may be accepted before checking the expected artifact.",
            "Verify the expected pull request before confirming completion.",
            "Completion without the expected pull request requires human intervention.",
        ),
        Evidence::Unknown
        | Evidence::InfrastructureUnavailable
        | Evidence::RegressionFailed
        | Evidence::FixBlocked => (
            "The workflow advances when its prerequisites are available.",
            "Reproduce the qualified failure with neutral fixtures in an isolated environment.",
            "A prerequisite or regression prevents progress; human diagnosis is required.",
            "Restore the prerequisite or correct the regression after human diagnosis.",
            "Exercise the qualified failure and successful recovery with neutral fixtures.",
        ),
    };
    let arbitration = if incident.parent.is_some() {
        "\nFix blocked: arbitration required. Enrich this issue; do not create a successor issue.\n"
    } else {
        ""
    };
    let mut history = String::new();
    for lead in &incident.history {
        if &lead.fix.repository == target
            && lead.assessment == FixAssessment::PossibleRecurrence
            && lead.fix.pull_request > 0
            && version(&lead.fix.fixed_version).is_some()
        {
            let _ = writeln!(
                history,
                "Previous validated fix: PR #{}; fixed version {}. Installed version {}: possible recurrence; verify scope and regression before escalation.",
                lead.fix.pull_request, lead.fix.fixed_version, incident.harness_version
            );
        }
    }
    format!(
        "<!-- supervisor-incident-loop -->\n<!-- supervisor-fingerprint:{} -->\n\n## Expected\n{expected}\n\n## Observed\n{}\nHarness version: {}\nAttempts: {}\n\n## Minimal repro\n{repro}\n\n## Hypothesis\n{hypothesis}\n\n## Proposed fix\n{fix}\n\n## Regression test\n{regression}\n\n## Frequency and time lost\nOccurrences: {frequency}\nCumulative blocked seconds: {seconds}\n\nHuman review and a passing regression test are required. Automatic approval and merge are disabled.\n{arbitration}{history}",
        incident.fingerprint,
        incident.evidence.fact(),
        incident.harness_version,
        incident.attempts
    )
}

/// # Errors
/// Stops on discovery, journal persistence, or forge failures; pending intents are recovered first.
pub fn publish(
    state: &mut IncidentState,
    config: &PublicationConfig,
    policy: &PlanPolicy,
    forge: &dyn IssueForge,
    checkpoint: &mut dyn FnMut(&IncidentState) -> Result<(), String>,
) -> Result<(), String> {
    let pending: Vec<_> = state
        .intents
        .iter()
        .filter(|(_, i)| i.result.is_none())
        .map(|(key, _)| key.clone())
        .collect();
    authorize_target(&config.target, policy, !pending.is_empty())?;
    for key in pending {
        execute(state, &key, config, policy, forge, checkpoint)?;
        if state.intents.get(&key).is_some_and(|i| i.result.is_none()) {
            return Ok(());
        }
    }
    let ids: Vec<_> = state.incidents.keys().cloned().collect();
    for id in ids {
        let Some(incident) = state.incidents.get(&id) else {
            continue;
        };
        if incident.receipt.is_some() || !permitted(incident, config, policy) {
            continue;
        }
        if !sanitized(incident) {
            if let Some(incident) = state.incidents.get_mut(&id) {
                incident.publication = Publication::Suspended;
            }
            checkpoint(state)?;
            continue;
        }
        if incident.evidence.class() != Classification::Harness && incident.parent.is_none() {
            continue;
        }
        let issue = if let Some(parent) = &incident.parent {
            let original = state
                .incidents
                .get(parent)
                .ok_or("Missing original incident")?;
            if original.target.as_ref() != Some(&config.target) {
                return Err("Original issue target differs; arbitration required".into());
            }
            Some(
                original
                    .receipt
                    .as_ref()
                    .ok_or("Original issue is unpublished; arbitration required")?
                    .issue,
            )
        } else {
            forge.find_open(&config.target, &incident.fingerprint)?
        };
        let root_id = incident.parent.as_ref().unwrap_or(&id);
        let root = state
            .incidents
            .get(root_id)
            .ok_or("Missing original incident")?;
        let group: Vec<_> = state
            .incidents
            .values()
            .filter(|other| {
                (other.fingerprint == root.fingerprint || other.parent.as_ref() == Some(root_id))
                    && permitted(other, config, policy)
                    && (other
                        .target
                        .as_ref()
                        .is_none_or(|target| target == &config.target))
                    && (other.receipt.is_some() || other.id == id)
            })
            .collect();
        let seconds = group
            .iter()
            .fold(0_u64, |sum, i| sum.saturating_add(i.blocked_seconds));
        let marker = format!("<!-- supervisor-incident:{id}:publish -->");
        let intent = Intent {
            incident_id: id.clone(),
            action: if issue.is_some() {
                Action::Append
            } else {
                Action::Create
            },
            target: config.target.clone(),
            issue,
            marker: marker.clone(),
            body: format!(
                "{}{marker}\n",
                body(incident, group.len(), seconds, &config.target)
            ),
            frequency: group.len(),
            attempts: incident.attempts,
            blocked_seconds: seconds,
            result: None,
        };
        state.intents.insert(id.clone(), intent);
        checkpoint(state)?;
        execute(state, &id, config, policy, forge, checkpoint)?;
    }
    Ok(())
}

fn execute(
    state: &mut IncidentState,
    key: &str,
    config: &PublicationConfig,
    policy: &PlanPolicy,
    forge: &dyn IssueForge,
    checkpoint: &mut dyn FnMut(&IncidentState) -> Result<(), String>,
) -> Result<(), String> {
    let intent = state.intents.get(key).ok_or("Missing intent")?.clone();
    let incident = state
        .incidents
        .get(&intent.incident_id)
        .ok_or("Missing incident")?;
    if intent.target != config.target
        || target_observed(&intent.target, policy)
        || !permitted(incident, config, policy)
    {
        return Err("Pending publication no longer authorized; arbitration required".into());
    }
    let marker = format!("<!-- supervisor-incident:{}:publish -->", incident.id);
    let mut frozen = incident.clone();
    frozen.attempts = intent.attempts;
    let expected_body = format!(
        "{}{marker}\n",
        body(
            &frozen,
            intent.frequency,
            intent.blocked_seconds,
            &intent.target
        )
    );
    if !sanitized(incident) || intent.marker != marker || intent.body != expected_body {
        if let Some(incident) = state.incidents.get_mut(&intent.incident_id) {
            incident.publication = Publication::Suspended;
        }
        checkpoint(state)?;
        return Ok(());
    }
    let receipt = match forge.find_marker(&intent.target, &intent.marker, intent.issue)? {
        Some(existing) => existing,
        None => forge.write(&intent)?,
    };
    if receipt.issue == 0
        || receipt.revision.is_empty()
        || intent.issue.is_some_and(|issue| issue != receipt.issue)
    {
        return Err("Invalid publication confirmation".into());
    }
    if let Some(incident) = state.incidents.get_mut(&intent.incident_id) {
        incident.receipt = Some(receipt.clone());
        incident.target = Some(intent.target);
        incident.publication = if incident.parent.is_some() {
            Publication::Arbitration
        } else {
            Publication::Published
        };
    }
    if let Some(intent) = state.intents.get_mut(key) {
        intent.result = Some(receipt);
    }
    checkpoint(state)
}
