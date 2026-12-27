use std::{collections::BTreeSet, num::NonZeroU64};

use serde::{Deserialize, Serialize};

use super::{
    AdapterId, ErrorCode, EventId, ExternalId, Forge, HerdrId, NonEmptyText, PullRequest,
    PullRequestKey, PullRequestNumber, RepositoryId, Ticket, Timestamp, Tracker, ValidationError,
};

pub const SCHEMA_VERSION: u32 = 1;
pub const POLL_INTERVAL_CODE: &str = "poll_interval";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsumptionUnit {
    Points,
    Requests,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawApiConsumption")]
pub struct ApiConsumption {
    unit: ConsumptionUnit,
    consumed: u64,
    remaining: Option<u64>,
    limit: Option<NonZeroU64>,
    reset_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_poll_at: Option<Timestamp>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawApiConsumption {
    unit: ConsumptionUnit,
    consumed: u64,
    remaining: Option<u64>,
    limit: Option<u64>,
    reset_at: Option<Timestamp>,
    next_poll_at: Option<Timestamp>,
}

impl ApiConsumption {
    /// Creates a validated API consumption record.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `limit` is `Some(0)` or `remaining` exceeds `limit`.
    pub fn new(
        unit: ConsumptionUnit,
        consumed: u64,
        remaining: Option<u64>,
        limit: Option<u64>,
        reset_at: Option<Timestamp>,
    ) -> Result<Self, ValidationError> {
        let limit = match limit {
            Some(value) => Some(NonZeroU64::new(value).ok_or(ValidationError::InvalidField {
                field: "limit",
                reason: "must be >= 1 when present",
            })?),
            None => None,
        };
        if let (Some(rem), Some(lim)) = (remaining, limit)
            && rem > lim.get()
        {
            return Err(ValidationError::InvalidCombination {
                reason: "api_consumption remaining cannot exceed limit",
            });
        }
        Ok(Self {
            unit,
            consumed,
            remaining,
            limit,
            reset_at,
            next_poll_at: None,
        })
    }

    #[must_use]
    pub fn with_next_poll_at(mut self, next_poll_at: Timestamp) -> Self {
        self.next_poll_at = Some(next_poll_at);
        self
    }

    #[must_use]
    pub const fn next_poll_at(&self) -> Option<&Timestamp> {
        self.next_poll_at.as_ref()
    }

    #[must_use]
    pub const fn unit(&self) -> ConsumptionUnit {
        self.unit
    }

    #[must_use]
    pub const fn consumed(&self) -> u64 {
        self.consumed
    }

    #[must_use]
    pub const fn remaining(&self) -> Option<u64> {
        self.remaining
    }

    #[must_use]
    pub const fn limit(&self) -> Option<NonZeroU64> {
        self.limit
    }

    #[must_use]
    pub const fn reset_at(&self) -> Option<&Timestamp> {
        self.reset_at.as_ref()
    }
}

impl TryFrom<RawApiConsumption> for ApiConsumption {
    type Error = ValidationError;

    fn try_from(raw: RawApiConsumption) -> Result<Self, Self::Error> {
        let mut consumption = Self::new(
            raw.unit,
            raw.consumed,
            raw.remaining,
            raw.limit,
            raw.reset_at,
        )?;
        consumption.next_poll_at = raw.next_poll_at;
        Ok(consumption)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PartialErrorScope {
    PullRequest {
        forge: Forge,
        repository: RepositoryId,
        number: PullRequestNumber,
    },
    Repository {
        forge: Forge,
        repository: RepositoryId,
    },
    GithubIssues {
        repository: RepositoryId,
    },
    GithubPullRequests {
        repository: RepositoryId,
    },
    Ticket {
        tracker: Tracker,
        id: ExternalId,
    },
    HerdrWorkspace {
        workspace_id: HerdrId,
    },
    Adapter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartialError {
    scope: PartialErrorScope,
    code: Option<ErrorCode>,
    message: NonEmptyText,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pull_request_references: Vec<NonEmptyText>,
}

impl PartialError {
    #[must_use]
    pub const fn new(
        scope: PartialErrorScope,
        code: Option<ErrorCode>,
        message: NonEmptyText,
    ) -> Self {
        Self {
            scope,
            code,
            message,
            pull_request_references: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_pull_request_references(mut self, references: Vec<NonEmptyText>) -> Self {
        self.pull_request_references = references;
        self
    }

    #[must_use]
    pub fn references_ticket(&self, key: &str) -> bool {
        self.pull_request_references
            .iter()
            .any(|reference| crate::mentions_ticket_key(reference.as_str(), key))
    }

    #[must_use]
    pub const fn scope(&self) -> &PartialErrorScope {
        &self.scope
    }

    #[must_use]
    pub const fn code(&self) -> Option<&ErrorCode> {
        self.code.as_ref()
    }

    #[must_use]
    pub const fn message(&self) -> &NonEmptyText {
        &self.message
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterResultInput {
    pub schema_version: u32,
    pub adapter: AdapterId,
    pub collected_at: Timestamp,
    pub api_consumption: ApiConsumption,
    pub pull_requests: Vec<PullRequest>,
    pub tickets: Vec<Ticket>,
    pub partial_errors: Vec<PartialError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "AdapterResultInput")]
pub struct AdapterResult {
    schema_version: u32,
    adapter: AdapterId,
    collected_at: Timestamp,
    api_consumption: ApiConsumption,
    pull_requests: Vec<PullRequest>,
    tickets: Vec<Ticket>,
    partial_errors: Vec<PartialError>,
}

struct IndexedPartialErrors<'a> {
    prs: BTreeSet<PullRequestKey>,
    repos: BTreeSet<(Forge, &'a RepositoryId)>,
    issue_repos: BTreeSet<&'a str>,
    tickets: BTreeSet<(Tracker, &'a ExternalId)>,
}

fn index_partial_errors(
    adapter: AdapterId,
    partial_errors: &[PartialError],
) -> Result<IndexedPartialErrors<'_>, ValidationError> {
    let mut indexed = IndexedPartialErrors {
        prs: BTreeSet::new(),
        repos: BTreeSet::new(),
        issue_repos: BTreeSet::new(),
        tickets: BTreeSet::new(),
    };
    for err in partial_errors {
        match err.scope() {
            PartialErrorScope::PullRequest {
                forge,
                repository,
                number,
            } => {
                if !adapter.supports_forge(*forge) {
                    return Err(ValidationError::AdapterSourceMismatch {
                        adapter: adapter.as_str(),
                        found: forge.as_str(),
                    });
                }
                if *forge != Forge::Bitbucket || !crate::is_bitbucket_pr_detail_error(err.code()) {
                    indexed
                        .prs
                        .insert(PullRequestKey::new(*forge, repository.clone(), *number));
                }
            }
            PartialErrorScope::Repository { forge, repository } => {
                if !adapter.supports_forge(*forge) {
                    return Err(ValidationError::AdapterSourceMismatch {
                        adapter: adapter.as_str(),
                        found: forge.as_str(),
                    });
                }
                indexed.repos.insert((*forge, repository));
            }
            PartialErrorScope::GithubIssues { repository }
            | PartialErrorScope::GithubPullRequests { repository } => {
                if adapter != AdapterId::Github {
                    return Err(ValidationError::AdapterSourceMismatch {
                        adapter: adapter.as_str(),
                        found: Forge::Github.as_str(),
                    });
                }
                if matches!(err.scope(), PartialErrorScope::GithubIssues { .. }) {
                    indexed.issue_repos.insert(repository.as_str());
                } else {
                    indexed.repos.insert((Forge::Github, repository));
                }
            }
            PartialErrorScope::Ticket { tracker, id } => {
                if !adapter.supports_tracker(*tracker) {
                    return Err(ValidationError::AdapterSourceMismatch {
                        adapter: adapter.as_str(),
                        found: tracker.as_str(),
                    });
                }
                indexed.tickets.insert((*tracker, id));
            }
            PartialErrorScope::HerdrWorkspace { .. } => {
                return Err(ValidationError::AdapterSourceMismatch {
                    adapter: adapter.as_str(),
                    found: "herdr",
                });
            }
            PartialErrorScope::Adapter => {}
        }
    }
    Ok(indexed)
}

fn validate_pull_requests(
    adapter: AdapterId,
    pull_requests: &[PullRequest],
    errors: &IndexedPartialErrors<'_>,
) -> Result<(), ValidationError> {
    let mut seen_prs = BTreeSet::new();
    for pr in pull_requests {
        if !adapter.supports_forge(pr.forge()) {
            return Err(ValidationError::AdapterSourceMismatch {
                adapter: adapter.as_str(),
                found: pr.forge().as_str(),
            });
        }
        let key = pr.key();
        if !seen_prs.insert(key.clone()) {
            return Err(ValidationError::DuplicateIdentifier {
                kind: "pull_request",
                id: key.to_string(),
            });
        }
        if errors.prs.contains(&key) {
            return Err(ValidationError::ConflictingPartialError {
                scope: key.to_string(),
            });
        }
        if errors.repos.contains(&(pr.forge(), pr.repository())) {
            return Err(ValidationError::ConflictingPartialError {
                scope: format!("{}:{}", pr.forge(), pr.repository()),
            });
        }
    }
    Ok(())
}

fn validate_tickets(
    adapter: AdapterId,
    tickets: &[Ticket],
    errors: &IndexedPartialErrors<'_>,
) -> Result<(), ValidationError> {
    let mut seen_tickets = BTreeSet::new();
    for ticket in tickets {
        if !adapter.supports_tracker(ticket.tracker()) {
            return Err(ValidationError::AdapterSourceMismatch {
                adapter: adapter.as_str(),
                found: ticket.tracker().as_str(),
            });
        }
        let key = (ticket.tracker(), ticket.id());
        if !seen_tickets.insert(key) {
            return Err(ValidationError::DuplicateIdentifier {
                kind: "ticket",
                id: format!("{}:{}", ticket.tracker(), ticket.id()),
            });
        }
        if errors.tickets.contains(&key)
            || (ticket.tracker() == Tracker::GithubIssues
                && ticket
                    .key()
                    .as_str()
                    .rsplit_once('#')
                    .is_some_and(|(repo, _)| errors.issue_repos.contains(repo)))
        {
            return Err(ValidationError::ConflictingPartialError {
                scope: format!("{}:{}", ticket.tracker(), ticket.id()),
            });
        }
    }
    Ok(())
}

impl AdapterResult {
    /// Creates a validated normalized adapter result.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `schema_version` is unsupported, items or partial errors do
    /// not match `adapter`, duplicate PRs/tickets appear, or an item overlaps a partial error.
    pub fn new(input: AdapterResultInput) -> Result<Self, ValidationError> {
        if input.schema_version != SCHEMA_VERSION {
            return Err(ValidationError::UnsupportedSchemaVersion {
                found: input.schema_version,
                expected: SCHEMA_VERSION,
            });
        }

        let indexed_errors = index_partial_errors(input.adapter, &input.partial_errors)?;
        validate_pull_requests(input.adapter, &input.pull_requests, &indexed_errors)?;
        validate_tickets(input.adapter, &input.tickets, &indexed_errors)?;

        Ok(Self {
            schema_version: input.schema_version,
            adapter: input.adapter,
            collected_at: input.collected_at,
            api_consumption: input.api_consumption,
            pull_requests: input.pull_requests,
            tickets: input.tickets,
            partial_errors: input.partial_errors,
        })
    }

    #[must_use]
    pub const fn schema_version(&self) -> u32 {
        self.schema_version
    }

    #[must_use]
    pub const fn adapter(&self) -> AdapterId {
        self.adapter
    }

    #[must_use]
    pub const fn collected_at(&self) -> &Timestamp {
        &self.collected_at
    }

    #[must_use]
    pub const fn api_consumption(&self) -> &ApiConsumption {
        &self.api_consumption
    }

    #[must_use]
    pub fn pull_requests(&self) -> &[PullRequest] {
        &self.pull_requests
    }

    pub fn set_ticket_forge_pull_request_evidence(
        &mut self,
        evidence: &std::collections::BTreeMap<crate::TicketKey, crate::ForgePullRequestEvidence>,
    ) {
        for ticket in &mut self.tickets {
            ticket.set_forge_pull_request_evidence(evidence.get(ticket.key()).copied());
        }
    }

    pub fn reconcile_ticket_forge_observations(
        &mut self,
        mut observations: impl FnMut(&Ticket) -> (bool, Vec<PullRequestKey>, Vec<String>),
    ) {
        for ticket in &mut self.tickets {
            let (open, links, merged) = observations(ticket);
            ticket.reconcile_forge_observations(open, &links, &merged);
        }
    }

    #[must_use]
    pub fn tickets(&self) -> &[Ticket] {
        &self.tickets
    }

    #[must_use]
    pub fn partial_errors(&self) -> &[PartialError] {
        &self.partial_errors
    }

    pub fn degrading_partial_errors(&self) -> impl Iterator<Item = &PartialError> {
        self.partial_errors.iter().filter(|error| {
            !(self.adapter == AdapterId::Bitbucket
                && error.scope() == &PartialErrorScope::Adapter
                && error.code().map(ErrorCode::as_str) == Some(POLL_INTERVAL_CODE))
        })
    }

    #[must_use]
    pub const fn is_partial(&self) -> bool {
        !self.partial_errors.is_empty()
    }

    #[must_use]
    pub fn event_ids(&self) -> Vec<EventId> {
        let mut ids = Vec::new();
        for pr in &self.pull_requests {
            ids.extend(pr.event_ids());
        }
        for ticket in &self.tickets {
            ids.extend(ticket.event_ids());
        }
        ids
    }
}

impl TryFrom<AdapterResultInput> for AdapterResult {
    type Error = ValidationError;

    fn try_from(input: AdapterResultInput) -> Result<Self, Self::Error> {
        Self::new(input)
    }
}
