use agent_supervisor_domain::{Forge, PullRequestKey};
use agent_supervisor_process::herdr::{AgentSnapshot, AgentStatus};
use agent_supervisor_runtime::{
    observations::Observations,
    projection::{DecisionRow, pr_source},
    run::{BlockedTrackerState, RunError, WorkKey},
};
use agent_supervisor_store::{claims::elapsed_seconds, store::MachineState};

use super::{
    format::{clock_time, human_duration},
    pipeline::{PipelineRow, agent_issue_link, agent_origin},
    timeline,
};

pub(super) fn tracked_agents(
    state: &Result<Option<BlockedTrackerState>, RunError>,
    observations: &Observations,
    decisions: &[DecisionRow],
) -> Vec<PipelineRow> {
    let mut result = Vec::new();
    match state {
        Ok(Some(blocked)) => {
            for (key, tracked) in blocked.works() {
                let WorkKey::HerdrAgent(id) = key else {
                    continue;
                };
                let Some(progress) = &tracked.progress.herdr else {
                    continue;
                };
                if tracked
                    .declared_decision_id
                    .as_ref()
                    .is_some_and(|id| decisions.iter().any(|row| row.id == id.as_str()))
                {
                    continue;
                }
                let is_blocked = progress.status == AgentStatus::Blocked;
                let threshold = observations
                    .blocked_threshold_secs
                    .map_or_else(|| "Unknown (not recorded)".to_owned(), human_duration);
                let age_secs = elapsed_seconds(&tracked.last_progress_at, blocked.updated_at());
                let matched_agent = observations.agents.iter().find(|a| a.terminal_id() == id);
                let work_id = matched_agent
                    .and_then(AgentSnapshot::issue_key)
                    .map(ToString::to_string);
                let repository = work_id.as_deref().and_then(timeline::repo_from_work_id);
                let agent_label = matched_agent
                    .and_then(AgentSnapshot::agent)
                    .map(|name| name.as_str().to_owned());
                result.push(PipelineRow {
                    title: if is_blocked {
                        age_secs.map_or_else(
                            || "Agent · blocked".to_owned(),
                            |seconds| format!("Agent · blocked ({})", human_duration(seconds)),
                        )
                    } else {
                        format!("Agent · {}", progress.status)
                    },
                    origin: agent_origin(id, progress.state_change_seq, observations),
                    status: if is_blocked { "WATCHING" } else { "OBSERVED" }.to_owned(),
                    delivery: "No recorded decision".to_owned(),
                    detail: format!(
                        "Session       herdr · {id} ({})\nLast progress {} · observed {}\nThreshold     {threshold}",
                        progress.status,
                        clock_time(tracked.last_progress_at.as_str()),
                        clock_time(blocked.updated_at().as_str()),
                    ),
                    links: agent_issue_link(id, progress.state_change_seq, observations)
                        .into_iter()
                        .collect(),
                    terminal_id: Some(id.to_string()),
                    work_id,
                    repository,
                    age_secs,
                    agent_label,
                    badge_hint: if is_blocked {
                        age_secs.map(human_duration)
                    } else {
                        None
                    },
                    timestamp: Some(blocked.updated_at().to_string()),
                    observation: !is_blocked,
                    ..PipelineRow::default()
                });
            }
        }
        Ok(None) => {}
        Err(_) => result.push(PipelineRow {
            title: "Blocked tracking unavailable".to_owned(),
            origin: "Supervisor · blocked.json".to_owned(),
            status: "ERROR".to_owned(),
            delivery: "Unknown".to_owned(),
            detail: "Cannot read blocked tracking state (I/O, schema or mode mismatch)".to_owned(),
            badge_hint: Some("ERR".to_owned()),
            ..PipelineRow::default()
        }),
    }
    result
}

pub(super) fn cleanup_rows(state: Option<&MachineState>) -> Vec<PipelineRow> {
    let mut rows: Vec<PipelineRow> = state
        .into_iter()
        .flat_map(MachineState::cleanups)
        .filter_map(|record| {
            let event = record.events.last()?;
            let source = pr_source(&PullRequestKey::new(
                Forge::Github,
                record.repository.clone(),
                record.number,
            ));
            Some(PipelineRow {
                title: format!("Worktree cleanup · {}", event.outcome),
                origin: source.reference,
                status: "CLEANUP".to_owned(),
                delivery: "Local action".to_owned(),
                detail: format!(
                    "Outcome       {} ({})\nHistory       {}",
                    event.outcome,
                    clock_time(event.at.as_str()),
                    record
                        .events
                        .iter()
                        .rev()
                        .take(5)
                        .map(|event| format!("{} {}", clock_time(event.at.as_str()), event.outcome))
                        .collect::<Vec<_>>()
                        .join(" · ")
                ),
                links: source.url.into_iter().collect(),
                work_id: Some(format!("{}#{}", record.repository, record.number)),
                repository: source.repository,
                badge_hint: Some(clock_time(event.at.as_str()).chars().take(5).collect()),
                timestamp: Some(event.at.to_string()),
                ..PipelineRow::default()
            })
        })
        .collect();
    rows.extend(
        state
            .into_iter()
            .flat_map(MachineState::tab_closes)
            .filter_map(|record| {
                let event = record.events.last()?;
                Some(PipelineRow {
                    title: format!("Tab close · {}", event.outcome),
                    origin: record.work_id.clone(),
                    status: "CLEANUP".to_owned(),
                    delivery: "Local action".to_owned(),
                    detail: format!(
                        "Outcome       {} ({})\nHistory       {}",
                        event.outcome,
                        clock_time(event.at.as_str()),
                        record
                            .events
                            .iter()
                            .rev()
                            .take(5)
                            .map(|event| {
                                format!("{} {}", clock_time(event.at.as_str()), event.outcome)
                            })
                            .collect::<Vec<_>>()
                            .join(" · ")
                    ),
                    work_id: Some(record.work_id.clone()),
                    repository: record.repository.as_ref().map(ToString::to_string),
                    terminal_id: Some(record.terminal_id.clone()),
                    badge_hint: Some(clock_time(event.at.as_str()).chars().take(5).collect()),
                    timestamp: Some(event.at.to_string()),
                    ..PipelineRow::default()
                })
            }),
    );
    rows
}
