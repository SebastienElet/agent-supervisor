use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::Value;

use super::{
    GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_ISSUES_TRUNCATED_CODE, GRAPHQL_PARTIAL_CODE,
    GRAPHQL_TRUNCATED_CODE, GithubRepo, GraphqlTransport,
    collect::{Failure, Session},
    enrichment::{collect_merged_pull_requests, refresh_threads},
    parser::{self, Response, TaintIndex, make_partial_error},
    query::{ISSUE_CONTINUATIONS, PR_LIMIT, Page},
};
use agent_supervisor_domain::PartialErrorScope;

#[derive(Clone, Copy, PartialEq, Eq)]
enum List {
    PullRequests,
    Issues,
}

struct ListSpec {
    name: &'static str,
    partial_code: &'static str,
    truncated_code: &'static str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection {
    nodes: Vec<Value>,
    page_info: PageInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

impl List {
    const fn spec(self) -> ListSpec {
        match self {
            Self::PullRequests => ListSpec {
                name: "pullRequests",
                partial_code: GRAPHQL_PARTIAL_CODE,
                truncated_code: GRAPHQL_TRUNCATED_CODE,
            },
            Self::Issues => ListSpec {
                name: "issues",
                partial_code: GRAPHQL_ISSUES_PARTIAL_CODE,
                truncated_code: GRAPHQL_ISSUES_TRUNCATED_CODE,
            },
        }
    }

    fn scope(self, repo: &GithubRepo) -> PartialErrorScope {
        let repository = repo.repository_id().clone();
        match self {
            Self::PullRequests => PartialErrorScope::GithubPullRequests { repository },
            Self::Issues => PartialErrorScope::GithubIssues { repository },
        }
    }

    fn incomplete(self, reason: &str) -> Failure {
        let spec = self.spec();
        Failure::Partial(
            spec.truncated_code,
            format!("incomplete {} list: {reason}", spec.name),
        )
    }

    fn take(
        self,
        response: &mut Response,
        offset: usize,
        taint: &mut TaintIndex,
    ) -> Result<Connection, Failure> {
        let spec = self.spec();
        let errors = match self {
            Self::PullRequests => &response.taint.repo_prs,
            Self::Issues => &response.taint.repo_issues,
        };
        if let Some(messages) = errors.get(&0) {
            return Err(Failure::Partial(spec.partial_code, messages.join("; ")));
        }
        let Some(value) = response
            .data
            .get_mut("r0")
            .and_then(|repo| repo.get_mut(spec.name))
        else {
            return Err(self.incomplete("missing connection"));
        };
        let Ok(connection) = serde_json::from_value::<Connection>(value.take()) else {
            return Err(self.incomplete("missing or malformed nodes or pageInfo"));
        };
        let count = connection.nodes.len();
        match self {
            Self::PullRequests => self.append_errors(
                &mut response.taint.pr_nodes,
                &mut taint.pr_nodes,
                offset,
                count,
            ),
            Self::Issues => self.append_errors(
                &mut response.taint.issue_nodes,
                &mut taint.issue_nodes,
                offset,
                count,
            ),
        }?;
        Ok(connection)
    }

    fn append_errors<E>(
        self,
        source: &mut std::collections::BTreeMap<(usize, usize), E>,
        target: &mut std::collections::BTreeMap<(usize, usize), E>,
        offset: usize,
        count: usize,
    ) -> Result<(), Failure> {
        for ((_, index), messages) in std::mem::take(source) {
            if index >= count {
                return Err(self.incomplete("error references missing node"));
            }
            target.insert((0, offset + index), messages);
        }
        Ok(())
    }

    fn record_node(
        self,
        node: &Value,
        seen_numbers: &mut BTreeSet<u64>,
        seen_ids: &mut BTreeSet<String>,
    ) -> Result<(), Failure> {
        if let Some(number) = node
            .get("number")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
        {
            if !seen_numbers.insert(number) {
                return Err(self.incomplete("duplicate node number"));
            }
        } else if self == Self::PullRequests {
            return Err(self.incomplete("missing pull request number"));
        }
        if self == Self::Issues {
            let Some(id) = node
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                return Err(self.incomplete("missing issue id"));
            };
            if !seen_ids.insert(id.to_owned()) {
                return Err(self.incomplete("duplicate issue id"));
            }
        }
        Ok(())
    }

    fn collect(
        self,
        session: &mut Session<'_, impl GraphqlTransport>,
        repo: &GithubRepo,
        initial: &mut Response,
    ) -> Result<(), Failure> {
        let mut taint = TaintIndex::default();
        let mut connection = self.take(initial, 0, &mut taint)?;
        let mut cursors = BTreeSet::new();
        let mut seen_ids = BTreeSet::new();
        let mut seen_numbers = BTreeSet::new();
        let mut nodes = Vec::new();
        loop {
            connection
                .nodes
                .iter()
                .try_for_each(|node| self.record_node(node, &mut seen_numbers, &mut seen_ids))?;
            nodes.append(&mut connection.nodes);
            if self == Self::PullRequests && nodes.len() > PR_LIMIT {
                return Err(self.incomplete("PR limit exceeded"));
            }
            if !connection.page_info.has_next_page {
                break;
            }
            let Some(cursor) = connection
                .page_info
                .end_cursor
                .filter(|cursor| !cursor.trim().is_empty())
            else {
                return Err(self.incomplete("missing pagination cursor"));
            };
            if !cursors.insert(cursor.clone()) {
                return Err(self.incomplete("repeated pagination cursor"));
            }
            let page = match self {
                Self::PullRequests if nodes.len() >= PR_LIMIT || cursors.len() >= PR_LIMIT => {
                    return Err(self.incomplete("PR limit exceeded"));
                }
                Self::Issues if cursors.len() > ISSUE_CONTINUATIONS => {
                    return Err(self.incomplete("issue page limit exceeded"));
                }
                Self::PullRequests => Page::PullRequests(&cursor),
                Self::Issues => Page::Issues(&cursor),
            };
            let mut response = session.read(repo, &page)?;
            connection = self.take(&mut response, nodes.len(), &mut taint)?;
        }
        if self == Self::PullRequests {
            refresh_threads(session, repo, &mut nodes, &mut taint)?;
        }
        let result = &mut session.result;
        match self {
            Self::PullRequests => parser::parse_pr_nodes(
                0,
                repo.repository_id(),
                nodes,
                &taint,
                &mut result.pull_requests,
                &mut result.partial_errors,
            ),
            Self::Issues => parser::parse_issue_nodes(
                0,
                repo.repository_id(),
                nodes,
                &taint,
                &mut result.tickets,
                &mut result.partial_errors,
            ),
        }
        .map_err(Into::into)
    }
}

pub(super) fn collect(
    session: &mut Session<'_, impl GraphqlTransport>,
    repo: &GithubRepo,
    include_issues: bool,
    merge_targets: &BTreeSet<String>,
) -> Result<(), Failure> {
    let mut initial = session.read(repo, &Page::Initial { include_issues })?;
    let lists: &[List] = if include_issues {
        &[List::PullRequests, List::Issues]
    } else {
        &[List::PullRequests]
    };
    for &list in lists {
        match list.collect(session, repo, &mut initial) {
            Ok(()) => {}
            Err(Failure::Partial(code, message)) => session
                .result
                .partial_errors
                .push(make_partial_error(list.scope(repo), code, &message)?),
            Err(error) => return Err(error),
        }
    }
    let pending_merge_targets: BTreeSet<String> = merge_targets
        .iter()
        .filter(|target| {
            !session.result.pull_requests.iter().any(|pr| {
                pr.state() == agent_supervisor_domain::PullRequestState::Open
                    && pr.key().to_string().eq_ignore_ascii_case(target)
            })
        })
        .cloned()
        .collect();
    if !pending_merge_targets.is_empty() {
        collect_merged_pull_requests(session, repo, &pending_merge_targets);
    }
    Ok(())
}
