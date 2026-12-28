use serde::{Deserialize, Serialize};

use crate::{AgentStatus, HerdrId, NonEmptyText, SessionId, Timestamp};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionLifecycle {
    None,
    Starting {
        started_at: Timestamp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminal_id: Option<HerdrId>,
    },
    Active {
        terminal_id: HerdrId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<SessionId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_completion_seq: Option<u64>,
    },
    CompletionPendingConfirmation {
        terminal_id: HerdrId,
        completion_seq: u64,
        observed_at: Timestamp,
    },
    CompletionConfirmed {
        terminal_id: HerdrId,
        completion_seq: u64,
        confirmed_at: Timestamp,
    },
    Lost {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminal_id: Option<HerdrId>,
        lost_at: Timestamp,
        reason: NonEmptyText,
    },
}

impl SessionLifecycle {
    #[must_use]
    pub const fn consumes_capacity(&self) -> bool {
        match self {
            Self::Starting { .. }
            | Self::Active { .. }
            | Self::CompletionPendingConfirmation { .. } => true,
            Self::None | Self::CompletionConfirmed { .. } | Self::Lost { .. } => false,
        }
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        match self {
            Self::CompletionConfirmed { .. } => true,
            Self::None
            | Self::Starting { .. }
            | Self::Active { .. }
            | Self::CompletionPendingConfirmation { .. }
            | Self::Lost { .. } => false,
        }
    }

    #[must_use]
    pub const fn can_start_or_resume(&self) -> bool {
        match self {
            Self::None | Self::Lost { .. } => true,
            Self::Starting { .. }
            | Self::Active { .. }
            | Self::CompletionPendingConfirmation { .. }
            | Self::CompletionConfirmed { .. } => false,
        }
    }

    #[must_use]
    pub const fn terminal_id(&self) -> Option<&HerdrId> {
        match self {
            Self::None => None,
            Self::Starting { terminal_id, .. } | Self::Lost { terminal_id, .. } => {
                terminal_id.as_ref()
            }
            Self::Active { terminal_id, .. }
            | Self::CompletionPendingConfirmation { terminal_id, .. }
            | Self::CompletionConfirmed { terminal_id, .. } => Some(terminal_id),
        }
    }

    #[must_use]
    pub const fn confirmed_completion_seq(&self) -> Option<u64> {
        match self {
            Self::CompletionConfirmed { completion_seq, .. } => Some(*completion_seq),
            Self::None
            | Self::Starting { .. }
            | Self::Active { .. }
            | Self::CompletionPendingConfirmation { .. }
            | Self::Lost { .. } => None,
        }
    }

    #[must_use]
    pub const fn pending_completion_seq(&self) -> Option<u64> {
        match self {
            Self::CompletionPendingConfirmation { completion_seq, .. } => Some(*completion_seq),
            Self::None
            | Self::Starting { .. }
            | Self::Active { .. }
            | Self::CompletionConfirmed { .. }
            | Self::Lost { .. } => None,
        }
    }

    #[must_use]
    pub fn observe_live_turn(
        &self,
        terminal_id: HerdrId,
        session_id: Option<SessionId>,
        status: AgentStatus,
        completion_seq: Option<u64>,
        observed_at: Timestamp,
    ) -> Self {
        match status {
            AgentStatus::Working => Self::Active {
                terminal_id,
                session_id,
                last_completion_seq: completion_seq,
            },
            AgentStatus::Blocked | AgentStatus::Unknown => match self {
                Self::CompletionPendingConfirmation { .. }
                | Self::CompletionConfirmed { .. }
                | Self::None
                | Self::Starting { .. }
                | Self::Lost { .. } => Self::Active {
                    terminal_id,
                    session_id,
                    last_completion_seq: completion_seq,
                },
                Self::Active { .. } => self.clone(),
            },
            AgentStatus::Idle | AgentStatus::Done => {
                self.observe_quiet_turn(terminal_id, session_id, completion_seq, observed_at)
            }
        }
    }

    fn observe_quiet_turn(
        &self,
        terminal_id: HerdrId,
        session_id: Option<SessionId>,
        completion_seq: Option<u64>,
        observed_at: Timestamp,
    ) -> Self {
        let Some(seq) = completion_seq else {
            return Self::Active {
                terminal_id,
                session_id,
                last_completion_seq: None,
            };
        };
        match self {
            Self::CompletionConfirmed {
                terminal_id: confirmed_terminal,
                completion_seq: confirmed_seq,
                confirmed_at,
            } => {
                if *confirmed_terminal == terminal_id && seq == *confirmed_seq {
                    Self::CompletionConfirmed {
                        terminal_id,
                        completion_seq: *confirmed_seq,
                        confirmed_at: confirmed_at.clone(),
                    }
                } else {
                    Self::CompletionPendingConfirmation {
                        terminal_id,
                        completion_seq: seq,
                        observed_at,
                    }
                }
            }
            Self::CompletionPendingConfirmation {
                terminal_id: pending_terminal,
                completion_seq: pending_seq,
                observed_at: first_observed_at,
            } => {
                if *pending_terminal == terminal_id && seq == *pending_seq {
                    Self::CompletionPendingConfirmation {
                        terminal_id,
                        completion_seq: *pending_seq,
                        observed_at: first_observed_at.clone(),
                    }
                } else {
                    Self::CompletionPendingConfirmation {
                        terminal_id,
                        completion_seq: seq,
                        observed_at,
                    }
                }
            }
            Self::Active {
                last_completion_seq,
                ..
            } => {
                if Some(seq) > *last_completion_seq {
                    Self::CompletionPendingConfirmation {
                        terminal_id,
                        completion_seq: seq,
                        observed_at,
                    }
                } else {
                    Self::Active {
                        terminal_id,
                        session_id,
                        last_completion_seq: *last_completion_seq,
                    }
                }
            }
            Self::None | Self::Starting { .. } | Self::Lost { .. } => {
                Self::CompletionPendingConfirmation {
                    terminal_id,
                    completion_seq: seq,
                    observed_at,
                }
            }
        }
    }
}
