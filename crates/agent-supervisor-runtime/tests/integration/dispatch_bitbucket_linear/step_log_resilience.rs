use super::*;

const SECOND_STEP_UUID: &str = "{bbbbbbbb-cccc-dddd-eeee-ffffffffffff}";
const SECOND_HEAD_SHA: &str = "b2c3d4e5f60123456789abcdef0123456789abcd";
const SECRET_TOKEN: &str = "bb-secret-bearer-token-999";
const SECRET_LOG_BODY: &str = "RAW_STEP_LOG_PRIVATE_KEY=hunter2";

struct StepLog406Commands {
    base: DispatchFixtureCommands,
    step_log_results: RefCell<std::collections::BTreeMap<String, Result<String, String>>>,
    fail_step_metadata: Cell<bool>,
    fail_pr_head: Cell<bool>,
    current_head: RefCell<String>,
    second_step_name: RefCell<String>,
}

impl Default for StepLog406Commands {
    fn default() -> Self {
        let mut logs = std::collections::BTreeMap::new();
        logs.insert(
            format!(
                "/repositories/{REPO}/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps/%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D/log"
            ),
            Err(format!(
                "bkt rejected operation: Error: 406 Not Acceptable\nAuthorization: Bearer {SECRET_TOKEN}\nAccept: application/json\n{SECRET_LOG_BODY}"
            )),
        );
        Self {
            base: DispatchFixtureCommands::default(),
            step_log_results: RefCell::new(logs),
            fail_step_metadata: Cell::new(false),
            fail_pr_head: Cell::new(false),
            current_head: RefCell::new(FULL_SHA.to_owned()),
            second_step_name: RefCell::new("Cargo check".to_owned()),
        }
    }
}

impl StepLog406Commands {
    fn log_calls(&self) -> Vec<Vec<String>> {
        self.base
            .calls
            .borrow()
            .iter()
            .filter(|(program, args)| {
                program == "bkt" && args.get(1).is_some_and(|path| path.ends_with("/log"))
            })
            .map(|(_, args)| args.clone())
            .collect()
    }

    fn clear_calls(&self) {
        self.base.calls.borrow_mut().clear();
    }
}

impl HerdrSource for StepLog406Commands {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        self.base.read_snapshot()
    }
}

impl DispatchCommand for StepLog406Commands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        if let ("bkt", ["api", path, ..]) = (program, words.as_slice()) {
            self.base
                .calls
                .borrow_mut()
                .push((program.to_owned(), args.to_vec()));
            if *path == format!("/repositories/{REPO}/pullrequests/42") {
                if self.fail_pr_head.get() {
                    return Err(RunError::WakeupDispatch {
                        message: "bkt rejected operation: Error: 503 Service Unavailable"
                            .to_owned(),
                    });
                }
                return Ok(json!({
                    "id": 42,
                    "title": "Fix billing pipeline",
                    "description": "Neutral Bitbucket PR body",
                    "links": {"html": {"href": format!("https://bitbucket.org/{REPO}/pull-requests/42")}},
                    "source": {
                        "commit": {"hash": *self.current_head.borrow()},
                        "branch": {"name": *self.base.branch.borrow()}
                    },
                    "destination": {
                        "branch": {"name": "main"},
                        "repository": {"full_name": REPO}
                    },
                    "author": {"uuid": "{work-bot}"}
                }));
            }
            if *path
                == format!(
                    "/repositories/{REPO}/pipelines/%7B11111111-2222-3333-4444-555555555555%7D"
                )
            {
                return Ok(json!({
                    "uuid": PIPELINE_UUID,
                    "target": {"commit": {"hash": *self.current_head.borrow()}},
                    "state": {"name": "COMPLETED", "result": {"name": "FAILED"}}
                }));
            }
            if path.contains("/steps/") {
                if self.fail_step_metadata.get() {
                    return Err(RunError::WakeupDispatch {
                        message: "bkt rejected operation: Error: 502 Bad Gateway".to_owned(),
                    });
                }
                let step_uuid = if path.contains("bbbbbbbb") {
                    SECOND_STEP_UUID
                } else {
                    STEP_UUID
                };
                return Ok(json!({
                    "uuid": step_uuid,
                    "name": *self.second_step_name.borrow(),
                    "state": {"name": "COMPLETED", "result": {"name": "FAILED"}}
                }));
            }
            return self.base.handle_bkt_json(path);
        }
        self.base.run(program, args)
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        if let ("bkt", ["api", path, ..]) = (program, words.as_slice())
            && path.ends_with("/log")
        {
            self.base
                .calls
                .borrow_mut()
                .push((program.to_owned(), args.to_vec()));
            let has_raw_accept = args.windows(2).any(|pair| {
                matches!(pair.first().map(String::as_str), Some("--header" | "-H"))
                    && pair.get(1).map(String::as_str) == Some("Accept: */*")
            });
            if !has_raw_accept {
                return Err(RunError::WakeupDispatch {
                    message: "bkt rejected operation: Error: 406 Not Acceptable".to_owned(),
                });
            }
            return match self.step_log_results.borrow().get(*path) {
                Some(Ok(body)) => Ok(body.clone()),
                Some(Err(err)) => Err(RunError::WakeupDispatch {
                    message: err.clone(),
                }),
                None => Err(RunError::WakeupDispatch {
                    message: format!("unexpected bkt log path: {path}"),
                }),
            };
        }
        if let ("git", ["-C", _, "rev-parse", "--verify", "HEAD^{commit}"]) =
            (program, words.as_slice())
        {
            self.base
                .calls
                .borrow_mut()
                .push((program.to_owned(), args.to_vec()));
            return Ok(self.current_head.borrow().clone());
        }
        self.base.run_text(program, args)
    }
}

fn bitbucket_step_snapshot(
    head_sha: &str,
    step_uuid: &str,
    step_state: &str,
    completed_on: &str,
    now: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    let mut responses = bitbucket_responses_json(step_state, "SUCCESSFUL", 1);
    let map = responses.as_object_mut().ok_or("responses object")?;
    map.insert(
        format!("/repositories/{REPO}/pullrequests?state=OPEN&pagelen=50"),
        json!({
            "values": [{
                "id": 42,
                "title": "Fix billing pipeline",
                "state": "OPEN",
                "draft": false,
                "updated_on": completed_on,
                "author": {"uuid": "{work-bot}"},
                "source": {"commit": {"hash": head_sha}},
                "links": {"html": {"href": format!("https://bitbucket.org/{REPO}/pull-requests/42")}}
            }]
        }),
    );
    let pipeline_state = if step_state == "FAILED" {
        json!({"name": "IN_PROGRESS"})
    } else {
        json!({"name": "COMPLETED", "result": {"name": step_state}})
    };
    map.insert(
        format!("/repositories/{REPO}/pipelines?target.commit.hash={head_sha}&pagelen=100"),
        json!({
            "values": [{
                "uuid": PIPELINE_UUID,
                "build_number": 9,
                "target": {"commit": {"hash": head_sha}},
                "state": pipeline_state,
                "created_on": completed_on,
                "completed_on": completed_on
            }]
        }),
    );
    map.insert(
        format!(
            "/repositories/{REPO}/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps?pagelen=100"
        ),
        json!({
            "values": [{
                "uuid": step_uuid,
                "name": "Cargo check",
                "run_number": 1,
                "state": {"name": "COMPLETED", "result": {"name": step_state}},
                "started_on": completed_on,
                "completed_on": completed_on
            }]
        }),
    );
    map.insert(
        format!("/repositories/{REPO}/commit/{head_sha}/statuses?pagelen=100"),
        json!({"values": []}),
    );
    map.insert(
        format!("/repositories/{REPO}/commit/{head_sha}/comments?pagelen=100"),
        json!({"values": []}),
    );
    let config = BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?;
    Ok(digest_bitbucket(
        &config,
        None,
        now,
        &StubBktTransport(responses),
    )?)
}

fn multi_start_policies(mut planning: agent_supervisor_runtime::plan::PlanPolicy) -> RunPolicies {
    planning.caps.active_per_repo = 2;
    planning.caps.new_starts_per_pass = 2;
    for rule in planning.repositories.values_mut() {
        rule.active_cap = Some(2);
    }
    RunPolicies {
        planning,
        ..RunPolicies::default()
    }
}

fn assert_sanitized_diagnostic(text: &str) {
    assert!(
        text.contains("view_failed_check_logs") && text.contains("HTTP 406"),
        "expected operation and HTTP 406 in diagnostic: {text}"
    );
    for forbidden in [
        SECRET_TOKEN,
        SECRET_LOG_BODY,
        "Authorization",
        "Bearer",
        "Accept:",
        "application/json",
    ] {
        assert!(
            !text.contains(forbidden),
            "diagnostic leaked forbidden fragment `{forbidden}`: {text}"
        );
    }
}

#[test]
fn direct_ci_fix_406_records_sanitized_diagnostic_dispatches_later_candidate_and_stops_repeating()
-> TestResult {
    let root = temp_dir("bb-406-direct")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: sources.dispatch.clone().ok_or("dispatch config")?,
        commands: StepLog406Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = multi_start_policies(sources.planning);

    let baseline_bb = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_step_snapshot(
            FULL_SHA,
            STEP_UUID,
            "SUCCESSFUL",
            "2026-12-16T11:00:00Z",
            ts("2026-12-16T11:00:00Z")?,
        )?,
    };
    let empty_linear = StaticAdapter {
        id: AdapterId::Linear,
        result: parse_linear_response(
            &json!({"data":{"issues":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}).to_string(),
            ts("2026-12-16T11:00:00Z")?,
        )?,
    };
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &dispatcher.commands,
        &[&baseline_bb, &empty_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    let failed_bb = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_step_snapshot(
            FULL_SHA,
            STEP_UUID,
            "FAILED",
            "2026-12-16T11:05:00Z",
            ts("2026-12-16T11:10:00Z")?,
        )?,
    };
    let ready_linear = StaticAdapter {
        id: AdapterId::Linear,
        result: linear_snapshot(0, ts("2026-12-16T11:10:00Z")?)?,
    };
    let pass1 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:10:00Z")?,
        &dispatcher.commands,
        &[&failed_bb, &ready_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    assert_eq!(pass1.sent_decisions.len(), 1);
    let log_calls = dispatcher.commands.log_calls();
    assert_eq!(log_calls.len(), 1);
    assert!(
        log_calls
            .first()
            .ok_or("expected log call")?
            .windows(2)
            .any(|pair| pair == ["--header", "Accept: */*"])
    );
    assert!(
        dispatcher
            .commands
            .base
            .calls
            .borrow()
            .iter()
            .any(|(prog, args)| {
                prog == "herdr"
                    && args.get(1).is_some_and(|sub| sub == "prompt")
                    && args.iter().any(|arg| arg.contains("ACME-42"))
            })
    );
    assert!(
        !dispatcher
            .commands
            .base
            .calls
            .borrow()
            .iter()
            .any(|(prog, args)| {
                prog == "herdr"
                    && args.get(1).is_some_and(|sub| sub == "prompt")
                    && args.iter().any(|arg| arg.contains("Work on PR"))
            })
    );
    let report_diag = pass1
        .partial_errors
        .iter()
        .find(|err| err.code().map(ErrorCode::as_str) == Some("ci_log_unavailable"))
        .ok_or("expected ci_log_unavailable partial error in pass1")?;
    assert_sanitized_diagnostic(report_diag.message().as_str());

    let state1 = store.load_state()?.ok_or("state after pass1")?;
    assert!(state1.planning().ci_attempts.is_empty());
    assert_eq!(state1.planning().ci_log_diagnostics.len(), 1);
    for diagnostic in state1.planning().ci_log_diagnostics.values() {
        assert_sanitized_diagnostic(diagnostic);
    }
    let interventions: Vec<_> = state1
        .decisions()
        .iter()
        .filter(|decision| decision.kind().as_str() == "ci_intervention")
        .collect();
    assert_eq!(interventions.len(), 1);
    assert_sanitized_diagnostic(
        interventions
            .first()
            .ok_or("expected ci_intervention")?
            .summary()
            .as_str(),
    );
    let observations_json = serde_json::to_string(
        &store
            .load_observations::<serde_json::Value>()?
            .ok_or("expected observations")?,
    )?;
    for forbidden in [SECRET_TOKEN, SECRET_LOG_BODY, "Authorization", "Bearer"] {
        assert!(!observations_json.contains(forbidden));
    }

    dispatcher.commands.clear_calls();
    let pass2 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:20:00Z")?,
        &dispatcher.commands,
        &[&failed_bb, &ready_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert!(
        dispatcher.commands.log_calls().is_empty(),
        "unchanged pass2 must not repeat failing step log request"
    );
    assert!(pass2.partial_errors.is_empty());
    let state2 = store.load_state()?.ok_or("state after pass2")?;
    assert_eq!(
        state2
            .decisions()
            .iter()
            .filter(|decision| decision.kind().as_str() == "ci_intervention")
            .count(),
        1
    );

    dispatcher.commands.clear_calls();
    dispatcher.commands.base.exists.set(false);
    dispatcher.commands.base.has_agent.set(false);
    "idle".clone_into(&mut dispatcher.commands.base.status.borrow_mut());
    dispatcher.commands.step_log_results.borrow_mut().insert(
        format!(
            "/repositories/{REPO}/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps/%7Bbbbbbbbb-cccc-dddd-eeee-ffffffffffff%7D/log"
        ),
        Ok("error[E0308]: mismatched types\n".to_owned()),
    );
    let new_step_bb = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_step_snapshot(
            FULL_SHA,
            SECOND_STEP_UUID,
            "FAILED",
            "2026-12-16T11:25:00Z",
            ts("2026-12-16T11:30:00Z")?,
        )?,
    };
    let pass3 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:30:00Z")?,
        &dispatcher.commands,
        &[&new_step_bb, &ready_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(dispatcher.commands.log_calls().len(), 1);
    assert_eq!(pass3.sent_decisions.len(), 1);
    let state3 = store.load_state()?.ok_or("state after pass3")?;
    assert_eq!(
        state3.planning().ci_attempts.values().copied().sum::<u8>(),
        1
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn build_step_intervention(
    adapter: &AdapterResult,
    id: &str,
    head_sha: &str,
    summary: &str,
    at: &str,
) -> Result<DecisionRecord, Box<dyn Error>> {
    let pr_key = PullRequestKey::new(
        Forge::Bitbucket,
        RepositoryId::parse(REPO)?,
        PullRequestNumber::new(42)?,
    );
    let ci_id = adapter
        .pull_requests()
        .first()
        .and_then(|pr| {
            pr.ci_runs()
                .iter()
                .find(|run| run.id().as_str().starts_with("step/"))
        })
        .ok_or("expected bitbucket step ci run")?
        .id()
        .clone();
    Ok(DecisionRecord::new_pending(
        DecisionId::parse(id)?,
        DecisionKind::parse("ci_intervention")?,
        vec![
            EventId::CiRun {
                pr: pr_key.clone(),
                ci_id,
                attempt: std::num::NonZeroU32::new(1).ok_or("nonzero")?,
                conclusion: agent_supervisor_domain::CiConclusion::Failure,
            },
            EventId::PullRequestHead {
                pr: pr_key,
                head_sha: agent_supervisor_domain::CommitSha::parse(head_sha)?,
            },
        ],
        NonEmptyText::parse(summary)?,
        ts(at)?,
    )?)
}

fn bb_step_adapter(
    head_sha: &str,
    step_uuid: &str,
    step_state: &str,
    completed_on: &str,
    at: &str,
) -> Result<StaticAdapter, Box<dyn Error>> {
    Ok(StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_step_snapshot(head_sha, step_uuid, step_state, completed_on, ts(at)?)?,
    })
}

fn empty_linear_adapter(at: &str) -> Result<StaticAdapter, Box<dyn Error>> {
    Ok(StaticAdapter {
        id: AdapterId::Linear,
        result: parse_linear_response(
            &json!({"data":{"issues":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}).to_string(),
            ts(at)?,
        )?,
    })
}

fn insert_pending_step_intervention(
    store: &StateStore,
    adapter: &AdapterResult,
    id: &str,
    head_sha: &str,
    summary: &str,
    at: &str,
) -> TestResult {
    let intervention = build_step_intervention(adapter, id, head_sha, summary, at)?;
    let lock = acquire_lock(store)?;
    let mut state = lock.load_state()?.ok_or("state")?;
    state.insert_pending_decision(intervention)?;
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

#[test]
fn ci_intervention_recheck_406_completes_dispatches_later_candidate_and_reevaluates_new_head()
-> TestResult {
    let root = temp_dir("bb-406-intervention")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: sources.dispatch.clone().ok_or("dispatch config")?,
        commands: StepLog406Commands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = multi_start_policies(sources.planning);

    let failed_bb = bb_step_adapter(
        FULL_SHA,
        STEP_UUID,
        "FAILED",
        "2026-12-16T11:00:00Z",
        "2026-12-16T11:00:00Z",
    )?;
    let empty_linear = empty_linear_adapter("2026-12-16T11:00:00Z")?;
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &dispatcher.commands,
        &[&failed_bb, &empty_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    insert_pending_step_intervention(
        &store,
        &failed_bb.result,
        "bb-ci-int-406",
        FULL_SHA,
        "CI intervention pending recheck",
        "2026-12-16T11:00:00Z",
    )?;

    let ready_linear = StaticAdapter {
        id: AdapterId::Linear,
        result: linear_snapshot(0, ts("2026-12-16T11:10:00Z")?)?,
    };
    let pass1 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:10:00Z")?,
        &dispatcher.commands,
        &[&failed_bb, &ready_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(pass1.sent_decisions.len(), 1);
    assert_eq!(dispatcher.commands.log_calls().len(), 1);
    let report_diag = pass1
        .partial_errors
        .iter()
        .find(|err| err.code().map(ErrorCode::as_str) == Some("ci_log_unavailable"))
        .ok_or("expected ci_log_unavailable partial error in intervention pass1")?;
    assert_sanitized_diagnostic(report_diag.message().as_str());

    dispatcher.commands.clear_calls();
    let pass2 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:20:00Z")?,
        &dispatcher.commands,
        &[&failed_bb, &ready_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert!(dispatcher.commands.log_calls().is_empty());
    assert!(pass2.partial_errors.is_empty());

    dispatcher.commands.clear_calls();
    dispatcher.commands.base.exists.set(false);
    dispatcher.commands.base.has_agent.set(false);
    "idle".clone_into(&mut dispatcher.commands.base.status.borrow_mut());
    SECOND_HEAD_SHA.clone_into(&mut dispatcher.commands.current_head.borrow_mut());
    let new_head_bb = bb_step_adapter(
        SECOND_HEAD_SHA,
        STEP_UUID,
        "FAILED",
        "2026-12-16T11:25:00Z",
        "2026-12-16T11:30:00Z",
    )?;
    let pass3 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:30:00Z")?,
        &dispatcher.commands,
        &[&new_head_bb, &ready_linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(dispatcher.commands.log_calls().len(), 1);
    assert!(
        pass3
            .obsoleted_decisions
            .contains(&DecisionId::parse("bb-ci-int-406")?)
    );
    let state3 = store.load_state()?.ok_or("state after pass3")?;
    assert_eq!(state3.planning().ci_log_diagnostics.len(), 2);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn assert_metadata_failure_case(fail_head: bool) -> TestResult {
    let root = temp_dir(if fail_head {
        "bb-meta-head-fail"
    } else {
        "bb-meta-step-fail"
    })?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let commands = StepLog406Commands::default();
    commands.fail_pr_head.set(fail_head);
    commands.fail_step_metadata.set(!fail_head);
    let dispatcher = WorkflowDispatcher {
        config: sources.dispatch.clone().ok_or("dispatch config")?,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = multi_start_policies(sources.planning);

    let baseline_bb = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_step_snapshot(
            FULL_SHA,
            STEP_UUID,
            "SUCCESSFUL",
            "2026-12-16T11:00:00Z",
            ts("2026-12-16T11:00:00Z")?,
        )?,
    };
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &dispatcher.commands,
        &[&baseline_bb],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let failed_bb = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_step_snapshot(
            FULL_SHA,
            STEP_UUID,
            "FAILED",
            "2026-12-16T11:05:00Z",
            ts("2026-12-16T11:10:00Z")?,
        )?,
    };
    let result = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:10:00Z")?,
        &dispatcher.commands,
        &[&failed_bb],
        &Quota,
        &dispatcher,
        &policies,
    );
    assert!(result.is_err(), "metadata/head failure must fail closed");
    let mut live_state = store.load_state()?.ok_or("state")?;
    assert!(
        !live_state
            .decisions()
            .iter()
            .any(|decision| decision.kind().as_str() == "ci_intervention")
    );
    assert!(live_state.planning().ci_attempts.is_empty());
    assert!(live_state.planning().ci_log_diagnostics.is_empty());

    let intervention = build_step_intervention(
        &failed_bb.result,
        "bb-ci-int-meta-fail",
        FULL_SHA,
        "CI intervention metadata guard",
        "2026-12-16T11:10:00Z",
    )?;
    live_state.set_live_adapters(std::slice::from_ref(&failed_bb.result));
    let eval = dispatcher.evaluate_ci_intervention(
        &intervention,
        &live_state,
        &EmptyHerdr.read_snapshot()?,
        &policies.planning,
        std::slice::from_ref(&intervention),
    );
    assert!(
        eval.is_err(),
        "intervention recheck metadata/head failure must fail closed"
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn failed_bitbucket_metadata_or_pr_head_reads_still_fail_closed() -> TestResult {
    assert_metadata_failure_case(false)?;
    assert_metadata_failure_case(true)
}
