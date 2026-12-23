use super::*;
use std::collections::BTreeMap;

use agent_supervisor_domain::TicketKey;
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::herdr::ActiveWorktree;
use agent_supervisor_runtime::plan::PlanPolicy;
use agent_supervisor_runtime::run::{
    BlockedScope, RunPolicies, preview_pass, read_blocked_state, run_pass_with_planning,
    sources::{RunSources, SourceOverrides},
};
use agent_supervisor_store::planning::Execution;

struct StubHerdrWithWorktrees {
    snapshot: HerdrSnapshot,
    worktrees: Vec<ActiveWorktree>,
}

impl HerdrSource for StubHerdrWithWorktrees {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.snapshot.clone())
    }

    fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        Ok((self.snapshot.clone(), self.worktrees.clone()))
    }
}

fn agent_with_repo(
    terminal_id: &str,
    workspace_id: &str,
    pane_id: &str,
    status: AgentStatus,
    repository: Option<&str>,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal_id)?,
        workspace_id: HerdrId::parse(workspace_id)?,
        tab_id: HerdrId::parse(format!("{workspace_id}:t1"))?,
        pane_id: HerdrId::parse(pane_id)?,
        agent: Some(NonEmptyText::parse("codex")?),
        status,
        focused: false,
        revision: 1,
        state_change_seq: 5,
        completion_seq: None,
        issue_key: None,
        repository: repository.map(RepositoryId::parse).transpose()?,
    }))
}

fn active_worktree(
    workspace_id: &str,
    checkout_path: impl Into<PathBuf>,
    repo_root: Option<PathBuf>,
    status: AgentStatus,
    repository: Option<&str>,
) -> Result<ActiveWorktree, Box<dyn Error>> {
    Ok(ActiveWorktree {
        workspace_id: HerdrId::parse(workspace_id)?,
        checkout_path: checkout_path.into(),
        repo_root,
        agent_status: status,
        repository: repository.map(RepositoryId::parse).transpose()?,
        issue_key: None,
    })
}

fn observe_policies(repos: &[&str]) -> Result<RunPolicies, Box<dyn Error>> {
    let mut planning = PlanPolicy::default();
    for repo in repos {
        planning.repositories.insert(
            RepositoryId::parse(*repo)?,
            RepositoryRule {
                policy: RepositoryPolicy::Observe,
                user: None,
                active_cap: None,
            },
        );
    }
    Ok(RunPolicies {
        planning,
        ..RunPolicies::default()
    })
}

#[test]
fn unrelated_and_manual_herdr_sessions_are_ignored_by_blocked_observation()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("scope-filter")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);

    let configured_blocked = agent_with_repo(
        "term_configured",
        "w1",
        "w1:p1",
        AgentStatus::Blocked,
        Some("acme/service"),
    )?;
    let other_repo_blocked = agent_with_repo(
        "term_other_repo",
        "w2",
        "w2:p1",
        AgentStatus::Blocked,
        Some("other/project"),
    )?;
    let manual_blocked = agent_with_repo("term_manual", "w3", "w3:p1", AgentStatus::Blocked, None)?;

    let policies = observe_policies(&["acme/service"])?;
    let herdr = StubHerdr::new(herdr_snapshot(vec![
        configured_blocked,
        other_repo_blocked,
        manual_blocked,
    ])?);
    let adapter = StubAdapter::new(adapter_result(clock.now()?, vec![], vec![])?);
    let report = run_pass_with_planning(
        &store,
        clock.now()?,
        &herdr,
        &[&adapter],
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
        &policies,
    )?;

    assert_eq!(report.counters.decisions_created, 1);
    let blocked = read_blocked_state(store.paths())?.ok_or("expected blocked.json")?;
    let keys: Vec<String> = blocked.works().keys().map(ToString::to_string).collect();
    assert_eq!(keys, vec!["herdr:term_configured"]);
    Ok(())
}

#[test]
fn no_progress_fallback_tracks_configured_and_ignores_unrelated_sessions()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("scope-fallback")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);

    let configured = agent_with_repo(
        "term_cfg",
        "w1",
        "w1:p1",
        AgentStatus::Working,
        Some("acme/service"),
    )?;
    let configured_case = agent_with_repo(
        "term_cfg_case",
        "w2",
        "w2:p1",
        AgentStatus::Working,
        Some("ACME/Service"),
    )?;
    let unrelated = agent_with_repo(
        "term_other",
        "w3",
        "w3:p1",
        AgentStatus::Working,
        Some("other/repo"),
    )?;
    let manual = agent_with_repo("term_manual", "w4", "w4:p1", AgentStatus::Working, None)?;

    let policies = observe_policies(&["acme/service"])?;
    let herdr = StubHerdr::new(herdr_snapshot(vec![
        configured,
        configured_case,
        unrelated,
        manual,
    ])?);
    let dispatcher = RecordingDispatcher::accepting();

    let baseline = run_pass_with_planning(
        &store,
        clock.now()?,
        &herdr,
        &[&StubAdapter::new(adapter_result(
            clock.now()?,
            vec![],
            vec![],
        )?)],
        &StubCodexbar::codex_eligible(),
        &dispatcher,
        &policies,
    )?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert_eq!(baseline.counters.decisions_created, 0);

    let after_3h = clock.advance(DEFAULT_BLOCKED_THRESHOLD)?;
    let stalled = run_pass_with_planning(
        &store,
        after_3h.clone(),
        &herdr,
        &[&StubAdapter::new(adapter_result(after_3h, vec![], vec![])?)],
        &StubCodexbar::codex_eligible(),
        &dispatcher,
        &policies,
    )?;
    assert_eq!(stalled.counters.decisions_created, 2);
    assert_eq!(stalled.counters.wakeups, 1);
    assert_eq!(dispatcher.batches().len(), 1);

    let blocked = read_blocked_state(store.paths())?.ok_or("expected blocked.json")?;
    let keys: Vec<String> = blocked.works().keys().map(ToString::to_string).collect();
    assert_eq!(keys, vec!["herdr:term_cfg", "herdr:term_cfg_case"]);
    Ok(())
}

#[test]
fn worktree_checkout_and_repo_root_matching_excludes_siblings_traversals_and_other_repos()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("scope-worktrees")?;
    let configured_checkout = tmp.path().join("acme-service");
    let linked_worktree = tmp.path().join("worktrees/acme-service/issue-42");
    let sibling_checkout = tmp.path().join("acme-service-other");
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

    let store = StateStore::new(tmp.path().join("state"), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);

    let agents = vec![
        agent_with_repo("term_linked", "w1", "w1:p1", AgentStatus::Blocked, None)?,
        agent_with_repo("term_direct", "w2", "w2:p1", AgentStatus::Blocked, None)?,
        agent_with_repo("term_sibling", "w3", "w3:p1", AgentStatus::Blocked, None)?,
        agent_with_repo("term_traversal", "w4", "w4:p1", AgentStatus::Blocked, None)?,
        agent_with_repo(
            "term_nested_other",
            "w5",
            "w5:p1",
            AgentStatus::Blocked,
            Some("other/vendor"),
        )?,
        agent_with_repo("term_relative", "w6", "w6:p1", AgentStatus::Blocked, None)?,
    ];
    let worktrees = vec![
        active_worktree(
            "w1",
            &linked_worktree,
            Some(configured_checkout.clone()),
            AgentStatus::Blocked,
            None,
        )?,
        active_worktree("w2", &configured_checkout, None, AgentStatus::Blocked, None)?,
        active_worktree(
            "w3",
            &sibling_checkout,
            Some(sibling_checkout.clone()),
            AgentStatus::Blocked,
            None,
        )?,
        active_worktree(
            "w4",
            configured_checkout.join("../nonexistent-other"),
            None,
            AgentStatus::Blocked,
            None,
        )?,
        active_worktree(
            "w5",
            &nested_vendor,
            None,
            AgentStatus::Blocked,
            Some("other/vendor"),
        )?,
        active_worktree(
            "w6",
            PathBuf::from("relative/acme-service"),
            None,
            AgentStatus::Blocked,
            None,
        )?,
    ];

    let herdr = StubHerdrWithWorktrees {
        snapshot: herdr_snapshot(agents)?,
        worktrees,
    };
    let policies = RunPolicies {
        blocked_scope: scope,
        ..RunPolicies::default()
    };
    let adapter = StubAdapter::new(adapter_result(clock.now()?, vec![], vec![])?);
    let report = run_pass_with_planning(
        &store,
        clock.now()?,
        &herdr,
        &[&adapter],
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
        &policies,
    )?;

    assert_eq!(report.counters.decisions_created, 2);
    let blocked = read_blocked_state(store.paths())?.ok_or("expected blocked.json")?;
    let keys: Vec<String> = blocked.works().keys().map(ToString::to_string).collect();
    assert_eq!(keys, vec!["herdr:term_direct", "herdr:term_linked"]);
    Ok(())
}

fn build_multi_context_sources(
    tmp: &TempDir,
) -> Result<(BlockedScope, PathBuf, PathBuf), Box<dyn Error>> {
    let cfg_dir = tmp.path().join("config");
    let checkout_b = tmp.path().join("checkouts/personal-b");
    let wt_c = tmp.path().join("worktrees/personal-c");
    let wt_work = tmp.path().join("worktrees/work-secret");
    for dir in [&cfg_dir, &checkout_b, &wt_c, &wt_work] {
        fs::create_dir_all(dir)?;
    }

    let sources_path = cfg_dir.join("sources.json");
    let sources_json = json!({
        "github_repos": ["personal/repo-a"],
        "dispatch": {
            "config_dir": cfg_dir,
            "context": "personal",
            "bot": "personal-bot",
            "repositories": {
                "personal/repo-b": checkout_b
            }
        },
        "contexts": {
            "personal": {
                "github": {
                    "repos": ["personal/repo-a", "personal/repo-b", "personal/repo-c"],
                    "bots": ["personal-bot"],
                    "worktrees": [wt_c]
                }
            },
            "work": {
                "github": {
                    "repos": ["work/secret-api"],
                    "bots": ["work-bot"],
                    "worktrees": [wt_work]
                }
            }
        }
    });
    fs::write(&sources_path, sources_json.to_string())?;

    let loaded = RunSources::load(&SourceOverrides {
        config: Some(sources_path),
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
fn sources_json_active_context_scopes_blocked_observation_without_leaking_other_contexts()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("sources-active-context")?;
    let (scope, checkout_b, wt_work) = build_multi_context_sources(&tmp)?;

    let store = StateStore::new(tmp.path().join("state"), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);
    let linked_b = tmp.path().join("herdr-wt/personal-b-task");
    fs::create_dir_all(&linked_b)?;
    let herdr = StubHerdrWithWorktrees {
        snapshot: herdr_snapshot(vec![
            agent_with_repo(
                "term_personal_a",
                "w1",
                "w1:p1",
                AgentStatus::Blocked,
                Some("personal/repo-a"),
            )?,
            agent_with_repo("term_personal_b", "w2", "w2:p1", AgentStatus::Blocked, None)?,
            agent_with_repo(
                "term_personal_c",
                "w3",
                "w3:p1",
                AgentStatus::Blocked,
                Some("personal/repo-c"),
            )?,
            agent_with_repo(
                "term_work_secret",
                "w4",
                "w4:p1",
                AgentStatus::Blocked,
                Some("work/secret-api"),
            )?,
            agent_with_repo("term_manual", "w5", "w5:p1", AgentStatus::Blocked, None)?,
        ])?,
        worktrees: vec![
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
        ],
    };
    let policies = RunPolicies {
        blocked_scope: scope,
        ..RunPolicies::default()
    };
    let report = run_pass_with_planning(
        &store,
        clock.now()?,
        &herdr,
        &[&StubAdapter::new(adapter_result(
            clock.now()?,
            vec![],
            vec![],
        )?)],
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
        &policies,
    )?;
    assert_eq!(report.counters.decisions_created, 3);
    let blocked = read_blocked_state(store.paths())?.ok_or("expected blocked.json")?;
    let keys: Vec<String> = blocked.works().keys().map(ToString::to_string).collect();
    assert_eq!(
        keys,
        vec![
            "herdr:term_personal_a",
            "herdr:term_personal_b",
            "herdr:term_personal_c"
        ]
    );
    Ok(())
}

#[test]
fn sources_json_without_dispatch_does_not_leak_unrelated_contexts() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("sources-no-dispatch")?;
    let no_dispatch_path = tmp.path().join("sources-no-dispatch.json");
    fs::write(
        &no_dispatch_path,
        json!({
            "github_repos": ["personal/repo-a"],
            "contexts": {
                "personal": { "github": { "repos": ["personal/repo-a", "personal/repo-c"] } },
                "work": { "github": { "repos": ["work/secret-api"] } }
            }
        })
        .to_string(),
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

#[test]
fn preview_pass_and_removed_repo_obsoletion_respect_blocked_scope() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("scope-preview-and-remove")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let clock = ManualClock::new(ts("2026-12-16T08:00:00Z")?);

    let herdr = StubHerdr::new(herdr_snapshot(vec![
        agent_with_repo(
            "term_a",
            "w1",
            "w1:p1",
            AgentStatus::Blocked,
            Some("acme/service"),
        )?,
        agent_with_repo(
            "term_b",
            "w2",
            "w2:p1",
            AgentStatus::Blocked,
            Some("acme/web"),
        )?,
    ])?);

    let preview_only_a = preview_pass(
        &store,
        clock.now()?,
        &herdr,
        &[&StubAdapter::new(adapter_result(
            clock.now()?,
            vec![],
            vec![],
        )?)],
        &StubCodexbar::codex_eligible(),
        &observe_policies(&["acme/service"])?,
    )?;
    assert_eq!(preview_only_a.counters.decisions_created, 1);

    let both_policies = observe_policies(&["acme/service", "acme/web"])?;
    let pass1 = run_pass_with_planning(
        &store,
        clock.now()?,
        &herdr,
        &[&StubAdapter::new(adapter_result(
            clock.now()?,
            vec![],
            vec![],
        )?)],
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
        &both_policies,
    )?;
    assert_eq!(pass1.counters.decisions_created, 2);

    let next_at = clock.advance(Duration::from_mins(5))?;
    let pass2 = run_pass_with_planning(
        &store,
        next_at.clone(),
        &herdr,
        &[&StubAdapter::new(adapter_result(next_at, vec![], vec![])?)],
        &StubCodexbar::codex_eligible(),
        &DisabledWakeupDispatcher,
        &observe_policies(&["acme/service"])?,
    )?;
    assert_eq!(pass2.counters.decisions_obsoleted, 1);
    let blocked = read_blocked_state(store.paths())?.ok_or("expected blocked.json")?;
    let keys: Vec<String> = blocked.works().keys().map(ToString::to_string).collect();
    assert_eq!(keys, vec!["herdr:term_a"]);
    Ok(())
}

#[test]
fn empty_scope_root_worktree_and_fallback_identities_behave_fail_closed()
-> Result<(), Box<dyn Error>> {
    let mut scope_with_root = BlockedScope::default();
    scope_with_root.worktrees.insert(PathBuf::from("/"));

    let agent_repo = agent_with_repo(
        "term_repo",
        "w1",
        "w1:p1",
        AgentStatus::Blocked,
        Some("acme/service"),
    )?;
    let agent_unlinked =
        agent_with_repo("term_unlinked", "w2", "w2:p1", AgentStatus::Blocked, None)?;
    let wt_unlinked = active_worktree(
        "w2",
        PathBuf::from("/tmp/some-project"),
        None,
        AgentStatus::Blocked,
        None,
    )?;
    let empty_execs = BTreeMap::new();

    assert!(!BlockedScope::default().matches_herdr_agent(&agent_repo, &[], &empty_execs));
    assert!(!scope_with_root.matches_herdr_agent(
        &agent_unlinked,
        std::slice::from_ref(&wt_unlinked),
        &empty_execs,
    ));

    let scope = BlockedScope::from_repositories([RepositoryId::parse("acme/service")?]);
    let agent_issue = AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse("term_issue")?,
        workspace_id: HerdrId::parse("w3")?,
        tab_id: HerdrId::parse("w3:t1")?,
        pane_id: HerdrId::parse("w3:p1")?,
        agent: Some(NonEmptyText::parse("codex")?),
        status: AgentStatus::Blocked,
        focused: false,
        revision: 1,
        state_change_seq: 1,
        completion_seq: None,
        issue_key: Some(TicketKey::parse("acme/service#42")?),
        repository: None,
    });
    let agent_linear = AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse("term_linear")?,
        workspace_id: HerdrId::parse("w4")?,
        tab_id: HerdrId::parse("w4:t1")?,
        pane_id: HerdrId::parse("w4:p1")?,
        agent: Some(NonEmptyText::parse("codex")?),
        status: AgentStatus::Blocked,
        focused: false,
        revision: 1,
        state_change_seq: 1,
        completion_seq: None,
        issue_key: Some(TicketKey::parse("ENG-42")?),
        repository: None,
    });
    assert!(scope.matches_herdr_agent(&agent_issue, &[], &empty_execs));
    assert!(!scope.matches_herdr_agent(&agent_linear, &[], &empty_execs));

    let mut execs = BTreeMap::new();
    execs.insert(
        "acme/service#99".to_owned(),
        Execution {
            profile: None,
            decision_id: "d1".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: "term_unlinked".to_owned(),
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
        },
    );
    assert!(scope.matches_herdr_agent(&agent_unlinked, &[], &execs));

    let mut other_execs = BTreeMap::new();
    other_execs.insert(
        "other/repo#99".to_owned(),
        Execution {
            profile: None,
            decision_id: "d2".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: "term_unlinked".to_owned(),
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
        },
    );
    assert!(!scope.matches_herdr_agent(&agent_unlinked, &[], &other_execs));
    Ok(())
}
