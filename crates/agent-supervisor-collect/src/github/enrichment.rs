use std::collections::BTreeSet;

use serde_json::Value;

use super::{
    GRAPHQL_PARTIAL_CODE, GithubRepo, GraphqlTransport,
    collect::{Failure, Session},
    parser::{self, TaintIndex},
    query::Page,
};

pub(super) fn collect_merged_pull_requests(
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
    pr.key().to_string().eq_ignore_ascii_case(target)
        || agent_supervisor_domain::mentions_ticket_key(pr.title().as_str(), target)
        || pr.source_branch().is_some_and(|branch| {
            agent_supervisor_domain::mentions_ticket_key(branch.as_str(), target)
        })
        || agent_supervisor_domain::pr_matches_github_issue(pr, target)
}

pub(super) fn refresh_threads(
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
