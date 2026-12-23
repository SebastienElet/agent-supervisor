use super::{
    ActorId, CiConclusion, CiStatus, EventId, ExternalId, NonEmptyText, PullRequestKey,
    ReviewDecision, Timestamp, ValidationError,
};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawCiRun")]
pub struct CiRun {
    id: ExternalId,
    name: NonEmptyText,
    attempt: NonZeroU32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    updated_at: Option<Timestamp>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCiRun {
    id: ExternalId,
    name: NonEmptyText,
    attempt: NonZeroU32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    updated_at: Option<Timestamp>,
}

impl CiRun {
    /// Creates a validated CI execution record.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `attempt` is `0` or `status` and `conclusion` conflict.
    pub fn new(
        id: ExternalId,
        name: NonEmptyText,
        attempt: u32,
        status: CiStatus,
        conclusion: Option<CiConclusion>,
        updated_at: Option<Timestamp>,
    ) -> Result<Self, ValidationError> {
        let attempt = NonZeroU32::new(attempt).ok_or(ValidationError::InvalidField {
            field: "attempt",
            reason: "must be >= 1",
        })?;
        match (status, conclusion) {
            (CiStatus::Completed, None) => {
                return Err(ValidationError::InvalidCombination {
                    reason: "completed CI run must have a conclusion",
                });
            }
            (CiStatus::Queued | CiStatus::InProgress, Some(_)) => {
                return Err(ValidationError::InvalidCombination {
                    reason: "queued or in_progress CI run must not have a conclusion",
                });
            }
            (CiStatus::Completed, Some(_)) | (CiStatus::Queued | CiStatus::InProgress, None) => {}
        }
        Ok(Self {
            id,
            name,
            attempt,
            status,
            conclusion,
            updated_at,
        })
    }

    #[must_use]
    pub const fn id(&self) -> &ExternalId {
        &self.id
    }

    #[must_use]
    pub const fn name(&self) -> &NonEmptyText {
        &self.name
    }

    #[must_use]
    pub const fn attempt(&self) -> NonZeroU32 {
        self.attempt
    }

    #[must_use]
    pub const fn status(&self) -> CiStatus {
        self.status
    }

    #[must_use]
    pub const fn conclusion(&self) -> Option<CiConclusion> {
        self.conclusion
    }

    #[must_use]
    pub const fn updated_at(&self) -> Option<&Timestamp> {
        self.updated_at.as_ref()
    }

    #[must_use]
    pub fn event_id(&self, pr: &PullRequestKey) -> Option<EventId> {
        self.conclusion.map(|conclusion| EventId::CiRun {
            pr: pr.clone(),
            ci_id: self.id.clone(),
            attempt: self.attempt,
            conclusion,
        })
    }
}

impl TryFrom<RawCiRun> for CiRun {
    type Error = ValidationError;

    fn try_from(raw: RawCiRun) -> Result<Self, Self::Error> {
        Self::new(
            raw.id,
            raw.name,
            raw.attempt.get(),
            raw.status,
            raw.conclusion,
            raw.updated_at,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawReview")]
pub struct Review {
    id: ExternalId,
    author: ActorId,
    decision: ReviewDecision,
    submitted_at: Option<Timestamp>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawReview {
    id: ExternalId,
    author: ActorId,
    decision: ReviewDecision,
    submitted_at: Option<Timestamp>,
}

impl Review {
    /// Creates a validated review record.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `decision` and `submitted_at` are inconsistent.
    pub fn new(
        id: ExternalId,
        author: ActorId,
        decision: ReviewDecision,
        submitted_at: Option<Timestamp>,
    ) -> Result<Self, ValidationError> {
        match (decision, &submitted_at) {
            (ReviewDecision::Pending, Some(_)) => {
                return Err(ValidationError::InvalidCombination {
                    reason: "pending review must not have submitted_at",
                });
            }
            (
                ReviewDecision::Approved
                | ReviewDecision::ChangesRequested
                | ReviewDecision::Commented
                | ReviewDecision::Dismissed,
                None,
            ) => {
                return Err(ValidationError::InvalidCombination {
                    reason: "submitted review must have submitted_at",
                });
            }
            (ReviewDecision::Pending, None)
            | (
                ReviewDecision::Approved
                | ReviewDecision::ChangesRequested
                | ReviewDecision::Commented
                | ReviewDecision::Dismissed,
                Some(_),
            ) => {}
        }
        Ok(Self {
            id,
            author,
            decision,
            submitted_at,
        })
    }

    #[must_use]
    pub const fn id(&self) -> &ExternalId {
        &self.id
    }

    #[must_use]
    pub const fn author(&self) -> &ActorId {
        &self.author
    }

    #[must_use]
    pub const fn decision(&self) -> ReviewDecision {
        self.decision
    }

    #[must_use]
    pub const fn submitted_at(&self) -> Option<&Timestamp> {
        self.submitted_at.as_ref()
    }

    #[must_use]
    pub fn event_id(&self, pr: &PullRequestKey) -> EventId {
        EventId::Review {
            pr: pr.clone(),
            review_id: self.id.clone(),
            decision: self.decision,
        }
    }
}

impl TryFrom<RawReview> for Review {
    type Error = ValidationError;

    fn try_from(raw: RawReview) -> Result<Self, Self::Error> {
        Self::new(raw.id, raw.author, raw.decision, raw.submitted_at)
    }
}
