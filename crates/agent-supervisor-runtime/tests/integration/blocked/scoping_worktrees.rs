use std::path::PathBuf;

use agent_supervisor_runtime::run::BlockedScope;

use super::helpers::{active_worktree, agent_for_repo, blocked_work_keys, run_scoped_herdr_pass};
use super::*;

#[test]
fn worktree_checkout_and_repo_root_matching_excludes_siblings_traversals_and_other_repos()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "scope-worktrees")?;
    let configured_checkout = tmp.join("acme-service");
    let linked_worktree = tmp.join("worktrees/acme-service/issue-42");
    let sibling_checkout = tmp.join("acme-service-other");
    let nested_vendor = configured_checkout.join("vendor/other");
    for dir in [
        &configured_checkout,
        &linked_worktree,
        &sibling_checkout,
        &nested_vendor,
    ] {
        fs::create_dir_all(dir)?;
    }

    let mut scope = BlockedScope::from_repositories([RepositoryId::parse("acme/service")?]);
    scope.worktrees.insert(configured_checkout.clone());

    let store = StateStore::new(tmp.join("state"), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);

    let agents = [
        ("term_linked", "w1", None),
        ("term_direct", "w2", None),
        ("term_sibling", "w3", None),
        ("term_traversal", "w4", None),
        ("term_nested_other", "w5", Some("other/vendor")),
        ("term_relative", "w6", None),
    ]
    .into_iter()
    .map(|(term, ws, repo)| {
        agent_for_repo(term, ws, &format!("{ws}:p1"), AgentStatus::Blocked, 5, repo)
    })
    .collect::<Result<Vec<_>, _>>()?;

    let worktrees = [
        (
            "w1",
            linked_worktree,
            Some(configured_checkout.clone()),
            None,
        ),
        ("w2", configured_checkout.clone(), None, None),
        ("w3", sibling_checkout.clone(), Some(sibling_checkout), None),
        (
            "w4",
            configured_checkout.join("../nonexistent-other"),
            None,
            None,
        ),
        ("w5", nested_vendor, None, Some("other/vendor")),
        ("w6", PathBuf::from("relative/acme-service"), None, None),
    ]
    .into_iter()
    .map(|(ws, path, root, repo)| active_worktree(ws, path, root, AgentStatus::Blocked, repo))
    .collect::<Result<Vec<_>, _>>()?;

    let report = run_scoped_herdr_pass(&store, clock.now()?, agents, worktrees, scope)?;

    assert_eq!(report.counters.decisions_created, 2);
    assert_eq!(
        blocked_work_keys(&store)?,
        vec!["herdr:term_direct", "herdr:term_linked"]
    );
    Ok(())
}
