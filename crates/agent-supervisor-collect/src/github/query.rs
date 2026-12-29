use serde::Serialize;
use serde_json::{Map, Value};

use agent_supervisor_domain::RepositoryId;

use super::{
    DigestError,
    selection::{
        DETAIL_THREADS, ISSUE_CONTINUATION, ISSUE_PAGE, NODE_BUDGET, OVER_BUDGET, PR_PAGE,
        Selection, THREADS, issue, pull_request,
    },
};

pub(super) use super::selection::{ISSUE_CONTINUATIONS, PR_LIMIT};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GithubRepo {
    repository: RepositoryId,
    owner: String,
    name: String,
}

impl GithubRepo {
    /// Parses a GitHub `owner/name` repository slug (strictly two segments).
    ///
    /// # Errors
    /// Returns [`DigestError::InvalidRepository`] if the slug is not a valid two-segment GitHub repository.
    pub fn parse(raw: &str) -> Result<Self, DigestError> {
        let repository = RepositoryId::parse(raw).map_err(|_| DigestError::InvalidRepository {
            raw: raw.to_owned(),
            reason: "must be a valid repository identifier",
        })?;
        Self::from_repository_id(&repository)
    }

    /// Converts a validated [`RepositoryId`] into a two-segment GitHub repository target.
    ///
    /// # Errors
    /// Returns [`DigestError::InvalidRepository`] if `repo` has more than two `/`-separated segments.
    fn from_repository_id(repo: &RepositoryId) -> Result<Self, DigestError> {
        let raw = repo.as_str();
        let (owner, name) = raw
            .split_once('/')
            .ok_or_else(|| DigestError::InvalidRepository {
                raw: raw.to_owned(),
                reason: "must contain `owner/name`",
            })?;
        if name.contains('/') {
            return Err(DigestError::InvalidRepository {
                raw: raw.to_owned(),
                reason: "GitHub repositories must have exactly two segments (`owner/name`)",
            });
        }
        Ok(Self {
            repository: repo.clone(),
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }

    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn repository_id(&self) -> &RepositoryId {
        &self.repository
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GraphqlRequest {
    pub query: String,
    pub variables: Map<String, Value>,
}

#[must_use]
pub(super) fn repo_alias(index: usize) -> String {
    format!("r{index}")
}

/// Builds the first page for a single repository.
///
/// # Errors
/// Returns an error for an invalid repository count or an unsafe query.
pub fn build_graphql_request(
    repos: &[GithubRepo],
    include_issues: bool,
) -> Result<GraphqlRequest, DigestError> {
    let [repo] = repos else {
        return Err(DigestError::InvalidConfig {
            reason: "a digest request requires exactly one GitHub repository",
        });
    };
    Page::Initial { include_issues }.request(repo)
}

pub(super) enum Page<'a> {
    Initial { include_issues: bool },
    PullRequests(&'a str),
    Issues(&'a str),
    Detail(u64),
    MergedPullRequests,
}

impl Page<'_> {
    pub(super) fn request(&self, repo: &GithubRepo) -> Result<GraphqlRequest, DigestError> {
        self.build(repo, NODE_BUDGET)
    }

    fn build(&self, repo: &GithubRepo, budget: u32) -> Result<GraphqlRequest, DigestError> {
        let mut variables = Map::from_iter([
            ("owner".into(), Value::from(repo.owner())),
            ("name".into(), Value::from(repo.name())),
        ]);
        let mut fields = Selection::new("nameWithOwner");
        let extra = match self {
            Self::Initial { include_issues } => {
                fields.open("pullRequests", PR_PAGE, false, &pull_request(THREADS)?)?;
                if *include_issues {
                    fields.open("issues", ISSUE_PAGE, false, &issue()?)?;
                }
                ""
            }
            Self::PullRequests(cursor) => {
                variables.insert("cursor".into(), Value::from(*cursor));
                fields.open("pullRequests", PR_PAGE, true, &pull_request(THREADS)?)?;
                ", $cursor: String!"
            }
            Self::Issues(cursor) => {
                variables.insert("cursor".into(), Value::from(*cursor));
                fields.open("issues", ISSUE_CONTINUATION, true, &issue()?)?;
                ", $cursor: String!"
            }
            Self::Detail(number) => {
                variables.insert("number".into(), Value::from(*number));
                fields.nested(
                    "pullRequest(number: $number)",
                    &pull_request(DETAIL_THREADS)?,
                )?;
                ", $number: Int!"
            }
            Self::MergedPullRequests => {
                fields.text.push_str(" defaultBranchRef { name }");
                fields.connection(
                    "pullRequests",
                    25,
                    ", states: [MERGED], orderBy: { field: UPDATED_AT, direction: DESC }",
                    &Selection::new(
                        "number title state isDraft headRefOid headRefName baseRefName updatedAt author { login }",
                    ),
                )?;
                ""
            }
        };
        if fields.nodes > budget {
            return Err(OVER_BUDGET);
        }
        let query = format!(
            "query($owner: String!, $name: String!{extra}) {{
              rateLimit {{ cost remaining limit resetAt }}
              r0: repository(owner: $owner, name: $name) {{ {} }}
            }}",
            fields.text
        );
        Ok(GraphqlRequest { query, variables })
    }
}

#[cfg(test)]
#[path = "query_tests.rs"]
mod tests;
