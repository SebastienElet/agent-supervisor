use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, Forge,
    PartialErrorScope, RepositoryId, SCHEMA_VERSION, Timestamp, add_duration,
};

use super::{
    DigestConfig, DigestError, GRAPHQL_PARTIAL_CODE, GithubRepo, GraphqlTransport,
    RATE_LIMIT_LOW_CODE, pages,
    parser::{self, Response, make_partial_error},
    query::Page,
    should_skip_for_rate_limit,
};

pub(super) struct Session<'a, T> {
    transport: &'a T,
    min_remaining_percent: u8,
    pub result: AdapterResultInput,
    first_failure: Option<DigestError>,
}

pub(super) enum Failure {
    Fatal(DigestError),
    Partial(&'static str, String),
}

impl From<DigestError> for Failure {
    fn from(error: DigestError) -> Self {
        Self::Fatal(error)
    }
}

impl<T: GraphqlTransport> Session<'_, T> {
    pub(super) fn read(&mut self, repo: &GithubRepo, page: &Page<'_>) -> Result<Response, Failure> {
        if self.result.api_consumption.next_poll_at().is_some()
            || should_skip_for_rate_limit(
                &self.result.api_consumption,
                &self.result.collected_at,
                self.min_remaining_percent,
            )
            .is_some()
        {
            return Err(Failure::Partial(
                RATE_LIMIT_LOW_CODE,
                "GitHub quota guard stopped collection".into(),
            ));
        }
        let request = page.request(repo)?;
        let (raw, retry_after) = match self.transport.execute(&request) {
            Err(DigestError::RateLimited {
                retry_after_secs,
                response,
            }) => (Ok(response), Some(retry_after_secs)),
            result => (result, None),
        };
        let response = raw.and_then(|raw| parser::decode(std::slice::from_ref(repo), &raw));
        let page = match response {
            Ok(page) => page,
            Err(_) if retry_after.is_some() => return Err(self.throttle(retry_after)),
            Err(DigestError::HttpStatus { status: 429, .. }) => return Err(self.throttle(None)),
            Err(DigestError::HttpStatus { status: 403, body })
                if body.to_ascii_lowercase().contains("rate limit") =>
            {
                return Err(self.throttle(None));
            }
            Err(DigestError::GraphqlFailure { messages })
                if messages
                    .iter()
                    .any(|message| message.to_ascii_lowercase().contains("rate limit")) =>
            {
                return Err(self.throttle(None));
            }
            Err(
                error @ (DigestError::Timeout { .. }
                | DigestError::CommandFailed { .. }
                | DigestError::HttpStatus {
                    status: 403 | 404 | 500..=599,
                    ..
                }),
            ) => {
                let message = if let DigestError::HttpStatus { status, .. } = &error {
                    format!("GitHub returned HTTP {status}")
                } else if matches!(error, DigestError::Timeout { .. }) {
                    error.to_string()
                } else {
                    "GitHub request failed".to_owned()
                };
                self.first_failure.get_or_insert(error);
                return Err(Failure::Partial(GRAPHQL_PARTIAL_CODE, message));
            }
            Err(error) => return Err(error.into()),
        };
        self.account(&page.api_consumption)?;
        if page.rate_limited || retry_after.is_some() {
            return Err(self.throttle(retry_after));
        }
        if let Some(message) = page
            .taint
            .unlocalized
            .first()
            .or_else(|| page.taint.whole_repo.get(&0)?.first())
        {
            return Err(Failure::Partial(GRAPHQL_PARTIAL_CODE, message.clone()));
        }
        if !page
            .data
            .get("r0")
            .and_then(|value| value.get("nameWithOwner"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|name| name.eq_ignore_ascii_case(repo.repository_id().as_str()))
        {
            return Err(Failure::Partial(
                GRAPHQL_PARTIAL_CODE,
                "missing or mismatched repository identity".into(),
            ));
        }
        Ok(page)
    }

    fn account(&mut self, latest: &ApiConsumption) -> Result<(), DigestError> {
        let cost = self
            .result
            .api_consumption
            .consumed()
            .checked_add(latest.consumed())
            .ok_or(DigestError::MalformedHttpResponse {
                reason: "GraphQL rate-limit cost overflow",
            })?;
        self.result.api_consumption = ApiConsumption::new(
            ConsumptionUnit::Points,
            cost,
            latest.remaining(),
            latest.limit().map(NonZeroU64::get),
            latest.reset_at().cloned(),
        )
        .map_err(DigestError::Validation)?;
        Ok(())
    }

    fn throttle(&mut self, retry_after: Option<u64>) -> Failure {
        let delay = std::time::Duration::from_secs(retry_after.unwrap_or(60));
        match add_duration(&self.result.collected_at, delay) {
            Ok(next) => {
                self.result.api_consumption =
                    self.result.api_consumption.clone().with_next_poll_at(next);
                Failure::Partial(RATE_LIMIT_LOW_CODE, "GitHub rate limit reached".into())
            }
            Err(error) => Failure::Fatal(DigestError::Clock {
                message: error.to_string(),
            }),
        }
    }
}

pub(super) fn collect(
    config: &DigestConfig,
    merge_targets: &BTreeMap<RepositoryId, BTreeSet<String>>,
    now: Timestamp,
    transport: &impl GraphqlTransport,
) -> Result<AdapterResult, DigestError> {
    if config.repositories.is_empty() {
        return Err(DigestError::InvalidConfig {
            reason: "at least one GitHub repository is required",
        });
    }
    let mut session = Session {
        transport,
        min_remaining_percent: config.min_remaining_percent,
        first_failure: None,
        result: AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter: AdapterId::Github,
            collected_at: now,
            api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)
                .map_err(DigestError::Validation)?,
            pull_requests: Vec::new(),
            tickets: Vec::new(),
            partial_errors: Vec::new(),
        },
    };
    let empty_targets = BTreeSet::new();
    for repo in &config.repositories {
        let targets = merge_targets
            .iter()
            .find(|(candidate, _)| {
                candidate
                    .as_str()
                    .eq_ignore_ascii_case(repo.repository_id().as_str())
            })
            .map_or(&empty_targets, |(_, keys)| keys);
        match pages::collect(&mut session, repo, config.include_issues, targets) {
            Ok(()) => {}
            Err(Failure::Fatal(error)) => return Err(error),
            Err(Failure::Partial(code, message)) => {
                session.result.partial_errors.push(make_partial_error(
                    PartialErrorScope::Repository {
                        forge: Forge::Github,
                        repository: repo.repository_id().clone(),
                    },
                    code,
                    &message,
                )?);
            }
        }
    }
    if session.result.api_consumption.remaining().is_none()
        && let Some(error) = session.first_failure
    {
        return Err(error);
    }
    AdapterResult::new(session.result).map_err(DigestError::Validation)
}
