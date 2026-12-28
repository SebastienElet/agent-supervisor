use std::fmt::Write as _;

use serde::Serialize;
use serde_json::{Map, Value};

use agent_supervisor_domain::RepositoryId;

use super::DigestError;

const PR_PAGE: u32 = 5;
pub(super) const PR_LIMIT: usize = 25;
const ISSUE_PAGE: u32 = 20;
const ISSUE_CONTINUATION: u32 = 60;
pub(super) const ISSUE_CONTINUATIONS: usize = 100;
const COMMITS: u32 = 1;
const CONTEXTS: u32 = 50;
const REVIEWS: u32 = 50;
const PR_COMMENTS: u32 = 50;
const THREADS: u32 = 10;
const DETAIL_THREADS: u32 = 50;
const THREAD_COMMENTS: u32 = 20;
const ISSUE_METADATA: u32 = 100;
const ISSUE_COMMENTS: u32 = 20;
const NODE_BUDGET: u32 = 50_000;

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
    pub fn from_repository_id(repo: &RepositoryId) -> Result<Self, DigestError> {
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
pub fn repo_alias(index: usize) -> String {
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
            Self::PullRequests(cursor) | Self::Issues(cursor) => {
                variables.insert("cursor".into(), Value::from(*cursor));
                if matches!(self, Self::Issues(_)) {
                    fields.open("issues", ISSUE_CONTINUATION, true, &issue()?)?;
                } else {
                    fields.open("pullRequests", PR_PAGE, true, &pull_request(THREADS)?)?;
                }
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

struct Selection {
    text: String,
    nodes: u32,
}

const OVER_BUDGET: DigestError = DigestError::InvalidConfig {
    reason: "GitHub digest exceeds the GraphQL node budget",
};

impl Selection {
    fn new(fields: &str) -> Self {
        Self {
            text: fields.to_owned(),
            nodes: 0,
        }
    }

    fn account(&mut self, nodes: u32) -> Result<(), DigestError> {
        self.nodes = self.nodes.checked_add(nodes).ok_or(OVER_BUDGET)?;
        Ok(())
    }

    fn nested(&mut self, name: &str, fields: &Self) -> Result<(), DigestError> {
        self.account(fields.nodes)?;
        let _ = write!(self.text, " {name} {{ {} }}", fields.text);
        Ok(())
    }

    fn open(
        &mut self,
        name: &str,
        size: u32,
        after: bool,
        fields: &Self,
    ) -> Result<(), DigestError> {
        let cursor = if after { ", after: $cursor" } else { "" };
        self.connection(
            name,
            size,
            &format!(", states: [OPEN], orderBy: {{ field: CREATED_AT, direction: ASC }}{cursor}"),
            fields,
        )
    }

    fn connection(
        &mut self,
        name: &str,
        size: u32,
        args: &str,
        fields: &Self,
    ) -> Result<(), DigestError> {
        if !(1..=100).contains(&size) {
            return Err(DigestError::InvalidConfig {
                reason: "GraphQL page size must be between 1 and 100",
            });
        }
        let nodes = fields
            .nodes
            .checked_add(1)
            .and_then(|n| size.checked_mul(n))
            .ok_or(OVER_BUDGET)?;
        self.account(nodes)?;
        let (bound, info) = if name == "commits" {
            ("last", "")
        } else if args.is_empty() {
            ("first", "pageInfo { hasNextPage }")
        } else {
            ("first", "pageInfo { hasNextPage endCursor }")
        };
        let _ = write!(
            self.text,
            " {name}({bound}: {size}{args}) {{ {info} nodes {{ {} }} }}",
            fields.text
        );
        Ok(())
    }
}

fn comments() -> Selection {
    Selection::new("id createdAt updatedAt author { login }")
}

fn pull_request(threads: u32) -> Result<Selection, DigestError> {
    let mut pr = Selection::new(
        "number title state isDraft headRefOid headRefName baseRefName updatedAt author { login }",
    );
    let mut rollup = Selection::new("");
    rollup.connection(
        "contexts",
        CONTEXTS,
        "",
        &Selection::new(
            "
        __typename
        ... on CheckRun {
            id databaseId name status conclusion completedAt startedAt
            checkSuite { workflowRun { runAttempt } }
        }
        ... on StatusContext { id context state createdAt updatedAt }
    ",
        ),
    )?;
    let mut commit = Selection::new("oid");
    commit.nested("statusCheckRollup", &rollup)?;
    let mut latest = Selection::new("");
    latest.nested("commit", &commit)?;
    pr.connection("commits", COMMITS, "", &latest)?;
    pr.connection(
        "reviews",
        REVIEWS,
        "",
        &Selection::new("id state submittedAt author { login }"),
    )?;
    pr.connection(
        "reviewRequests",
        20,
        "",
        &Selection::new(
            "requestedReviewer { __typename ... on User { login databaseId } ... on Team { slug } ... on Bot { login } ... on Mannequin { login } }",
        ),
    )?;
    pr.connection("comments", PR_COMMENTS, "", &comments())?;
    let mut thread = Selection::new("id isResolved isOutdated");
    thread.connection("comments", THREAD_COMMENTS, "", &comments())?;
    pr.connection("reviewThreads", threads, "", &thread)?;
    Ok(pr)
}

fn issue() -> Result<Selection, DigestError> {
    let mut issue =
        Selection::new("id number title state updatedAt body createdAt author { login }");
    for (field, selection) in [
        ("assignees", "login"),
        ("labels", "name"),
        (
            "projectItems",
            r#"fieldValueByName(name: "Priority") { ... on ProjectV2ItemFieldSingleSelectValue { name } }"#,
        ),
        (
            "issueFieldValues",
            "... on IssueFieldSingleSelectValue { name field { ... on IssueFieldSingleSelect { name } } }",
        ),
        (
            "closedByPullRequestsReferences",
            "state number repository { nameWithOwner }",
        ),
    ] {
        issue.connection(field, ISSUE_METADATA, "", &Selection::new(selection))?;
    }
    let mut blocked_by = Selection::new(
        "number state stateReason repository { nameWithOwner defaultBranchRef { name } }",
    );
    blocked_by.connection(
        "closedByPullRequestsReferences",
        5,
        "",
        &Selection::new("state baseRefName"),
    )?;
    issue.connection("blockedBy", 20, "", &blocked_by)?;
    issue.connection("comments", ISSUE_COMMENTS, "", &comments())?;
    Ok(issue)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_page_requires_its_full_node_budget() -> Result<(), DigestError> {
        let repo = GithubRepo::parse("example/project")?;
        for (page, expected) in [
            (
                Page::Initial {
                    include_issues: true,
                },
                14_730,
            ),
            (
                Page::Initial {
                    include_issues: false,
                },
                1_910,
            ),
            (Page::Issues("after"), 38_460),
            (Page::PullRequests("after"), 1_910),
            (Page::Detail(42), 1_221),
            (Page::MergedPullRequests, 25),
        ] {
            assert_eq!(page.build(&repo, expected)?, page.request(&repo)?);
            assert_eq!(page.build(&repo, expected - 1), Err(OVER_BUDGET));
        }
        Ok(())
    }

    #[test]
    fn invalid_bounds_and_arithmetic_overflow_are_rejected() -> Result<(), DigestError> {
        for size in [0, 101, u32::MAX] {
            assert!(
                Selection::new("")
                    .open("issues", size, false, &issue()?)
                    .is_err()
            );
        }
        let mut fields = Selection::new("");
        fields.nodes = u32::MAX;
        assert_eq!(fields.nested("issue", &issue()?), Err(OVER_BUDGET));
        assert_eq!(
            Selection::new("").open("issues", 1, true, &fields),
            Err(OVER_BUDGET)
        );
        fields.nodes = u32::MAX - 1;
        assert_eq!(
            Selection::new("").open("issues", 2, true, &fields),
            Err(OVER_BUDGET)
        );
        Ok(())
    }
}
