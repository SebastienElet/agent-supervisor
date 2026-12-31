use super::*;

#[test]
fn baseline_pass_stamps_origin_context_so_closed_agent_retains_context() -> TestResult {
    let temp = TempRoot::new("context-isolation", "baseline-stamp")?;
    let store = temp.store(RunMode::Live);
    let policy = two_repo_policy()?;
    let routing = isolated_routing_with_default_for_personal();
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher =
        build_work_and_legacy_dispatcher(routing.clone(), ok_status(), &legacy_calls, &work_calls)?;

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let adapter = StaticAdapter::ok(github_adapter(&t0, Vec::new(), Vec::new(), Vec::new())?);
    let herdr = herdr_snapshot(vec![blocked_agent(
        "term_work_live",
        "ws_work",
        Some("example/work-api"),
        None,
    )?])?;
    let scope = BlockedScope::from_repositories([RepositoryId::parse("example/work-api")?]);
    let _ = run_pass_with_adapters(
        &store,
        t0,
        herdr,
        &[&adapter],
        &policy,
        Some(&scope),
        &dispatcher,
    )?;

    let saved = store.load_state()?.ok_or("saved state")?;
    let decision = saved.decisions().first().ok_or("blocked decision")?;
    assert_eq!(
        decision.origin_context().map(NonEmptyText::as_str),
        Some("work")
    );
    assert_eq!(
        routing.resolve_decision_target(decision, &saved, &empty_herdr()?)?,
        WebhookRouteTarget::Named {
            context: "work".to_owned(),
            destination: "work_bot".to_owned(),
        }
    );
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

#[test]
fn closed_herdr_workspace_cleanup_preserves_context_and_fails_closed_when_unmapped() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let routing = isolated_routing_with_default_for_personal();
    let empty = empty_herdr()?;

    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let mut work_cleanup = agent_supervisor_store::cleanup::SessionCleanup::new(
        "example/work-api#55".to_owned(),
        Some(agent_supervisor_store::cleanup::WorkspaceLaunch {
            workspace: HerdrId::parse("ws_work_closed")?,
            root_pane: HerdrId::parse("pane_work_closed")?,
            checkout: std::path::PathBuf::from("/tmp/worktrees/work-closed"),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            legacy_agent_name: None,
            repository: RepositoryId::parse("example/work-api")?,
            forge: Forge::Github,
            branch: "issue-55-work".to_owned(),
        }),
    );
    work_cleanup.closed = true;
    state
        .planning_mut()
        .session_cleanups
        .insert("term_work_closed".to_owned(), work_cleanup);

    let mut unmapped_cleanup = agent_supervisor_store::cleanup::SessionCleanup::new(
        "example/other-repo#99".to_owned(),
        Some(agent_supervisor_store::cleanup::WorkspaceLaunch {
            workspace: HerdrId::parse("ws_other_closed")?,
            root_pane: HerdrId::parse("pane_other_closed")?,
            checkout: std::path::PathBuf::from("/tmp/worktrees/other-closed"),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            legacy_agent_name: None,
            repository: RepositoryId::parse("example/other-repo")?,
            forge: Forge::Github,
            branch: "issue-99-other".to_owned(),
        }),
    );
    unmapped_cleanup.closed = true;
    state
        .planning_mut()
        .session_cleanups
        .insert("term_other_closed".to_owned(), unmapped_cleanup);

    let work_decision =
        herdr_blocked_decision("dec-closed-work-workspace", 1, "term_work_closed", &t0)?;
    assert_work_target(&routing, &work_decision, &state, &empty)?;

    let unmapped_decision =
        herdr_blocked_decision("dec-closed-unmapped-workspace", 1, "term_other_closed", &t0)?;
    let err = routing
        .resolve_decision_target(&unmapped_decision, &state, &empty)
        .err()
        .ok_or("expected unmapped closed workspace to fail closed")?;
    assert!(
        matches!(err, RunError::WebhookOriginUnresolved { .. }),
        "{err}"
    );
    Ok(())
}
