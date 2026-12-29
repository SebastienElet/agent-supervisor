use std::fmt::Write as _;

use super::DigestError;

pub(super) const PR_PAGE: u32 = 5;
pub(super) const PR_LIMIT: usize = 25;
pub(super) const ISSUE_PAGE: u32 = 20;
pub(super) const ISSUE_CONTINUATION: u32 = 60;
pub(super) const ISSUE_CONTINUATIONS: usize = 100;
pub(super) const THREADS: u32 = 10;
pub(super) const DETAIL_THREADS: u32 = 50;
pub(super) const NODE_BUDGET: u32 = 50_000;

const COMMITS: u32 = 1;
const CONTEXTS: u32 = 50;
const REVIEWS: u32 = 50;
const PR_COMMENTS: u32 = 50;
const THREAD_COMMENTS: u32 = 20;
const ISSUE_METADATA: u32 = 100;
const ISSUE_COMMENTS: u32 = 20;

pub(super) const OVER_BUDGET: DigestError = DigestError::InvalidConfig {
    reason: "GitHub digest exceeds the GraphQL node budget",
};

pub(super) struct Selection {
    pub(super) text: String,
    pub(super) nodes: u32,
}

impl Selection {
    pub(super) fn new(fields: &str) -> Self {
        Self {
            text: fields.to_owned(),
            nodes: 0,
        }
    }

    fn account(&mut self, nodes: u32) -> Result<(), DigestError> {
        self.nodes = self.nodes.checked_add(nodes).ok_or(OVER_BUDGET)?;
        Ok(())
    }

    pub(super) fn nested(&mut self, name: &str, fields: &Self) -> Result<(), DigestError> {
        self.account(fields.nodes)?;
        let _ = write!(self.text, " {name} {{ {} }}", fields.text);
        Ok(())
    }

    pub(super) fn open(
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

    pub(super) fn connection(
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

pub(super) fn pull_request(threads: u32) -> Result<Selection, DigestError> {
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

pub(super) fn issue() -> Result<Selection, DigestError> {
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
