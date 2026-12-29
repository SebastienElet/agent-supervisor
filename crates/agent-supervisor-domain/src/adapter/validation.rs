use std::collections::BTreeSet;

use crate::{
    AdapterId, ExternalId, Forge, PullRequest, PullRequestKey, RepositoryId, Ticket, Tracker,
    ValidationError,
};

use super::{AdapterResultInput, PartialError, PartialErrorScope, SCHEMA_VERSION};

struct IndexedPartialErrors<'a> {
    prs: BTreeSet<PullRequestKey>,
    repos: BTreeSet<(Forge, &'a RepositoryId)>,
    issue_repos: BTreeSet<&'a str>,
    tickets: BTreeSet<(Tracker, &'a ExternalId)>,
}

pub(super) fn validate_adapter_result(input: &AdapterResultInput) -> Result<(), ValidationError> {
    if input.schema_version != SCHEMA_VERSION {
        return Err(ValidationError::UnsupportedSchemaVersion {
            found: input.schema_version,
            expected: SCHEMA_VERSION,
        });
    }

    let indexed_errors = index_partial_errors(input.adapter, &input.partial_errors)?;
    validate_pull_requests(input.adapter, &input.pull_requests, &indexed_errors)?;
    validate_tickets(input.adapter, &input.tickets, &indexed_errors)
}

const fn require_forge(adapter: AdapterId, forge: Forge) -> Result<(), ValidationError> {
    if adapter.supports_forge(forge) {
        Ok(())
    } else {
        Err(ValidationError::AdapterSourceMismatch {
            adapter: adapter.as_str(),
            found: forge.as_str(),
        })
    }
}

const fn require_tracker(adapter: AdapterId, tracker: Tracker) -> Result<(), ValidationError> {
    if adapter.supports_tracker(tracker) {
        Ok(())
    } else {
        Err(ValidationError::AdapterSourceMismatch {
            adapter: adapter.as_str(),
            found: tracker.as_str(),
        })
    }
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
                require_forge(adapter, *forge)?;
                if *forge != Forge::Bitbucket || !crate::is_bitbucket_pr_detail_error(err.code()) {
                    indexed
                        .prs
                        .insert(PullRequestKey::new(*forge, repository.clone(), *number));
                }
            }
            PartialErrorScope::Repository { forge, repository } => {
                require_forge(adapter, *forge)?;
                indexed.repos.insert((*forge, repository));
            }
            PartialErrorScope::GithubIssues { repository } => {
                require_forge(adapter, Forge::Github)?;
                indexed.issue_repos.insert(repository.as_str());
            }
            PartialErrorScope::GithubPullRequests { repository } => {
                require_forge(adapter, Forge::Github)?;
                indexed.repos.insert((Forge::Github, repository));
            }
            PartialErrorScope::Ticket { tracker, id } => {
                require_tracker(adapter, *tracker)?;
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
        require_forge(adapter, pr.forge())?;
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
        require_tracker(adapter, ticket.tracker())?;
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
