use std::{collections::BTreeSet, path::Path};

use agent_supervisor_domain::{
    AgentStatus, Forge, HerdrId, NonEmptyText, SessionId,
    lifecycle::{
        EpochPullRequest, FencingToken, IdempotencyKey, IntentionKind, ObservedSession,
        ProbeOutcome, UnknownReason, WorkItemId,
    },
};
use agent_supervisor_forge::dispatch::GithubDispatchAdapter;
use agent_supervisor_process::{
    git::GitDispatchPort,
    herdr::{
        AgentStartRequest, AgentStartResult, HerdrControlPort, PreparedWorktree,
        WorktreeCreateOutcome, WorktreeTarget,
    },
};
use agent_supervisor_store::lifecycle::IntentionTarget;

use super::observe::{default_github_branch, github_ticket_work_key};
use crate::{
    naming::item_workspace_label,
    run::dispatch::{
        WorkspaceCheckoutInspection, inspect_workspace_checkout,
        start_agent_session_with_unique_name,
    },
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeRequest {
    pub work_item_id: WorkItemId,
    pub idempotency_key: IdempotencyKey,
    pub kind: IntentionKind,
    pub fencing_token: FencingToken,
    pub target: IntentionTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalProbeResult {
    pub outcome: ProbeOutcome,
    pub observed_session: Option<ObservedSession>,
    pub observed_pr: Option<EpochPullRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchEffectRequest {
    pub work_item_id: WorkItemId,
    pub idempotency_key: IdempotencyKey,
    pub kind: IntentionKind,
    pub fencing_token: FencingToken,
    pub branch: String,
    pub target: IntentionTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchEffectOutcome {
    Started {
        terminal_id: HerdrId,
        pane_id: Option<String>,
        session_id: Option<SessionId>,
        status: AgentStatus,
        completion_seq: Option<u64>,
    },
    Uncertain {
        reason: NonEmptyText,
        terminal_id: Option<HerdrId>,
        pane_id: Option<String>,
    },
    FailedBeforeEffect {
        reason: NonEmptyText,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupEffectRequest {
    pub work_item_id: WorkItemId,
    pub idempotency_key: IdempotencyKey,
    pub fencing_token: FencingToken,
    pub terminal_id: HerdrId,
    pub target: IntentionTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupEffectOutcome {
    Removed,
    Uncertain { reason: NonEmptyText },
}

pub trait LifecycleExecutionPort {
    fn probe_external(&self, request: &ProbeRequest) -> ExternalProbeResult;

    fn execute_launch(&self, request: &LaunchEffectRequest) -> LaunchEffectOutcome;

    fn execute_cleanup(&self, request: &CleanupEffectRequest) -> CleanupEffectOutcome;
}

pub(super) struct LiveGithubLifecyclePort<'a> {
    pub herdr: &'a dyn HerdrControlPort,
    pub git: &'a dyn GitDispatchPort,
    pub github: &'a GithubDispatchAdapter<'a>,
    pub repo_root: &'a Path,
    pub agent_kind: &'a str,
    pub prompt: &'a str,
}

impl LiveGithubLifecyclePort<'_> {
    fn probe_session_effect(
        &self,
        snapshot: &agent_supervisor_process::herdr::DispatchSnapshot,
        request: &ProbeRequest,
        branch: &str,
    ) -> ExternalProbeResult {
        if let Some(terminal) = request.target.terminal_id.as_ref()
            && let Some(session) = snapshot.session(terminal.as_str())
            && session.agent.is_some()
        {
            let status = session
                .status
                .parse::<AgentStatus>()
                .unwrap_or(AgentStatus::Unknown);
            return ExternalProbeResult {
                outcome: ProbeOutcome::EffectObserved,
                observed_session: Some(ObservedSession::Live {
                    terminal_id: terminal.clone(),
                    session_id: None,
                    status,
                    completion_seq: session.completion_seq,
                }),
                observed_pr: None,
            };
        }
        match self.find_branch_session(snapshot, request, branch) {
            Ok(Some(live)) => {
                return ExternalProbeResult {
                    outcome: ProbeOutcome::EffectObserved,
                    observed_session: Some(live),
                    observed_pr: None,
                };
            }
            Ok(None) => {}
            Err(err) => {
                return ExternalProbeResult {
                    outcome: ProbeOutcome::StillUnknown {
                        reason: UnknownReason::SourceUnavailable {
                            detail: parse_non_empty(&err, "workspace checkout inspection failed"),
                        },
                    },
                    observed_session: None,
                    observed_pr: None,
                };
            }
        }
        match self
            .github
            .branch_is_published(request.work_item_id.repository().id(), branch)
        {
            Ok(true) => ExternalProbeResult {
                outcome: ProbeOutcome::EffectObserved,
                observed_session: None,
                observed_pr: None,
            },
            Ok(false) => ExternalProbeResult {
                outcome: ProbeOutcome::EffectConfirmedAbsent,
                observed_session: Some(ObservedSession::Absent),
                observed_pr: None,
            },
            Err(err) => ExternalProbeResult {
                outcome: ProbeOutcome::StillUnknown {
                    reason: UnknownReason::SourceUnavailable {
                        detail: parse_non_empty(&err, "github branch probe unavailable"),
                    },
                },
                observed_session: None,
                observed_pr: None,
            },
        }
    }

    fn find_branch_session(
        &self,
        snapshot: &agent_supervisor_process::herdr::DispatchSnapshot,
        request: &ProbeRequest,
        branch: &str,
    ) -> Result<Option<ObservedSession>, String> {
        let repository = request.work_item_id.repository().id().as_str();
        for workspace in &snapshot.workspaces {
            let Some(path) = workspace.checkout_path.as_deref() else {
                continue;
            };
            match inspect_workspace_checkout(self.git, path, Forge::Github, repository, |current| {
                current == branch
            }) {
                WorkspaceCheckoutInspection::Matched => {}
                WorkspaceCheckoutInspection::Unmatched
                | WorkspaceCheckoutInspection::Missing { .. } => continue,
                WorkspaceCheckoutInspection::Error { path, detail } => {
                    return Err(format!(
                        "workspace checkout '{path}' inspection failed: {detail}"
                    ));
                }
            }
            if let Some(pane) = snapshot
                .panes
                .iter()
                .find(|p| p.workspace_id == workspace.workspace_id)
                && let Some(tid) = pane.terminal_id.as_deref()
                && let Some(session) = snapshot.session(tid)
                && session.agent.is_some()
                && let Ok(terminal_id) = HerdrId::parse(tid)
            {
                let status = session
                    .status
                    .parse::<AgentStatus>()
                    .unwrap_or(AgentStatus::Unknown);
                return Ok(Some(ObservedSession::Live {
                    terminal_id,
                    session_id: None,
                    status,
                    completion_seq: session.completion_seq,
                }));
            }
        }
        Ok(None)
    }

    fn acquire_launch_pane(
        &self,
        request: &LaunchEffectRequest,
    ) -> Result<(PreparedWorktree, String), LaunchEffectOutcome> {
        let label = item_workspace_label(request.work_item_id.ticket().id().as_str());
        let exists = self
            .git
            .worktree_exists(self.repo_root, &request.branch)
            .unwrap_or(false);
        let prepared = if exists {
            self.herdr
                .open_worktree(
                    self.repo_root,
                    WorktreeTarget::Branch(&request.branch),
                    &label,
                )
                .map_err(|err| LaunchEffectOutcome::FailedBeforeEffect {
                    reason: parse_non_empty(&err.to_string(), "failed to open worktree"),
                })?
        } else {
            match self
                .herdr
                .create_worktree(self.repo_root, &request.branch, &label, None)
            {
                Ok(WorktreeCreateOutcome::Created(prepared)) => prepared,
                Ok(WorktreeCreateOutcome::AlreadyExists { failure, .. }) => {
                    return Err(LaunchEffectOutcome::FailedBeforeEffect {
                        reason: parse_non_empty(&failure, "worktree already exists"),
                    });
                }
                Err(err) => {
                    return Err(LaunchEffectOutcome::FailedBeforeEffect {
                        reason: parse_non_empty(&err.to_string(), "failed to create worktree"),
                    });
                }
            }
        };
        let Some(pane_id) = prepared.root_pane_id.clone() else {
            return Err(LaunchEffectOutcome::Uncertain {
                reason: parse_non_empty("prepared workspace has no root pane", "missing root pane"),
                terminal_id: None,
                pane_id: None,
            });
        };
        Ok((prepared, pane_id))
    }
    fn start_lifecycle_agent(
        &self,
        request: &LaunchEffectRequest,
        prepared: &PreparedWorktree,
        pane_id: String,
    ) -> Result<String, LaunchEffectOutcome> {
        let live_names = self
            .herdr
            .snapshot()
            .map(|snapshot| {
                snapshot
                    .live_agent_names()
                    .map(str::to_owned)
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        let work_id = github_ticket_work_key(&request.work_item_id);
        match start_agent_session_with_unique_name(
            self.herdr,
            &work_id,
            &live_names,
            AgentStartRequest {
                name: "",
                kind: self.agent_kind,
                pane_id: &pane_id,
                model: None,
                settings: None,
                session_id: None,
                append_system_prompt_file: None,
            },
        ) {
            Ok((_, AgentStartResult::Unchanged)) => Ok(pane_id),
            Ok((_, AgentStartResult::Spawned(started))) => Ok(started.pane_id.as_str().to_owned()),
            Ok((
                _,
                AgentStartResult::NotReadyLive {
                    started,
                    code,
                    message,
                },
            )) => {
                let detail = message.unwrap_or(code);
                Err(LaunchEffectOutcome::Uncertain {
                    reason: parse_non_empty(&detail, "agent start not ready"),
                    terminal_id: Some(started.terminal_id),
                    pane_id: Some(started.pane_id.as_str().to_owned()),
                })
            }
            Err(err) => {
                let reason = if prepared.created_checkout {
                    match self.herdr.remove_worktree(&prepared.workspace_id) {
                        Ok(()) => err.to_string(),
                        Err(cleanup) => format!(
                            "{err}. Cleanup of {} failed: {cleanup}",
                            prepared.workspace_id
                        ),
                    }
                } else {
                    err.to_string()
                };
                Err(LaunchEffectOutcome::Uncertain {
                    reason: parse_non_empty(&reason, "agent start failed"),
                    terminal_id: None,
                    pane_id: Some(pane_id),
                })
            }
        }
    }
}

impl LifecycleExecutionPort for LiveGithubLifecyclePort<'_> {
    fn probe_external(&self, request: &ProbeRequest) -> ExternalProbeResult {
        let snapshot = match self.herdr.snapshot() {
            Ok(snapshot) => snapshot,
            Err(err) => {
                return ExternalProbeResult {
                    outcome: ProbeOutcome::StillUnknown {
                        reason: UnknownReason::SourceUnavailable {
                            detail: parse_non_empty(&err.to_string(), "herdr probe unavailable"),
                        },
                    },
                    observed_session: None,
                    observed_pr: None,
                };
            }
        };
        let branch = request
            .target
            .branch
            .clone()
            .unwrap_or_else(|| default_github_branch(&request.work_item_id));
        match request.kind {
            IntentionKind::CleanupWorkspace => {
                let Some(terminal) = request.target.terminal_id.as_ref() else {
                    return ExternalProbeResult {
                        outcome: ProbeOutcome::StillUnknown {
                            reason: UnknownReason::Unobserved,
                        },
                        observed_session: None,
                        observed_pr: None,
                    };
                };
                if snapshot.session(terminal.as_str()).is_none() {
                    ExternalProbeResult {
                        outcome: ProbeOutcome::EffectObserved,
                        observed_session: Some(ObservedSession::Absent),
                        observed_pr: None,
                    }
                } else {
                    ExternalProbeResult {
                        outcome: ProbeOutcome::EffectConfirmedAbsent,
                        observed_session: None,
                        observed_pr: None,
                    }
                }
            }
            IntentionKind::StartSession | IntentionKind::ResumeSession => {
                self.probe_session_effect(&snapshot, request, &branch)
            }
        }
    }

    fn execute_launch(&self, request: &LaunchEffectRequest) -> LaunchEffectOutcome {
        let (prepared, pane_id) = match self.acquire_launch_pane(request) {
            Ok(acquired) => acquired,
            Err(outcome) => return outcome,
        };
        let pane_id = match self.start_lifecycle_agent(request, &prepared, pane_id) {
            Ok(pane_id) => pane_id,
            Err(outcome) => return outcome,
        };
        if let Err(err) = self.herdr.prompt_agent(&pane_id, self.prompt) {
            return LaunchEffectOutcome::Uncertain {
                reason: parse_non_empty(&err.to_string(), "agent prompt failed"),
                terminal_id: None,
                pane_id: Some(pane_id),
            };
        }
        let Ok(snapshot) = self.herdr.snapshot() else {
            return LaunchEffectOutcome::Uncertain {
                reason: parse_non_empty("post-prompt snapshot unavailable", "snapshot failed"),
                terminal_id: None,
                pane_id: Some(pane_id),
            };
        };
        let terminal = snapshot
            .panes
            .iter()
            .find(|pane| pane.pane_id.as_deref() == Some(pane_id.as_str()))
            .and_then(|pane| pane.terminal_id.as_deref())
            .and_then(|tid| HerdrId::parse(tid).ok());
        let Some(terminal_id) = terminal else {
            return LaunchEffectOutcome::Uncertain {
                reason: parse_non_empty(
                    &format!(
                        "unable to resolve terminal for {}",
                        github_ticket_work_key(&request.work_item_id)
                    ),
                    "missing terminal",
                ),
                terminal_id: None,
                pane_id: Some(pane_id),
            };
        };
        let session = snapshot.session(terminal_id.as_str());
        let status = session
            .as_ref()
            .and_then(|s| s.status.parse::<AgentStatus>().ok())
            .unwrap_or(AgentStatus::Working);
        LaunchEffectOutcome::Started {
            terminal_id,
            pane_id: Some(pane_id),
            session_id: None,
            status,
            completion_seq: session.and_then(|s| s.completion_seq),
        }
    }

    fn execute_cleanup(&self, request: &CleanupEffectRequest) -> CleanupEffectOutcome {
        let Ok(snapshot) = self.herdr.snapshot() else {
            return CleanupEffectOutcome::Uncertain {
                reason: parse_non_empty("cleanup snapshot unavailable", "snapshot unavailable"),
            };
        };
        let workspace_id = snapshot
            .panes
            .iter()
            .find(|pane| pane.terminal_id.as_deref() == Some(request.terminal_id.as_str()))
            .and_then(|pane| pane.workspace_id.as_deref())
            .and_then(|wid| HerdrId::parse(wid).ok());
        let Some(workspace_id) = workspace_id else {
            return CleanupEffectOutcome::Removed;
        };
        match self.herdr.remove_worktree(&workspace_id) {
            Ok(()) => CleanupEffectOutcome::Removed,
            Err(err) => CleanupEffectOutcome::Uncertain {
                reason: parse_non_empty(&err.to_string(), "workspace removal failed"),
            },
        }
    }
}

pub(super) fn parse_non_empty(raw: &str, fallback: &'static str) -> NonEmptyText {
    NonEmptyText::parse_or_fallback(raw, fallback)
}

#[cfg(test)]
mod tests;
