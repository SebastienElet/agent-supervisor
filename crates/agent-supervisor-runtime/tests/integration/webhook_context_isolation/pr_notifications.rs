use super::*;

fn make_bitbucket_adapter(at: &Timestamp) -> Result<AdapterResult, Box<dyn Error>> {
    let bb_pr = PullRequest::new(PullRequestInput {
        forge: Forge::Bitbucket,
        repository: RepositoryId::parse("example/work-bb")?,
        number: PullRequestNumber::new(34)?,
        title: NonEmptyText::parse("Bitbucket PR")?,
        author: ActorId::parse("octocat")?,
        source_branch: None,
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse("cccccccccccccccccccccccccccccccccccccccc")?,
        merge_commit_sha: None,
        updated_at: at.clone(),
        ci_runs: vec![CiRun::new(
            ExternalId::parse("bb-check-34")?,
            NonEmptyText::parse("ci")?,
            1,
            CiStatus::Completed,
            Some(CiConclusion::Failure),
            Some(at.clone()),
        )?],
        reviews: Vec::new(),
        requested_reviewers: None,
        reviewer_assignments: None,
        review_viewer: None,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?;
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Bitbucket,
        collected_at: at.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Requests,
            1,
            Some(999),
            Some(1000),
            None,
        )?,
        partial_errors: Vec::new(),
        pull_requests: vec![bb_pr],
        tickets: Vec::new(),
    })?)
}

#[test]
fn pr_operator_notifications_without_an_agent_question_stay_local() -> TestResult {
    let temp = TempRoot::new("context-isolation", "pr-notif-human-ctx")?;
    let store = temp.store(RunMode::Live);
    let policy = two_repo_policy()?;

    let mut routing = isolated_routing_with_default_for_personal();
    routing
        .contexts
        .get_mut("work")
        .ok_or("work context")?
        .insert(
            WorkflowForge::Bitbucket,
            SourceScope {
                repos: vec!["example/work-bb".to_owned()],
                bots: Vec::new(),
                worktrees: Vec::new(),
            },
        );

    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher =
        build_work_and_legacy_dispatcher(routing.clone(), ok_status(), &legacy_calls, &work_calls)?;

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let gh_pr = make_pr("example/work-api", 12, &t0, Some(CiConclusion::Failure))?;
    let gh_adapter = github_adapter(&t0, vec![gh_pr], Vec::new(), Vec::new())?;
    let bb_adapter = make_bitbucket_adapter(&t0)?;

    let gh_id = DecisionId::parse("dec-gh-ci-notif")?;
    let bb_id = DecisionId::parse("dec-bb-ci-notif")?;
    let mut initial = MachineState::empty(RunMode::Live, t0.clone());
    initial.upsert_adapter(gh_adapter.clone());
    initial.upsert_adapter(bb_adapter.clone());
    initial.insert_pending_decision(DecisionRecord::new_pending(
        gh_id,
        DecisionKind::parse("ci_intervention")?,
        vec!["github:example/work-api#12:ci=check-12:attempt=1:failure".parse()?],
        NonEmptyText::parse("CI intervention on GitHub PR")?,
        t0.clone(),
    )?)?;
    initial.insert_pending_decision(DecisionRecord::new_pending(
        bb_id.clone(),
        DecisionKind::parse("ci_intervention")?,
        vec!["bitbucket:example/work-bb#34:ci=bb-check-34:attempt=1:failure".parse()?],
        NonEmptyText::parse("CI intervention on Bitbucket PR")?,
        t0,
    )?)?;
    initial.set_decision_human_context(
        &bb_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("bitbucket:example/work-bb#34")?,
            question: None,
        },
    )?;
    let bb_decision = initial.active_decision(&bb_id).ok_or("bb decision")?;
    assert_work_target(&routing, bb_decision, &initial, &empty_herdr()?)?;
    save_state(&store, &initial)?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let gh_src = StaticAdapter::ok(gh_adapter);
    let bb_src = StaticAdapter::ok(bb_adapter);
    let report = run_pass_with_adapters(
        &store,
        t1,
        empty_herdr()?,
        &[&gh_src, &bb_src],
        &policy,
        None,
        &dispatcher,
    )?;

    assert!(
        report.blocked_webhooks.is_empty(),
        "{:?}",
        report.blocked_webhooks
    );
    assert!(report.sent_decisions.is_empty());
    assert!(work_calls.lock().map_err(|_| "lock")?.is_empty());
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}
