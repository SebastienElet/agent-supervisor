use std::path::PathBuf;

use agent_supervisor_runtime::run::{
    BlockedScope,
    sources::{RunSources, SourceOverrides},
};

use super::helpers::{active_worktree, agent_for_repo, blocked_work_keys, run_scoped_herdr_pass};
use super::*;

fn build_multi_context_sources(
    tmp: &TempRoot,
) -> Result<(BlockedScope, PathBuf, PathBuf), Box<dyn Error>> {
    let cfg_dir = tmp.join("config");
    let checkout_b = tmp.join("checkouts/personal-b");
    let wt_c = tmp.join("worktrees/personal-c");
    let wt_work = tmp.join("worktrees/work-secret");
    for dir in [&cfg_dir, &checkout_b, &wt_c, &wt_work] {
        fs::create_dir_all(dir)?;
    }

    let config_path = cfg_dir.join("config.toml");
    let config_toml = format!(
        r#"version = 1

[contexts.personal]
bot = "personal-bot"
worktrees = ["{}"]

[contexts.personal.repositories."personal/repo-a"]
forge = "github"

[contexts.personal.repositories."personal/repo-b"]
forge = "github"
collect = false
checkout = "{}"

[contexts.personal.repositories."personal/repo-c"]
forge = "github"
collect = false

[contexts.work]
bots = ["work-bot"]
worktrees = ["{}"]

[contexts.work.repositories."work/secret-api"]
forge = "github"
collect = false
"#,
        wt_c.display(),
        checkout_b.display(),
        wt_work.display(),
    );
    fs::write(&config_path, config_toml)?;

    let loaded = RunSources::load(&SourceOverrides {
        config: Some(config_path),
        ..SourceOverrides::default()
    })?;
    let scope = loaded.blocked_scope();

    assert!(scope.contains_repository(&RepositoryId::parse("personal/repo-a")?));
    assert!(scope.contains_repository(&RepositoryId::parse("personal/repo-b")?));
    assert!(scope.contains_repository(&RepositoryId::parse("personal/repo-c")?));
    assert!(!scope.contains_repository(&RepositoryId::parse("work/secret-api")?));
    assert!(scope.worktrees.contains(&checkout_b));
    assert!(scope.worktrees.contains(&wt_c));
    assert!(!scope.worktrees.contains(&wt_work));

    Ok((scope, checkout_b, wt_work))
}

#[test]
fn sources_toml_active_context_scopes_blocked_observation_without_leaking_other_contexts()
-> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "sources-active-context")?;
    let (scope, checkout_b, wt_work) = build_multi_context_sources(&tmp)?;

    let store = StateStore::new(tmp.join("state"), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let linked_b = tmp.join("herdr-wt/personal-b-task");
    fs::create_dir_all(&linked_b)?;
    let agents = vec![
        agent_for_repo(
            "term_personal_a",
            "w1",
            "w1:p1",
            AgentStatus::Blocked,
            5,
            Some("personal/repo-a"),
        )?,
        agent_for_repo(
            "term_personal_b",
            "w2",
            "w2:p1",
            AgentStatus::Blocked,
            5,
            None,
        )?,
        agent_for_repo(
            "term_personal_c",
            "w3",
            "w3:p1",
            AgentStatus::Blocked,
            5,
            Some("personal/repo-c"),
        )?,
        agent_for_repo(
            "term_work_secret",
            "w4",
            "w4:p1",
            AgentStatus::Blocked,
            5,
            Some("work/secret-api"),
        )?,
        agent_for_repo("term_manual", "w5", "w5:p1", AgentStatus::Blocked, 5, None)?,
    ];
    let worktrees = vec![
        active_worktree(
            "w2",
            &linked_b,
            Some(checkout_b),
            AgentStatus::Blocked,
            None,
        )?,
        active_worktree(
            "w4",
            &wt_work,
            None,
            AgentStatus::Blocked,
            Some("work/secret-api"),
        )?,
    ];
    let report = run_scoped_herdr_pass(&store, clock.now()?, agents, worktrees, scope)?;
    assert_eq!(report.counters.decisions_created, 3);
    assert_eq!(
        blocked_work_keys(&store)?,
        vec![
            "herdr:term_personal_a",
            "herdr:term_personal_b",
            "herdr:term_personal_c",
        ]
    );
    Ok(())
}

#[test]
fn sources_toml_without_dispatch_does_not_leak_unrelated_contexts() -> Result<(), Box<dyn Error>> {
    let tmp = TempRoot::new("blocked", "sources-no-dispatch")?;
    let no_dispatch_path = tmp.join("config-no-dispatch.toml");
    fs::write(
        &no_dispatch_path,
        r#"version = 1

[contexts.personal.repositories."personal/repo-a"]
forge = "github"

[contexts.personal.repositories."personal/repo-c"]
forge = "github"
collect = false

[contexts.work.repositories."work/secret-api"]
forge = "github"
collect = false
"#,
    )?;
    let no_dispatch = RunSources::load(&SourceOverrides {
        config: Some(no_dispatch_path),
        ..SourceOverrides::default()
    })?;
    let no_dispatch_scope = no_dispatch.blocked_scope();
    assert!(no_dispatch_scope.contains_repository(&RepositoryId::parse("personal/repo-a")?));
    assert!(!no_dispatch_scope.contains_repository(&RepositoryId::parse("personal/repo-c")?));
    assert!(!no_dispatch_scope.contains_repository(&RepositoryId::parse("work/secret-api")?));
    Ok(())
}
