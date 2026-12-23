mod config;
mod parser;
mod transport;

use std::{error::Error, fmt, time::Duration};

use serde_json::Value;

use crate::polling::POLL_INTERVAL_CODE;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, ErrorCode,
    Forge, NonEmptyText, PartialError, PartialErrorScope, PullRequest, PullRequestNumber,
    RepositoryId, SCHEMA_VERSION, Timestamp, ValidationError, add_duration,
};

pub use config::{BitbucketConfig, BitbucketEdition};
pub use transport::{BktCliTransport, BktTransport};

#[derive(Debug)]
pub enum BitbucketError {
    InvalidConfig(&'static str),
    Transport(String),
    InvalidResponse(String),
    Validation(ValidationError),
}

impl fmt::Display for BitbucketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(message) => write!(f, "invalid Bitbucket configuration: {message}"),
            Self::Transport(message) => write!(f, "bkt transport failed: {message}"),
            Self::InvalidResponse(message) => write!(f, "invalid Bitbucket response: {message}"),
            Self::Validation(error) => write!(f, "normalized state validation failed: {error}"),
        }
    }
}

impl Error for BitbucketError {}

impl From<ValidationError> for BitbucketError {
    fn from(error: ValidationError) -> Self {
        Self::Validation(error)
    }
}

struct Pass<'a, T> {
    transport: &'a T,
    edition: BitbucketEdition,
    consumed: u64,
    budget: u64,
}

impl<T: BktTransport> Pass<'_, T> {
    fn get(&mut self, path: &str) -> Result<Value, BitbucketError> {
        if self.consumed >= self.budget {
            return Err(BitbucketError::InvalidResponse(
                "request budget exhausted".to_owned(),
            ));
        }
        self.consumed += 1;
        let response = self.transport.get(path)?;
        serde_json::from_str(&response)
            .map_err(|error| BitbucketError::InvalidResponse(error.to_string()))
    }

    fn list(&mut self, path: &str) -> Result<Vec<Value>, BitbucketError> {
        let value = self.get(path)?;
        match self.edition {
            BitbucketEdition::Cloud => {
                if value.get("next").is_some_and(|next| !next.is_null()) {
                    return Err(BitbucketError::InvalidResponse(
                        "truncated Cloud page".to_owned(),
                    ));
                }
            }
            BitbucketEdition::DataCenter => {
                if value.get("isLastPage").and_then(Value::as_bool) != Some(true) {
                    return Err(BitbucketError::InvalidResponse(
                        "truncated or missing Data Center page metadata".to_owned(),
                    ));
                }
            }
        }
        value
            .get("values")
            .and_then(Value::as_array)
            .cloned()
            .filter(|values| values.len() <= 100)
            .ok_or_else(|| {
                BitbucketError::InvalidResponse("missing or oversized values array".to_owned())
            })
    }

    fn discover_repositories(&mut self) -> Result<Vec<RepositoryId>, BitbucketError> {
        let user = self.get("/user")?;
        let uuid = parser::string(&user, "uuid")?;
        let mut repositories = std::collections::BTreeSet::new();
        let mut seen_workspaces = std::collections::BTreeSet::new();
        for access in self.list("/user/workspaces?pagelen=100")? {
            let workspace =
                parser::string(access.get("workspace").unwrap_or(&Value::Null), "slug")?;
            if !seen_workspaces.insert(workspace.to_owned()) {
                continue;
            }
            let path = format!(
                "/workspaces/{}/pullrequests/{}?state=OPEN&pagelen=100",
                parser::encode(workspace),
                parser::encode(uuid)
            );
            for pr in self.list(&path)? {
                if parser::string(&pr, "state")? != "OPEN"
                    || parser::string(pr.get("author").unwrap_or(&Value::Null), "uuid")? != uuid
                {
                    continue;
                }
                let name = parser::string(
                    pr.pointer("/destination/repository")
                        .unwrap_or(&Value::Null),
                    "full_name",
                )?;
                let repository = RepositoryId::parse(name.to_ascii_lowercase())?;
                if repository.as_str().split('/').count() != 2 {
                    return Err(BitbucketError::InvalidResponse(
                        "invalid discovered repository".to_owned(),
                    ));
                }
                repositories.insert(repository);
            }
        }
        Ok(repositories.into_iter().collect())
    }

    fn collect_repository(
        &mut self,
        repository: &RepositoryId,
        pull_requests: &mut Vec<PullRequest>,
        errors: &mut Vec<PartialError>,
    ) -> Result<(), BitbucketError> {
        let root = self.edition.repo_path(repository);
        let path = match self.edition {
            BitbucketEdition::Cloud => format!("{root}/pullrequests?state=OPEN&pagelen=100"),
            BitbucketEdition::DataCenter => format!("{root}/pull-requests?state=OPEN&limit=100"),
        };
        let scope = PartialErrorScope::Repository {
            forge: Forge::Bitbucket,
            repository: repository.clone(),
        };
        let raw_prs = match self.list(&path) {
            Ok(prs) => prs,
            Err(error) => {
                errors.push(partial_error(
                    scope,
                    "bitbucket_partial",
                    &error.to_string(),
                )?);
                return Ok(());
            }
        };
        let mut seen = std::collections::BTreeSet::new();
        let numbers = raw_prs
            .iter()
            .map(|pr| {
                parser::integer(pr, "id")
                    .and_then(|id| PullRequestNumber::new(id).map_err(Into::into))
            })
            .collect::<Result<Vec<_>, _>>();
        let numbers = match numbers {
            Ok(numbers) if numbers.iter().all(|number| seen.insert(*number)) => numbers,
            _ => {
                errors.push(partial_error(
                    scope,
                    "bitbucket_partial",
                    "invalid or duplicate pull request identifiers",
                )?);
                return Ok(());
            }
        };
        for (raw, number) in raw_prs.iter().zip(numbers) {
            match self.collect_pr(repository, raw) {
                Ok(pr) => pull_requests.push(pr),
                Err(error) => errors.push(partial_error(
                    PartialErrorScope::PullRequest {
                        forge: Forge::Bitbucket,
                        repository: repository.clone(),
                        number,
                    },
                    "bitbucket_partial",
                    &error.to_string(),
                )?),
            }
        }
        Ok(())
    }

    fn collect_pr(
        &mut self,
        repository: &RepositoryId,
        raw: &Value,
    ) -> Result<PullRequest, BitbucketError> {
        let mut input = parser::pull_request(repository, raw, self.edition)?;
        let root = self.edition.repo_path(repository);
        let number = input.number;
        let sha = &input.head_sha;
        let (status_path, comments_path, tasks_path) = match self.edition {
            BitbucketEdition::Cloud => {
                let pr = format!("{root}/pullrequests/{number}");
                (
                    format!("{root}/commit/{sha}/statuses?pagelen=100"),
                    format!("{pr}/comments?pagelen=100"),
                    format!("{pr}/tasks?pagelen=100"),
                )
            }
            BitbucketEdition::DataCenter => {
                let pr = format!("{root}/pull-requests/{number}");
                (
                    format!("/rest/build-status/1.0/commits/{sha}?limit=100"),
                    format!("{pr}/activities?limit=100"),
                    format!("{pr}/blocker-comments?limit=100"),
                )
            }
        };
        for status in self.list(&status_path)? {
            input
                .ci_runs
                .push(parser::commit_status(&status, self.edition)?);
        }
        let comments = self.list(&comments_path)?;
        parser::comments(&comments, self.edition, &mut input.comments)?;
        for task in self.list(&tasks_path)? {
            input.tasks.push(parser::task(&task, self.edition)?);
        }
        if self.edition == BitbucketEdition::Cloud {
            let pipelines = self.list(&format!(
                "{root}/pipelines?target.commit.hash={sha}&pagelen=100"
            ))?;
            for pipeline in pipelines {
                parser::check_pipeline_head(&pipeline, &input.head_sha)?;
                let uuid = parser::string(&pipeline, "uuid")?;
                let steps = self.list(&format!(
                    "{root}/pipelines/{}/steps?pagelen=100",
                    parser::encode(uuid)
                ))?;
                input.ci_runs.extend(parser::pipeline(&pipeline, &steps)?);
            }
        }
        PullRequest::new(input).map_err(Into::into)
    }
}

/// Collects Bitbucket facts through the locally authenticated `bkt` CLI.
///
/// # Errors
/// Returns an error for an incompatible previous result, invalid polling clock or normalized result.
pub fn digest_bitbucket(
    config: &BitbucketConfig,
    previous: Option<&AdapterResult>,
    collected_at: Timestamp,
    transport: &impl BktTransport,
) -> Result<AdapterResult, BitbucketError> {
    if let Some(previous) = previous {
        if previous.adapter() != AdapterId::Bitbucket {
            return Err(BitbucketError::InvalidConfig(
                "previous state must be a Bitbucket AdapterResult",
            ));
        }
        let next_poll = add_duration(
            previous.collected_at(),
            Duration::from_secs(config.poll_interval_secs()),
        )
        .map_err(|error| BitbucketError::InvalidResponse(error.to_string()))?;
        if collected_at < next_poll {
            let mut errors: Vec<_> = previous
                .partial_errors()
                .iter()
                .filter(|error| error.code().map(ErrorCode::as_str) != Some(POLL_INTERVAL_CODE))
                .cloned()
                .collect();
            errors.push(partial_error(
                PartialErrorScope::Adapter,
                POLL_INTERVAL_CODE,
                "pass skipped until polling interval elapses",
            )?);
            return result(
                config,
                previous.collected_at().clone(),
                0,
                previous.pull_requests().to_vec(),
                errors,
            );
        }
    }
    let mut pass = Pass {
        transport,
        edition: config.edition(),
        consumed: 0,
        budget: config.max_requests_per_pass(),
    };
    let mut pull_requests = Vec::new();
    let mut errors = Vec::new();
    let mut repositories: std::collections::BTreeSet<_> =
        config.repositories().iter().cloned().collect();
    if config.discover() {
        match pass.discover_repositories() {
            Ok(discovered) => repositories.extend(discovered),
            Err(error) => {
                return result(
                    config,
                    collected_at,
                    pass.consumed,
                    Vec::new(),
                    vec![partial_error(
                        PartialErrorScope::Adapter,
                        "bitbucket_discovery_partial",
                        &error.to_string(),
                    )?],
                );
            }
        }
    }
    for repository in &repositories {
        pass.collect_repository(repository, &mut pull_requests, &mut errors)?;
    }
    result(config, collected_at, pass.consumed, pull_requests, errors)
}

fn partial_error(
    scope: PartialErrorScope,
    code: &str,
    message: &str,
) -> Result<PartialError, BitbucketError> {
    Ok(PartialError::new(
        scope,
        Some(ErrorCode::parse(code)?),
        NonEmptyText::parse(message.replace(['\n', '\r', '\t'], " "))?,
    ))
}

fn result(
    config: &BitbucketConfig,
    collected_at: Timestamp,
    consumed: u64,
    pull_requests: Vec<PullRequest>,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, BitbucketError> {
    AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Bitbucket,
        collected_at,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Requests,
            consumed,
            None,
            Some(config.requests_per_hour()),
            None,
        )?,
        pull_requests,
        tickets: Vec::new(),
        partial_errors,
    })
    .map_err(Into::into)
}
