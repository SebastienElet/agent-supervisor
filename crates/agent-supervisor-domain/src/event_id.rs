use std::{fmt, num::NonZeroU32, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{AgentStatus, HerdrId};

use super::{
    CiConclusion, CommitSha, ExternalId, Forge, PullRequestKey, PullRequestNumber, RepositoryId,
    ReviewDecision, TaskState, TicketState, Timestamp, Tracker, ValidationError,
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

fn parse_canonical_positive_u64(raw: &str) -> Result<PullRequestNumber, ValidationError> {
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ValidationError::InvalidEventId {
            reason: "pull request number must be a canonical positive integer without leading zeros",
        });
    }
    let parsed: u64 = raw.parse().map_err(|_| ValidationError::InvalidEventId {
        reason: "pull request number overflows u64",
    })?;
    PullRequestNumber::new(parsed)
}

fn parse_canonical_positive_u32(raw: &str) -> Result<NonZeroU32, ValidationError> {
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ValidationError::InvalidEventId {
            reason: "attempt must be a canonical positive integer without leading zeros",
        });
    }
    let parsed: u32 = raw.parse().map_err(|_| ValidationError::InvalidEventId {
        reason: "attempt overflows u32",
    })?;
    NonZeroU32::new(parsed).ok_or(ValidationError::InvalidEventId {
        reason: "attempt must be >= 1",
    })
}

fn split_exact_two<'a>(
    input: &'a str,
    missing_first: &'static str,
    missing_second: &'static str,
    trailing: &'static str,
) -> Result<(&'a str, &'a str), ValidationError> {
    let mut parts = input.split(':');
    let first = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: missing_first,
    })?;
    let second = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: missing_second,
    })?;
    if parts.next().is_some() {
        return Err(ValidationError::InvalidEventId { reason: trailing });
    }
    Ok((first, second))
}

fn parse_ci_event(pr: PullRequestKey, ci_rest: &str) -> Result<EventId, ValidationError> {
    let mut parts = ci_rest.split(':');
    let ci_id_raw = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: "missing ci id",
    })?;
    let attempt_part = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: "missing `attempt=<k>` segment in ci event id",
    })?;
    let conclusion_raw = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: "missing conclusion segment in ci event id",
    })?;
    if parts.next().is_some() {
        return Err(ValidationError::InvalidEventId {
            reason: "unexpected trailing segment in ci event id",
        });
    }
    let attempt_raw =
        attempt_part
            .strip_prefix("attempt=")
            .ok_or(ValidationError::InvalidEventId {
                reason: "ci event id requires `attempt=<k>`",
            })?;
    Ok(EventId::CiRun {
        pr,
        ci_id: ExternalId::parse(ci_id_raw)?,
        attempt: parse_canonical_positive_u32(attempt_raw)?,
        conclusion: conclusion_raw.parse()?,
    })
}

fn parse_pr_event(forge: Forge, rest: &str) -> Result<EventId, ValidationError> {
    let (repo_and_number, suffix) =
        rest.split_once(':')
            .ok_or(ValidationError::InvalidEventId {
                reason: "missing PR event payload after `forge:repo#n:`",
            })?;
    let (repo_raw, number_raw) =
        repo_and_number
            .split_once('#')
            .ok_or(ValidationError::InvalidEventId {
                reason: "missing `#<number>` in PR event id",
            })?;
    if number_raw.contains('#') {
        return Err(ValidationError::InvalidEventId {
            reason: "unexpected `#` in PR number",
        });
    }
    let pr = PullRequestKey::new(
        forge,
        RepositoryId::parse(repo_raw)?,
        parse_canonical_positive_u64(number_raw)?,
    );

    if let Some(sha_raw) = suffix.strip_prefix("head=") {
        return Ok(EventId::PullRequestHead {
            pr,
            head_sha: CommitSha::parse(sha_raw)?,
        });
    }
    if let Some(ci_rest) = suffix.strip_prefix("ci=") {
        return parse_ci_event(pr, ci_rest);
    }
    if let Some(review_rest) = suffix.strip_prefix("review=") {
        let (review_id_raw, decision_raw) = split_exact_two(
            review_rest,
            "missing review id",
            "missing review decision",
            "unexpected trailing segment in review event id",
        )?;
        return Ok(EventId::Review {
            pr,
            review_id: ExternalId::parse(review_id_raw)?,
            decision: decision_raw.parse()?,
        });
    }
    if let Some(comment_raw) = suffix.strip_prefix("comment=") {
        return Ok(EventId::Comment {
            pr,
            comment_id: ExternalId::parse(comment_raw)?,
        });
    }
    if let Some(task_rest) = suffix.strip_prefix("task=") {
        let (task_id_raw, state_raw) = split_exact_two(
            task_rest,
            "missing task id",
            "missing task state",
            "unexpected trailing segment in task event id",
        )?;
        return Ok(EventId::Task {
            pr,
            task_id: ExternalId::parse(task_id_raw)?,
            state: state_raw.parse()?,
        });
    }

    Err(ValidationError::InvalidEventId {
        reason: "unknown PR event kind",
    })
}

fn parse_ticket_event(tracker: Tracker, rest: &str) -> Result<EventId, ValidationError> {
    let mut parts = rest.splitn(3, ':');
    let ticket_id_raw = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: "missing ticket id",
    })?;
    let state_part = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: "missing `state=<state>` segment in ticket event id",
    })?;
    if let Some(comment_id) = state_part.strip_prefix("comment=") {
        if parts.next().is_some() {
            return Err(ValidationError::InvalidEventId {
                reason: "unexpected ticket comment segment",
            });
        }
        return Ok(EventId::TicketComment {
            tracker,
            ticket_id: ExternalId::parse(ticket_id_raw)?,
            comment_id: ExternalId::parse(comment_id)?,
        });
    }
    let updated_part = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: "missing `updated=<timestamp>` segment in ticket event id",
    })?;
    let state_raw = state_part
        .strip_prefix("state=")
        .ok_or(ValidationError::InvalidEventId {
            reason: "ticket event id requires `state=<state>`",
        })?;
    let updated_raw =
        updated_part
            .strip_prefix("updated=")
            .ok_or(ValidationError::InvalidEventId {
                reason: "ticket event id requires `updated=<timestamp>`",
            })?;
    Ok(EventId::Ticket {
        tracker,
        ticket_id: ExternalId::parse(ticket_id_raw)?,
        state: TicketState::parse(state_raw)?,
        updated_at: Timestamp::parse(updated_raw)?,
    })
}

fn parse_canonical_non_negative_u64(raw: &str) -> Result<u64, ValidationError> {
    if raw.is_empty()
        || (raw.len() > 1 && raw.starts_with('0'))
        || !raw.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ValidationError::InvalidEventId {
            reason: "state_change_seq must be a canonical non-negative integer without leading zeros",
        });
    }
    raw.parse().map_err(|_| ValidationError::InvalidEventId {
        reason: "state_change_seq overflows u64",
    })
}

fn parse_herdr_event(rest: &str) -> Result<EventId, ValidationError> {
    let mut parts = rest.splitn(3, ':');
    let status_part = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: "missing `status=<status>` segment in herdr event id",
    })?;
    let seq_part = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: "missing `seq=<n>` segment in herdr event id",
    })?;
    let terminal_part = parts.next().ok_or(ValidationError::InvalidEventId {
        reason: "missing `terminal=<id>` segment in herdr event id",
    })?;
    let status_raw =
        status_part
            .strip_prefix("status=")
            .ok_or(ValidationError::InvalidEventId {
                reason: "herdr event id requires `status=<status>`",
            })?;
    let seq_raw = seq_part
        .strip_prefix("seq=")
        .ok_or(ValidationError::InvalidEventId {
            reason: "herdr event id requires `seq=<n>`",
        })?;
    let terminal_raw =
        terminal_part
            .strip_prefix("terminal=")
            .ok_or(ValidationError::InvalidEventId {
                reason: "herdr event id requires `terminal=<id>`",
            })?;
    Ok(EventId::Herdr {
        terminal_id: HerdrId::parse(terminal_raw)?,
        status: status_raw.parse()?,
        state_change_seq: parse_canonical_non_negative_u64(seq_raw)?,
    })
}

impl FromStr for EventId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (prefix, rest) = s.split_once(':').ok_or(ValidationError::InvalidEventId {
            reason: "missing source prefix before `:`",
        })?;
        if prefix == "herdr" {
            return parse_herdr_event(rest);
        }
        if let Ok(forge) = prefix.parse::<Forge>() {
            return parse_pr_event(forge, rest);
        }
        if let Ok(tracker) = prefix.parse::<Tracker>() {
            return parse_ticket_event(tracker, rest);
        }
        Err(ValidationError::InvalidEventId {
            reason: "unknown forge or tracker prefix",
        })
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
