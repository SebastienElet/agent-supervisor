use super::pipeline::PipelineRow;
use crate::{
    incidents::{Incident, Publication},
    store::MachineState,
};

pub(super) fn rows(state: Option<&MachineState>) -> Vec<PipelineRow> {
    state
        .into_iter()
        .flat_map(|state| state.planning().incidents.incidents.values())
        .filter(|incident| !incident.resolved || incident.publication != Publication::Published)
        .map(row)
        .collect()
}

fn row(incident: &Incident) -> PipelineRow {
    let links = incident
        .target
        .as_ref()
        .zip(incident.receipt.as_ref())
        .map(|(repo, receipt)| format!("https://github.com/{repo}/issues/{}", receipt.issue))
        .into_iter()
        .collect();
    PipelineRow {
        title: format!("Incident · {:?}", incident.evidence.class()),
        origin: incident.task.clone(),
        status: match incident.publication {
            Publication::Arbitration => "ARBITRATION",
            Publication::Suspended => "SUSPENDED",
            Publication::Local => "LOCAL",
            Publication::Published => "PUBLISHED",
        }
        .into(),
        delivery: "Supervisor incident loop · human review required".into(),
        detail: format!(
            "Incident {}\nTask {}\nStep {}\nHarness {}\nAttempts {}\nObservable fact {}\nBlocked seconds {}\nPublication {:?}\nArbitration: inspect the agent and qualify the observable fact with `agent-supervisor incidents qualify {} <evidence>`. Allowed evidence: start-unverified, missing-pull-request, infrastructure-unavailable, regression-failed. Unknown evidence suspends publication. Fixes require a regression test and human review; automatic approval and merge are disabled.",
            incident.id,
            incident.task,
            incident.step,
            incident.harness_version,
            incident.attempts,
            incident.evidence.fact(),
            incident.blocked_seconds,
            incident.publication,
            incident.id
        ),
        links,
        decision_id: None,
        candidate_id: None,
        terminal_id: incident.task.strip_prefix("herdr:").map(str::to_owned),
        observation: false,
        webhook: false,
    }
}
