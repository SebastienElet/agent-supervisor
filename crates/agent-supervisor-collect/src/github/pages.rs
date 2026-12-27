use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::Value;

use super::{
    GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_ISSUES_TRUNCATED_CODE, GRAPHQL_PARTIAL_CODE,
    GRAPHQL_TRUNCATED_CODE, GithubRepo, GraphqlTransport,
    collect::{Failure, Session},
    parser::{self, Response, TaintIndex, make_partial_error},
    query::{ISSUE_CONTINUATIONS, PR_LIMIT, Page},
};
use agent_supervisor_domain::PartialErrorScope;

#[derive(Clone, Copy, PartialEq, Eq)]
enum List {
    PullRequests,
    Issues,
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
    const fn name(self) -> &'static str {
        match self {
            Self::PullRequests => "pullRequests",
            Self::Issues => "issues",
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
        let code = match self {
            Self::PullRequests => GRAPHQL_TRUNCATED_CODE,
            Self::Issues => GRAPHQL_ISSUES_TRUNCATED_CODE,
        };
        Failure::Partial(code, format!("incomplete {} list: {reason}", self.name()))
    }

    fn take(
        self,
        response: &mut Response,
        offset: usize,
        taint: &mut TaintIndex,
    ) -> Result<Connection, Failure> {
        let (errors, code) = match self {
            Self::PullRequests => (&response.taint.repo_prs, GRAPHQL_PARTIAL_CODE),
            Self::Issues => (&response.taint.repo_issues, GRAPHQL_ISSUES_PARTIAL_CODE),
        };
        if let Some(messages) = errors.get(&0) {
            return Err(Failure::Partial(code, messages.join("; ")));
        }
        let value = response
            .data
            .get_mut("r0")
            .and_then(|repo| repo.get_mut(self.name()))
            .ok_or_else(|| self.incomplete("missing connection"))?;
        let connection: Connection = serde_json::from_value(value.take())
            .map_err(|_| self.incomplete("missing or malformed nodes or pageInfo"))?;
        let count = connection.nodes.len();
        match self {
            Self::PullRequests => self.append_errors(
                &mut response.taint.pr_nodes,
                &mut taint.pr_nodes,
                offset,
                count,
            )?,
            Self::Issues => self.append_errors(
                &mut response.taint.issue_nodes,
                &mut taint.issue_nodes,
                offset,
                count,
            )?,
        }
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
            for node in &connection.nodes {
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
                    let id = node
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| self.incomplete("missing issue id"))?;
                    if !seen_ids.insert(id.to_owned()) {
                        return Err(self.incomplete("duplicate issue id"));
                    }
                }
            }
            nodes.append(&mut connection.nodes);
            if self == Self::PullRequests && nodes.len() > PR_LIMIT {
                return Err(self.incomplete("PR limit exceeded"));
            }
            if !connection.page_info.has_next_page {
                break;
            }
            let cursor = connection
                .page_info
                .end_cursor
                .filter(|cursor| !cursor.trim().is_empty())
                .ok_or_else(|| self.incomplete("missing pagination cursor"))?;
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
            )?,
            Self::Issues => parser::parse_issue_nodes(
                0,
                repo.repository_id(),
                nodes,
                &taint,
                &mut result.tickets,
                &mut result.partial_errors,
            )?,
        }
        Ok(())
    }
}

pub(super) fn collect(
    session: &mut Session<'_, impl GraphqlTransport>,
    repo: &GithubRepo,
    include_issues: bool,
    merge_targets: &BTreeSet<String>,
) -> Result<(), Failure> {
    let mut initial = session.read(repo, &Page::Initial { include_issues })?;
    for list in [List::PullRequests, List::Issues] {
        if list == List::Issues && !include_issues {
            break;
        }
        match list.collect(session, repo, &mut initial) {
            Ok(()) => {}
            Err(Failure::Partial(code, message)) => session
                .result
                .partial_errors
                .push(make_partial_error(list.scope(repo), code, &message)?),
            Err(error) => return Err(error),
        }
    }
    if !merge_targets.is_empty() {
        collect_merged_pull_requests(session, repo, merge_targets);
    }
    Ok(())
}

fn collect_merged_pull_requests(
    session: &mut Session<'_, impl GraphqlTransport>,
    repo: &GithubRepo,
    targets: &BTreeSet<String>,
) {
    let Ok(mut response) = session.read(repo, &Page::MergedPullRequests) else {
        return;
    };
    let Some(repo_obj) = response.data.get_mut("r0").and_then(Value::as_object_mut) else {
        return;
    };
    let default_branch = repo_obj
        .get("defaultBranchRef")
        .and_then(|branch| branch.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let Some(nodes) = repo_obj
        .get_mut("pullRequests")
        .and_then(|prs| prs.get_mut("nodes"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    let mut existing: BTreeSet<_> = session
        .result
        .pull_requests
        .iter()
        .map(agent_supervisor_domain::PullRequest::key)
        .collect();
    for node in std::mem::take(nodes) {
        let Some(pr) = parser::parse_merged_pr_node(repo.repository_id(), node) else {
            continue;
        };
        let into_integration = default_branch.as_deref().is_none_or(|default| {
            pr.destination_branch()
                .is_none_or(|base| base.as_str() == default)
        });
        if into_integration
            && targets.iter().any(|target| pr_matches_target(&pr, target))
            && existing.insert(pr.key())
        {
            session.result.pull_requests.push(pr);
        }
    }
}

fn pr_matches_target(pr: &agent_supervisor_domain::PullRequest, target: &str) -> bool {
    if agent_supervisor_domain::mentions_ticket_key(pr.title().as_str(), target)
        || pr.source_branch().is_some_and(|branch| {
            agent_supervisor_domain::mentions_ticket_key(branch.as_str(), target)
        })
    {
        return true;
    }
    target.rsplit_once('#').is_some_and(|(_, number)| {
        let hash = format!("#{number}");
        agent_supervisor_domain::mentions_ticket_key(pr.title().as_str(), &hash)
            || pr.source_branch().is_some_and(|branch| {
                let branch = branch.as_str();
                branch.starts_with(&format!("issue-{number}-"))
                    || branch == format!("issue/{number}")
                    || branch.starts_with(&format!("issue/{number}/"))
            })
    })
}

fn refresh_threads(
    session: &mut Session<'_, impl GraphqlTransport>,
    repo: &GithubRepo,
    nodes: &mut [Value],
    taint: &mut TaintIndex,
) -> Result<(), Failure> {
    for (index, pr) in nodes.iter_mut().enumerate() {
        if taint.pr_nodes.contains_key(&(0, index))
            || pr
                .pointer("/reviewThreads/pageInfo/hasNextPage")
                .and_then(Value::as_bool)
                != Some(true)
        {
            continue;
        }
        let Some(number) = pr.get("number").and_then(Value::as_u64) else {
            continue;
        };
        let Some(head) = pr.get("headRefOid").and_then(Value::as_str) else {
            continue;
        };
        let detail = session
            .read(repo, &Page::Detail(number))
            .and_then(|mut response| {
                let replacement = response
                    .data
                    .get_mut("r0")
                    .and_then(|r| r.get_mut("pullRequest"))
                    .map(Value::take)
                    .unwrap_or_default();
                if replacement.get("number").and_then(Value::as_u64) != Some(number)
                    || replacement.get("headRefOid").and_then(Value::as_str) != Some(head)
                    || replacement.get("state").and_then(Value::as_str) != Some("OPEN")
                {
                    return Err(Failure::Partial(
                        GRAPHQL_PARTIAL_CODE,
                        "pull request identity, head or state changed during thread refresh".into(),
                    ));
                }
                Ok(replacement)
            });
        match detail {
            Ok(replacement) => *pr = replacement,
            Err(Failure::Partial(code, message)) => {
                taint.pr_nodes.insert((0, index), vec![(code, message)]);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
