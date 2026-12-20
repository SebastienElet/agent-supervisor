use std::fmt::Write as _;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::state::RepositoryId;

use super::DigestError;

const MAX_PULL_REQUESTS_PER_REPO: u32 = 25;
const MAX_CHECK_CONTEXTS_PER_PR: u32 = 50;
const MAX_REVIEWS_PER_PR: u32 = 50;
const MAX_COMMENTS_PER_PR: u32 = 50;
const MAX_THREADS_PER_PR: u32 = 50;
const MAX_COMMENTS_PER_THREAD: u32 = 20;
const MAX_ISSUES_PER_REPO: u32 = 50;
const MAX_COMMENTS_PER_ISSUE: u32 = 20;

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

/// Builds a single GraphQL query and variable map for all target repositories.
///
/// Fetches open pull requests (head SHA, CI runs with attempt, reviews, comments, threads),
/// optional open GitHub Issues, and `rateLimit` metadata in one request.
///
/// # Errors
/// Returns [`DigestError::InvalidConfig`] if `repos` is empty.
pub fn build_graphql_request(
    repos: &[GithubRepo],
    include_issues: bool,
) -> Result<GraphqlRequest, DigestError> {
    if repos.is_empty() {
        return Err(DigestError::InvalidConfig {
            reason: "at least one GitHub repository is required",
        });
    }

    let mut variable_defs = Vec::with_capacity(repos.len().saturating_mul(2));
    let mut variables = Map::with_capacity(repos.len().saturating_mul(2));
    for (idx, repo) in repos.iter().enumerate() {
        let owner_var = format!("owner{idx}");
        let name_var = format!("name{idx}");
        variable_defs.push(format!("${owner_var}: String!"));
        variable_defs.push(format!("${name_var}: String!"));
        variables.insert(owner_var, Value::String(repo.owner().to_owned()));
        variables.insert(name_var, Value::String(repo.name().to_owned()));
        if include_issues {
            variable_defs.push(format!("$issuesCursor{idx}: String"));
            variables.insert(format!("issuesCursor{idx}"), Value::Null);
        }
    }

    let mut query = String::new();
    let _ = writeln!(query, "query({}) {{", variable_defs.join(", "));
    query.push_str("  rateLimit {\n    cost\n    remaining\n    limit\n    resetAt\n  }\n");

    for idx in 0..repos.len() {
        append_repository_selection(&mut query, idx, include_issues);
    }

    query.push_str("}\n");

    Ok(GraphqlRequest { query, variables })
}

fn append_repository_selection(query: &mut String, idx: usize, include_issues: bool) {
    let alias = repo_alias(idx);
    let _ = writeln!(
        query,
        "  {alias}: repository(owner: $owner{idx}, name: $name{idx}) {{"
    );
    query.push_str("    nameWithOwner\n");
    append_pull_requests_selection(query);
    if include_issues {
        append_issues_selection(query, idx);
    }
    query.push_str("  }\n");
}

fn append_pull_requests_selection(query: &mut String) {
    let _ = writeln!(
        query,
        "    pullRequests(first: {MAX_PULL_REQUESTS_PER_REPO}, states: [OPEN], orderBy: {{ field: UPDATED_AT, direction: DESC }}) {{"
    );
    query.push_str("      pageInfo { hasNextPage }\n");
    query.push_str("      nodes {\n");
    query.push_str("        number\n");
    query.push_str("        title\n");
    query.push_str("        state\n");
    query.push_str("        isDraft\n");
    query.push_str("        headRefOid\n");
    query.push_str("        updatedAt\n");
    query.push_str("        author { login }\n");
    append_commits_selection(query);
    let _ = writeln!(query, "        reviews(first: {MAX_REVIEWS_PER_PR}) {{");
    query.push_str("          pageInfo { hasNextPage }\n");
    query.push_str("          nodes {\n");
    query.push_str("            id\n");
    query.push_str("            state\n");
    query.push_str("            submittedAt\n");
    query.push_str("            author { login }\n");
    query.push_str("          }\n");
    query.push_str("        }\n");
    let _ = writeln!(query, "        comments(first: {MAX_COMMENTS_PER_PR}) {{");
    query.push_str("          pageInfo { hasNextPage }\n");
    query.push_str("          nodes {\n");
    query.push_str("            id\n");
    query.push_str("            createdAt\n");
    query.push_str("            updatedAt\n");
    query.push_str("            author { login }\n");
    query.push_str("          }\n");
    query.push_str("        }\n");
    let _ = writeln!(
        query,
        "        reviewThreads(first: {MAX_THREADS_PER_PR}) {{"
    );
    query.push_str("          pageInfo { hasNextPage }\n");
    query.push_str("          nodes {\n");
    query.push_str("            id\n");
    query.push_str("            isResolved\n");
    query.push_str("            isOutdated\n");
    let _ = writeln!(
        query,
        "            comments(first: {MAX_COMMENTS_PER_THREAD}) {{"
    );
    query.push_str("              pageInfo { hasNextPage }\n");
    query.push_str("              nodes {\n");
    query.push_str("                id\n");
    query.push_str("                createdAt\n");
    query.push_str("                updatedAt\n");
    query.push_str("                author { login }\n");
    query.push_str("              }\n");
    query.push_str("            }\n");
    query.push_str("          }\n");
    query.push_str("        }\n");
    query.push_str("      }\n");
    query.push_str("    }\n");
}

fn append_commits_selection(query: &mut String) {
    query.push_str("        commits(last: 1) {\n");
    query.push_str("          nodes {\n");
    query.push_str("            commit {\n");
    query.push_str("              oid\n");
    query.push_str("              statusCheckRollup {\n");
    let _ = writeln!(
        query,
        "                contexts(first: {MAX_CHECK_CONTEXTS_PER_PR}) {{"
    );
    query.push_str("                  pageInfo { hasNextPage }\n");
    query.push_str("                  nodes {\n");
    query.push_str("                    __typename\n");
    query.push_str("                    ... on CheckRun {\n");
    query.push_str("                      id\n");
    query.push_str("                      databaseId\n");
    query.push_str("                      name\n");
    query.push_str("                      status\n");
    query.push_str("                      conclusion\n");
    query.push_str("                      completedAt\n");
    query.push_str("                      startedAt\n");
    query.push_str("                      checkSuite {\n");
    query.push_str("                        workflowRun {\n");
    query.push_str("                          runAttempt\n");
    query.push_str("                        }\n");
    query.push_str("                      }\n");
    query.push_str("                    }\n");
    query.push_str("                    ... on StatusContext {\n");
    query.push_str("                      id\n");
    query.push_str("                      context\n");
    query.push_str("                      state\n");
    query.push_str("                      createdAt\n");
    query.push_str("                      updatedAt\n");
    query.push_str("                    }\n");
    query.push_str("                  }\n");
    query.push_str("                }\n");
    query.push_str("              }\n");
    query.push_str("            }\n");
    query.push_str("          }\n");
    query.push_str("        }\n");
}

fn append_issues_selection(query: &mut String, idx: usize) {
    let _ = writeln!(
        query,
        "    issues(first: {MAX_ISSUES_PER_REPO}, after: $issuesCursor{idx}, states: [OPEN], orderBy: {{ field: UPDATED_AT, direction: DESC }}) {{"
    );
    query.push_str("      pageInfo { hasNextPage endCursor }\n");
    query.push_str("      nodes {\n");
    query.push_str("        id\n");
    query.push_str("        number\n");
    query.push_str("        title\n");
    query.push_str("        state\n");
    query.push_str("        updatedAt\n");
    query.push_str("        body createdAt author { login }\n");
    query.push_str("        assignees(first: 100) { pageInfo { hasNextPage } nodes { login } }\n");
    query.push_str("        labels(first: 100) { pageInfo { hasNextPage } nodes { name } }\n");
    query.push_str("        blockedBy(first: 100) { pageInfo { hasNextPage } nodes { number state stateReason repository { nameWithOwner } } }\n");
    query.push_str("        projectItems(first: 100) { pageInfo { hasNextPage } nodes { fieldValueByName(name: \"Priority\") { ... on ProjectV2ItemFieldSingleSelectValue { name } } } }\n");
    query.push_str("        issueFieldValues(first: 100) { pageInfo { hasNextPage } nodes { ... on IssueFieldSingleSelectValue { name field { ... on IssueFieldSingleSelect { name } } } } }\n");
    query.push_str("        closedByPullRequestsReferences(first: 100) { pageInfo { hasNextPage } nodes { state number repository { nameWithOwner } } }\n");
    let _ = writeln!(
        query,
        "        comments(first: {MAX_COMMENTS_PER_ISSUE}) {{"
    );
    query.push_str("          pageInfo { hasNextPage }\n");
    query.push_str("          nodes {\n");
    query.push_str("            id\n");
    query.push_str("            createdAt\n");
    query.push_str("            updatedAt\n");
    query.push_str("            author { login }\n");
    query.push_str("          }\n");
    query.push_str("        }\n");
    query.push_str("      }\n");
    query.push_str("    }\n");
}
