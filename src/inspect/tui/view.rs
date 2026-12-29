use std::{cmp::Reverse, collections::BTreeSet};

use agent_supervisor_domain::{EventId, RepositoryId};
use agent_supervisor_process::herdr::AgentSnapshot;
use clap::ValueEnum;

use super::super::{Snapshot, action_context::Target, pipeline::PipelineRow, rail};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(in crate::inspect) enum View {
    Attention,
    Observations,
    All,
    Queue,
    Log,
    Webhooks,
}

impl View {
    pub(in crate::inspect) fn rows(self, snapshot: &Snapshot) -> Vec<&PipelineRow> {
        let mut rows: Vec<_> = snapshot
            .pipeline
            .iter()
            .filter(|row| match self {
                Self::Attention => {
                    !row.observation
                        && (!row.webhook || row.status == "ERROR")
                        && !rail::is_closed_status(&row.status)
                        && !row.historical_pass
                }
                Self::Observations => row.observation,
                Self::Webhooks => row.webhook,
                Self::All => true,
                Self::Queue | Self::Log => false,
            })
            .collect();
        if matches!(self, Self::Attention | Self::All) {
            rows.sort_by_key(|row| {
                let section = rail::classify_row(row);
                let declared_first = usize::from(!rail::is_active_declared_blocked(row));
                let recent_ts = if section == rail::Section::Recent {
                    Reverse(row.timestamp.as_deref())
                } else {
                    Reverse(None)
                };
                (
                    section,
                    declared_first,
                    usize::from(row.candidate_id.is_none()),
                    recent_ts,
                )
            });
        }
        if self == Self::Attention {
            let mut recent_kept = 0usize;
            rows.retain(|row| {
                if rail::classify_row(row) == rail::Section::Recent {
                    recent_kept += 1;
                    recent_kept <= rail::MAX_ATTENTION_RECENT
                } else {
                    true
                }
            });
        }
        rows
    }

    #[cfg(test)]
    pub(in crate::inspect) fn target(self, snapshot: &Snapshot, selected: usize) -> Target {
        self.target_filtered(snapshot, selected, "")
    }

    pub(in crate::inspect) fn target_filtered(
        self,
        snapshot: &Snapshot,
        selected: usize,
        filter: &str,
    ) -> Target {
        if self == Self::Queue {
            return rail::filtered_queue(snapshot, filter)
                .get(selected)
                .copied()
                .map_or_else(Target::default, |item| {
                    let decision = snapshot
                        .decisions
                        .iter()
                        .find(|row| row.id == item.candidate.id)
                        .map(|row| row.id.clone());
                    Target::from_item(item, decision)
                });
        }
        let Some(row) = rail::filtered_rows(snapshot, self, filter)
            .get(selected)
            .copied()
        else {
            return Target::default();
        };
        let mut target = row
            .candidate_id
            .as_ref()
            .and_then(|id| {
                snapshot
                    .planned
                    .items
                    .iter()
                    .find(|item| &item.candidate.id == id)
            })
            .map_or_else(Target::default, |item| {
                Target::from_item(item, row.decision_id.clone())
            });
        target.decision_id.clone_from(&row.decision_id);
        target.detail = Some(row.detail.clone());
        target.terminal_id = row.terminal_id.clone().or_else(|| {
            snapshot
                .decisions
                .iter()
                .find(|decision| Some(&decision.id) == row.decision_id.as_ref())
                .and_then(|decision| {
                    decision.event_ids.iter().find_map(|event| {
                        if let EventId::Herdr { terminal_id, .. } = event {
                            Some(terminal_id.to_string())
                        } else {
                            None
                        }
                    })
                })
        });
        if target.repository.is_none() {
            let repositories = snapshot
                .decisions
                .iter()
                .find(|decision| Some(&decision.id) == target.decision_id.as_ref())
                .into_iter()
                .flat_map(|decision| &decision.sources)
                .filter_map(|source| source.repository.as_ref())
                .collect::<BTreeSet<_>>();
            if let Some(repository) = repositories.first().filter(|_| repositories.len() == 1) {
                target.repository = RepositoryId::parse(repository.as_str()).ok();
            }
        }
        if target.repository.is_none() {
            target.repository = snapshot
                .agents
                .iter()
                .find(|agent| Some(agent.terminal_id().as_str()) == target.terminal_id.as_deref())
                .and_then(AgentSnapshot::issue_key)
                .and_then(|key| key.as_str().rsplit_once('#'))
                .and_then(|(repo, _)| RepositoryId::parse(repo).ok());
        }
        target
    }

    pub(in crate::inspect) fn len_filtered(self, snapshot: &Snapshot, filter: &str) -> usize {
        if self == Self::Queue {
            rail::filtered_queue(snapshot, filter).len()
        } else {
            rail::filtered_rows(snapshot, self, filter).len()
        }
    }

    #[cfg(test)]
    pub(in crate::inspect) fn len(self, snapshot: &Snapshot) -> usize {
        self.len_filtered(snapshot, "")
    }
}
