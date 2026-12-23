use std::fmt::Write as _;

use agent_supervisor_domain::{NativeEventId, RepositoryId, SafeErrorClass, SessionId};
use agent_supervisor_runtime::{
    loop_detection::{ConfirmedIncidentLink, LoopWarning, LoopWarningKind},
    observations::Observations,
};

use super::pipeline::PipelineRow;

const MAX_DETAIL_EVENTS: usize = 8;

pub(super) fn rows(observations: &Observations) -> Vec<PipelineRow> {
    let Some(report) = observations
        .loop_warnings
        .as_ref()
        .filter(|report| report.enabled)
    else {
        return Vec::new();
    };
    report.active_warnings.iter().map(warning_row).collect()
}

fn warning_row(warning: &LoopWarning) -> PipelineRow {
    let title = match warning.kind {
        LoopWarningKind::RepeatedToolFailure => format!(
            "Loop warning · {} ({})",
            warning.kind.label(),
            warning
                .error_class
                .map_or("unknown", SafeErrorClass::as_str)
        ),
        LoopWarningKind::OscillatingDiff => format!(
            "Loop warning · {} ({} cycles)",
            warning.kind.label(),
            warning.count
        ),
    };

    let target_label = warning
        .task
        .as_deref()
        .or_else(|| warning.session.as_ref().map(SessionId::as_str))
        .unwrap_or(warning.subject_key.as_str());
    let origin = format!("{target_label} · attempt {}", warning.attempt);
    let delivery = if warning.confirmed_incident.is_some() {
        "Warning only · linked incident"
    } else {
        "Warning only · observation mode"
    }
    .to_owned();

    let (detail, links) = build_detail_and_links(warning);

    PipelineRow {
        title,
        origin,
        status: "WARNING".to_owned(),
        delivery,
        detail,
        links,
        decision_id: None,
        candidate_id: None,
        terminal_id: warning.terminal_id.as_ref().map(ToString::to_string),
        work_id: warning.task.clone(),
        repository: warning
            .task
            .as_deref()
            .and_then(super::timeline::repo_from_work_id),
        age_secs: None,
        priority_label: None,
        agent_label: None,
        badge_hint: Some(format!("{}x", warning.count)),
        observation: false,
        webhook: false,
    }
}

fn build_detail_and_links(warning: &LoopWarning) -> (String, Vec<String>) {
    let mut detail = format!(
        "Episode       {}\nSubject       {} (attempt {})",
        short_hex(&warning.episode_id),
        warning.subject_key,
        warning.attempt
    );
    if let Some(task) = &warning.task {
        let _ = write!(detail, "\nTask          {task}");
    }
    if let Some(session) = &warning.session {
        let _ = write!(detail, "\nSession       {session}");
    }
    let _ = write!(detail, "\nPattern       {}", warning.kind.as_str());
    append_pattern_evidence(&mut detail, warning);
    let _ = write!(
        detail,
        "\nFirst seen    {}\nLast seen     {}\nPolicy        Observation warning only; never kills, relaunches, publishes an issue or wakes a bot",
        warning.first_seen, warning.last_seen
    );

    let mut links = Vec::new();
    if let Some(task) = warning.task.as_deref()
        && let Some(url) = task_issue_url(task)
    {
        links.push(url);
    }
    if let Some(incident) = &warning.confirmed_incident {
        append_incident_detail(&mut detail, &mut links, incident);
    }
    (detail, links)
}

fn append_pattern_evidence(detail: &mut String, warning: &LoopWarning) {
    match warning.kind {
        LoopWarningKind::RepeatedToolFailure => {
            let class = warning
                .error_class
                .map_or("unknown", SafeErrorClass::as_str);
            let _ = write!(
                detail,
                "\nError class   {class}\nCount         {} / {} (threshold)",
                warning.count, warning.threshold
            );
            if !warning.evidence_event_ids.is_empty() {
                let shown: Vec<&str> = warning
                    .evidence_event_ids
                    .iter()
                    .take(MAX_DETAIL_EVENTS)
                    .map(NativeEventId::as_str)
                    .collect();
                let _ = write!(detail, "\nEvidence      {}", shown.join(", "));
                let omitted = warning
                    .evidence_event_ids
                    .len()
                    .saturating_sub(MAX_DETAIL_EVENTS);
                if omitted > 0 {
                    let _ = write!(detail, " (+{omitted} more)");
                }
            }
        }
        LoopWarningKind::OscillatingDiff => {
            let _ = write!(
                detail,
                "\nCycles        {} / {} ({} alternating samples)",
                warning.count, warning.threshold, warning.transitions
            );
            if let Some([left, right]) = &warning.alternating_fingerprints {
                let _ = write!(
                    detail,
                    "\nFingerprints  {} <-> {}",
                    short_hex(left),
                    short_hex(right)
                );
            }
            if !warning.recent_fingerprints.is_empty() {
                let sequence: Vec<&str> = warning
                    .recent_fingerprints
                    .iter()
                    .map(|fp| short_hex(fp))
                    .collect();
                let _ = write!(detail, "\nSequence      {}", sequence.join(" -> "));
            }
        }
    }
}

fn append_incident_detail(
    detail: &mut String,
    links: &mut Vec<String>,
    incident: &ConfirmedIncidentLink,
) {
    let _ = write!(
        detail,
        "\nIncident      {}\nFingerprint   {}\nPublication   {:?}",
        incident.incident_id, incident.fingerprint, incident.publication
    );
    for lead in &incident.history {
        let _ = write!(
            detail,
            "\nFix lead      {:?}; merged fix {}#{}; regression test {}; scope {:?}; fixed version {}",
            lead.assessment,
            lead.fix.repository,
            lead.fix.pull_request,
            lead.fix.regression_test,
            lead.fix.scope,
            lead.fix.fixed_version
        );
        links.push(format!(
            "https://github.com/{}/pull/{}",
            lead.fix.repository, lead.fix.pull_request
        ));
    }
}

fn task_issue_url(task: &str) -> Option<String> {
    let (repo, number) = task.rsplit_once('#')?;
    RepositoryId::parse(repo).ok()?;
    let number = number.parse::<u64>().ok()?;
    Some(format!("https://github.com/{repo}/issues/{number}"))
}

fn short_hex(value: &str) -> &str {
    value.get(..12).unwrap_or(value)
}
