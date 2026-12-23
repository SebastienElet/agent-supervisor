use std::fmt::Write as _;

use super::pipeline::PipelineRow;
use agent_supervisor_store::{
    incidents::{Incident, Publication},
    store::MachineState,
};

pub(super) fn rows(state: Option<&MachineState>) -> Vec<PipelineRow> {
    state
        .into_iter()
        .flat_map(|state| state.planning().incidents.incidents.values())
        .filter(|incident| !incident.resolved)
        .map(row)
        .collect()
}

fn row(incident: &Incident) -> PipelineRow {
    let mut links: Vec<_> = incident
        .target
        .as_ref()
        .zip(incident.receipt.as_ref())
        .map(|(repo, receipt)| format!("https://github.com/{repo}/issues/{}", receipt.issue))
        .into_iter()
        .collect();
    links.extend(incident.history.iter().map(|lead| {
        format!(
            "https://github.com/{}/pull/{}",
            lead.fix.repository, lead.fix.pull_request
        )
    }));
    let mut history = String::new();
    for lead in &incident.history {
        let _ = write!(
            history,
            "\nLocal history: {:?}; merged fix {}#{}; regression test {}; scope {:?}; fixed version {}. Verify applicability against installed version {} before escalation.",
            lead.assessment,
            lead.fix.repository,
            lead.fix.pull_request,
            lead.fix.regression_test,
            lead.fix.scope,
            lead.fix.fixed_version,
            incident.harness_version
        );
    }
    let short_id = if incident.id.chars().count() > 12 {
        format!("INC {}", incident.id.chars().take(8).collect::<String>())
    } else {
        incident.id.clone()
    };
    PipelineRow {
        title: format!("Incident · {:?}", incident.evidence.class()),
        short_title: Some(format!("{short_id} · {:?}", incident.evidence.class())),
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
            "Incident      {}\nTask          {}\nStep          {}\nHarness       {}\nAttempts      {}\nObservable    {}\nBlocked       {}s\nPublication   {:?}\nArbitration: inspect the agent and qualify the observable fact with `agent-supervisor incidents qualify {} <evidence>`. Allowed evidence: start-unverified, missing-pull-request, infrastructure-unavailable, regression-failed. Unknown evidence suspends publication. Fixes require a regression test and human review; automatic approval and merge are disabled.",
            incident.id,
            incident.task,
            incident.step,
            incident.harness_version,
            incident.attempts,
            incident.evidence.fact(),
            incident.blocked_seconds,
            incident.publication,
            incident.id
        ) + &history,
        links,
        terminal_id: incident.task.strip_prefix("herdr:").map(str::to_owned),
        work_id: Some(incident.task.clone()),
        repository: incident.target.as_ref().map(ToString::to_string),
        age_secs: (incident.blocked_seconds > 0).then_some(incident.blocked_seconds),
        priority_label: Some("!".to_owned()),
        badge_hint: Some(
            match incident.publication {
                Publication::Arbitration => "ARBIT",
                Publication::Suspended => "SUSP",
                Publication::Local => "LOCAL",
                Publication::Published => "PUB",
            }
            .to_owned(),
        ),
        ..PipelineRow::default()
    }
}
