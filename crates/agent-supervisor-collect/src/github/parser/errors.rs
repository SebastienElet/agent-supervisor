use super::{GithubRepo, GraphqlErrorEntry, PathSegment, TaintIndex, repo_alias};
use std::collections::BTreeMap;

pub(super) fn classify_errors(repos: &[GithubRepo], errors: &[GraphqlErrorEntry]) -> TaintIndex {
    let alias_to_idx: BTreeMap<String, usize> =
        (0..repos.len()).map(|idx| (repo_alias(idx), idx)).collect();
    let mut taint = TaintIndex::default();

    for entry in errors {
        let Some(path) = entry.path.as_deref() else {
            taint.unlocalized.push(entry.message.clone());
            continue;
        };
        let Some(PathSegment::Field(root)) = path.first() else {
            taint.unlocalized.push(entry.message.clone());
            continue;
        };
        let Some(&repo_idx) = alias_to_idx.get(root) else {
            taint.unlocalized.push(entry.message.clone());
            continue;
        };

        match path.get(1) {
            Some(PathSegment::Field(field)) if field == "pullRequests" => {
                if let (Some(PathSegment::Field(nodes_field)), Some(PathSegment::Index(node_idx))) =
                    (path.get(2), path.get(3))
                    && nodes_field == "nodes"
                {
                    taint
                        .pr_nodes
                        .entry((repo_idx, *node_idx))
                        .or_default()
                        .push((super::GRAPHQL_PARTIAL_CODE, entry.message.clone()));
                } else {
                    taint
                        .repo_prs
                        .entry(repo_idx)
                        .or_default()
                        .push(entry.message.clone());
                }
            }
            Some(PathSegment::Field(field)) if field == "issues" => {
                if let (Some(PathSegment::Field(nodes_field)), Some(PathSegment::Index(node_idx))) =
                    (path.get(2), path.get(3))
                    && nodes_field == "nodes"
                {
                    taint
                        .issue_nodes
                        .entry((repo_idx, *node_idx))
                        .or_default()
                        .push(entry.message.clone());
                } else {
                    taint
                        .repo_issues
                        .entry(repo_idx)
                        .or_default()
                        .push(entry.message.clone());
                }
            }
            None | Some(PathSegment::Field(_) | PathSegment::Index(_)) => {
                taint
                    .whole_repo
                    .entry(repo_idx)
                    .or_default()
                    .push(entry.message.clone());
            }
        }
    }

    taint
}
