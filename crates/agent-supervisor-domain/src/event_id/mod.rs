mod parse;
mod parse_pr;

use std::{fmt, num::NonZeroU32, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{AgentStatus, HerdrId};

use super::{
    CiConclusion, CommitSha, ExternalId, PullRequestKey, ReviewDecision, TaskState, TicketState,
    Timestamp, Tracker, ValidationError,
};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum EventId {
    PullRequestHead {
        pr: PullRequestKey,
        head_sha: CommitSha,
    },
    CiRun {
        pr: PullRequestKey,
        ci_id: ExternalId,
        attempt: NonZeroU32,
        conclusion: CiConclusion,
    },
    Review {
        pr: PullRequestKey,
        review_id: ExternalId,
        decision: ReviewDecision,
    },
    Comment {
        pr: PullRequestKey,
        comment_id: ExternalId,
    },
    Task {
        pr: PullRequestKey,
        task_id: ExternalId,
        state: TaskState,
    },
    Ticket {
        tracker: Tracker,
        ticket_id: ExternalId,
        state: TicketState,
        updated_at: Timestamp,
    },
    TicketComment {
        tracker: Tracker,
        ticket_id: ExternalId,
        comment_id: ExternalId,
    },
    Herdr {
        terminal_id: HerdrId,
        status: AgentStatus,
        state_change_seq: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventSubject<'a> {
    PullRequest(&'a PullRequestKey),
    Ticket {
        tracker: Tracker,
        ticket_id: &'a ExternalId,
    },
    Herdr {
        terminal_id: &'a HerdrId,
        status: AgentStatus,
        state_change_seq: u64,
    },
}

impl EventId {
    #[must_use]
    pub const fn subject(&self) -> EventSubject<'_> {
        match self {
            Self::PullRequestHead { pr, .. }
            | Self::CiRun { pr, .. }
            | Self::Review { pr, .. }
            | Self::Comment { pr, .. }
            | Self::Task { pr, .. } => EventSubject::PullRequest(pr),
            Self::Ticket {
                tracker, ticket_id, ..
            }
            | Self::TicketComment {
                tracker, ticket_id, ..
            } => EventSubject::Ticket {
                tracker: *tracker,
                ticket_id,
            },
            Self::Herdr {
                terminal_id,
                status,
                state_change_seq,
            } => EventSubject::Herdr {
                terminal_id,
                status: *status,
                state_change_seq: *state_change_seq,
            },
        }
    }

    #[must_use]
    pub const fn pull_request(&self) -> Option<&PullRequestKey> {
        match self.subject() {
            EventSubject::PullRequest(pr) => Some(pr),
            EventSubject::Ticket { .. } | EventSubject::Herdr { .. } => None,
        }
    }

    #[must_use]
    pub const fn ticket(&self) -> Option<(Tracker, &ExternalId)> {
        match self.subject() {
            EventSubject::Ticket { tracker, ticket_id } => Some((tracker, ticket_id)),
            EventSubject::PullRequest(_) | EventSubject::Herdr { .. } => None,
        }
    }

    #[must_use]
    pub const fn herdr(&self) -> Option<(&HerdrId, AgentStatus, u64)> {
        match self.subject() {
            EventSubject::Herdr {
                terminal_id,
                status,
                state_change_seq,
            } => Some((terminal_id, status, state_change_seq)),
            EventSubject::PullRequest(_) | EventSubject::Ticket { .. } => None,
        }
    }
}

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PullRequestHead { pr, head_sha } => write!(f, "{pr}:head={head_sha}"),
            Self::CiRun {
                pr,
                ci_id,
                attempt,
                conclusion,
            } => write!(f, "{pr}:ci={ci_id}:attempt={attempt}:{conclusion}"),
            Self::Review {
                pr,
                review_id,
                decision,
            } => write!(f, "{pr}:review={review_id}:{decision}"),
            Self::Comment { pr, comment_id } => write!(f, "{pr}:comment={comment_id}"),
            Self::Task { pr, task_id, state } => write!(f, "{pr}:task={task_id}:{state}"),
            Self::Ticket {
                tracker,
                ticket_id,
                state,
                updated_at,
            } => write!(
                f,
                "{tracker}:{ticket_id}:state={state}:updated={updated_at}"
            ),
            Self::TicketComment {
                tracker,
                ticket_id,
                comment_id,
            } => write!(f, "{tracker}:{ticket_id}:comment={comment_id}"),
            Self::Herdr {
                terminal_id,
                status,
                state_change_seq,
            } => write!(
                f,
                "herdr:status={status}:seq={state_change_seq}:terminal={terminal_id}"
            ),
        }
    }
}

impl FromStr for EventId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse::parse_event_id(s)
    }
}

impl TryFrom<String> for EventId {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<EventId> for String {
    fn from(value: EventId) -> Self {
        value.to_string()
    }
}
