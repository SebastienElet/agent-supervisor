use super::{
    Comment, CoordinatorId, EventId, ExternalId, NonEmptyText, TicketKey, TicketState, Timestamp,
    Tracker, ValidationError,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TicketInput {
    #[serde(default)]
    pub scheduling: crate::SchedulingMetadata,
    pub tracker: Tracker,
    pub id: ExternalId,
    pub key: TicketKey,
    pub title: NonEmptyText,
    pub state: TicketState,
    pub updated_at: Timestamp,
    pub coordinator: Option<CoordinatorId>,
    #[serde(default)]
    pub has_open_pull_request: bool,
    pub comments: Vec<Comment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "TicketInput")]
pub struct Ticket {
    scheduling: crate::SchedulingMetadata,
    tracker: Tracker,
    id: ExternalId,
    key: TicketKey,
    title: NonEmptyText,
    state: TicketState,
    updated_at: Timestamp,
    coordinator: Option<CoordinatorId>,
    has_open_pull_request: bool,
    comments: Vec<Comment>,
}

impl Ticket {
    #[must_use]
    pub const fn scheduling(&self) -> &crate::SchedulingMetadata {
        &self.scheduling
    }

    /// Creates a validated ticket snapshot.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if comment IDs collide.
    pub fn new(input: TicketInput) -> Result<Self, ValidationError> {
        let mut seen_comments = BTreeSet::new();
        for comment in &input.comments {
            if !seen_comments.insert(comment.id()) {
                return Err(ValidationError::DuplicateIdentifier {
                    kind: "comment",
                    id: comment.id().to_string(),
                });
            }
        }
        Ok(Self {
            scheduling: input.scheduling,
            tracker: input.tracker,
            id: input.id,
            key: input.key,
            title: input.title,
            state: input.state,
            updated_at: input.updated_at,
            coordinator: input.coordinator,
            has_open_pull_request: input.has_open_pull_request,
            comments: input.comments,
        })
    }

    #[must_use]
    pub const fn tracker(&self) -> Tracker {
        self.tracker
    }

    #[must_use]
    pub const fn has_open_pull_request(&self) -> bool {
        self.has_open_pull_request
            || matches!(
                self.scheduling.forge_pull_request,
                Some(crate::ForgePullRequestEvidence::Open)
            )
    }

    #[must_use]
    pub const fn forge_pull_requests_unavailable(&self) -> bool {
        matches!(
            self.scheduling.forge_pull_request,
            Some(crate::ForgePullRequestEvidence::Unavailable)
        )
    }

    pub fn reconcile_forge_observations(
        &mut self,
        observed_open: bool,
        verified_links: &[crate::PullRequestKey],
        merged_dependencies: &[String],
    ) {
        self.scheduling
            .unresolved_pull_requests
            .retain(|key| !verified_links.contains(key));
        if observed_open {
            self.scheduling.forge_pull_request = Some(crate::ForgePullRequestEvidence::Open);
        }
        for dependency in &mut self.scheduling.dependencies {
            if dependency.forge_lookup && merged_dependencies.contains(&dependency.key) {
                dependency.resolution = crate::DependencyResolution::Completed;
            }
        }
    }

    #[must_use]
    pub const fn has_complete_scheduling_metadata(&self) -> bool {
        self.scheduling.complete && self.scheduling.unresolved_pull_requests.is_empty()
    }

    pub(crate) const fn set_forge_pull_request_evidence(
        &mut self,
        evidence: Option<crate::ForgePullRequestEvidence>,
    ) {
        self.scheduling.forge_pull_request = evidence;
    }

    #[must_use]
    pub const fn id(&self) -> &ExternalId {
        &self.id
    }

    #[must_use]
    pub const fn key(&self) -> &TicketKey {
        &self.key
    }

    #[must_use]
    pub const fn title(&self) -> &NonEmptyText {
        &self.title
    }

    #[must_use]
    pub const fn state(&self) -> &TicketState {
        &self.state
    }

    #[must_use]
    pub const fn updated_at(&self) -> &Timestamp {
        &self.updated_at
    }

    #[must_use]
    pub const fn coordinator(&self) -> Option<&CoordinatorId> {
        self.coordinator.as_ref()
    }

    #[must_use]
    pub fn comments(&self) -> &[Comment] {
        &self.comments
    }

    #[must_use]
    pub fn event_ids(&self) -> Vec<EventId> {
        let mut events = vec![self.event_id()];
        events.extend(self.comments.iter().map(|comment| EventId::TicketComment {
            tracker: self.tracker,
            ticket_id: self.id.clone(),
            comment_id: comment.id().clone(),
        }));
        events
    }

    #[must_use]
    pub fn event_id(&self) -> EventId {
        EventId::Ticket {
            tracker: self.tracker,
            ticket_id: self.id.clone(),
            state: self.state.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

impl TryFrom<TicketInput> for Ticket {
    type Error = ValidationError;

    fn try_from(input: TicketInput) -> Result<Self, Self::Error> {
        Self::new(input)
    }
}
