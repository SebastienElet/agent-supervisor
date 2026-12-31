use std::num::NonZeroU32;

use agent_supervisor_collect::linear::parse_response as parse_linear_response;
use agent_supervisor_domain::{HerdrId, PullRequestKey, PullRequestNumber};
use agent_supervisor_store::{
    cleanup::{CloseRequest, SessionCleanup, WorkspaceLaunch},
    store::{DecisionId, DecisionRecord},
};

use super::*;

struct PostMergeHarness {
    root: std::path::PathBuf,
    store: StateStore,
    dispatcher: WorkflowDispatcher<DispatchFixtureCommands>,
    policies: RunPolicies,
}

impl PostMergeHarness {
    fn new(
        label: &str,
        include_validation_step: bool,
        custom_labels: &[&str],
    ) -> Result<Self, Box<dyn Error>> {
        let root = temp_dir(&format!("post-merge-{label}"))?;
        let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
        fs::write(
            root.join("prompts/post-merge-validation.md"),
            "Validate merged {{ticket.id}} in {{repo}}: {{ticket.title}} | {{ticket.acceptance}} | {{ticket.links}}",
        )?;
        let mut config_toml = fs::read_to_string(&config_path)?;
        if !custom_labels.is_empty() {
            let formatted = custom_labels
                .iter()
                .map(|value| format!("\"{value}\""))
                .collect::<Vec<_>>()
                .join(", ");
            config_toml = config_toml.replace(
                "assignee_id = \"linear-user-1\"",
                &format!(
                    "assignee_id = \"linear-user-1\"\npost_merge_validation_labels = [{formatted}]"
                ),
            );
        }
        if include_validation_step {
            config_toml.push_str(
                r#"
[workflows.ticket.steps.validate_post_merge]
on = ["post_merge_validation"]
when = ["assigned", "open"]
priority = 85
action = "agent"
prompt = "prompts/post-merge-validation.md"
variables = ["repo", "ticket.id", "ticket.title", "ticket.description", "ticket.acceptance", "ticket.links"]
required_variables = ["ticket.id", "ticket.title"]
"#,
            );
        }
        fs::write(&config_path, config_toml)?;
        let sources = load_sources(&config_path)?;
        let mut dispatch = sources.dispatch.ok_or("dispatch config")?;
        dispatch.completion_confirm_secs = NonZeroU32::new(60).ok_or("confirmation period")?;
        Ok(Self {
            store: StateStore::new(root.join("state"), RunMode::Live),
            root,
            dispatcher: WorkflowDispatcher {
                config: dispatch,
                commands: DispatchFixtureCommands::default(),
                notifications: Box::new(DisabledWakeupDispatcher),
            },
            policies: RunPolicies {
                planning: sources.planning,
                ..RunPolicies::default()
            },
        })
    }

    fn seed_merged_and_closed_implementation(&self) -> TestResult {
        let initial = linear_ticket_snapshot("unstarted", None, "2026-12-16T11:00:00Z", &[])?;
        self.pass(0, initial.clone(), None)?;
        let started = self.pass(2, initial, None)?;
        assert_eq!(started.sent_decisions.len(), 1);
        let commands = &self.dispatcher.commands;
        commands.completion.set(Some(1));
        commands.seq.set(3);
        "done".clone_into(&mut commands.status.borrow_mut());
        let in_review =
            linear_ticket_snapshot("started", Some("In Review"), "2026-12-16T11:05:00Z", &[])?;
        self.pass(12, in_review.clone(), None)?;
        self.pass(13, in_review, None)?;

        let lock = acquire_lock(&self.store)?;
        let mut state = lock.load_state()?.ok_or("state")?;
        let mut cleanup = SessionCleanup::new(
            "ACME-42".to_owned(),
            Some(WorkspaceLaunch {
                workspace: HerdrId::parse("w-impl")?,
                root_pane: HerdrId::parse("pane-impl")?,
                checkout: self.root.join("checkout-impl"),
                runtime: agent_supervisor_domain::HerdrRuntime::Tui,
                legacy_agent_name: None,
                repository: RepositoryId::parse(REPO)?,
                forge: Forge::Bitbucket,
                branch: "ACME-42-workflow".to_owned(),
            }),
        );
        cleanup.request = Some(CloseRequest {
            reason: "pull_request_merged".to_owned(),
            merged_pull_request: Some(PullRequestKey::new(
                Forge::Bitbucket,
                RepositoryId::parse(REPO)?,
                PullRequestNumber::new(42)?,
            )),
            repo_root: None,
            branch: None,
        });
        cleanup.closed = true;
        cleanup.event(
            &ts("2026-12-16T11:13:00Z")?,
            "closed:pull_request_merged".to_owned(),
        );
        state
            .planning_mut()
            .session_cleanups
            .insert("term-impl".to_owned(), cleanup);
        state.planning_mut().executions.clear();
        lock.save_state(&state)?;
        lock.release()?;

        commands.calls.borrow_mut().clear();
        commands.exists.set(false);
        commands.has_agent.set(false);
        "idle".clone_into(&mut commands.status.borrow_mut());
        commands.seq.set(1);
        commands.completion.set(None);
        "ACME-42-post-merge-validation".clone_into(&mut commands.branch.borrow_mut());
        Ok(())
    }

    fn pass(
        &self,
        minute: u8,
        linear: AdapterResult,
        forge: Option<AdapterResult>,
    ) -> Result<agent_supervisor_runtime::run::RunReport, Box<dyn Error>> {
        let now = ts(&format!("2026-12-16T11:{minute:02}:00Z"))?;
        let linear_source = StaticAdapter {
            id: AdapterId::Linear,
            result: linear,
        };
        let forge_source = forge.map(|result| StaticAdapter {
            id: result.adapter(),
            result,
        });
        let mut adapters: Vec<&dyn AdapterSource> = vec![&linear_source];
        if let Some(source) = forge_source.as_ref() {
            adapters.push(source);
        }
        Ok(run_pass_with_planning(
            &self.store,
            now,
            &self.dispatcher.commands,
            &adapters,
            &Quota,
            &self.dispatcher,
            &self.policies,
        )?)
    }
}

fn linear_ticket_snapshot(
    state_type: &str,
    state_name: Option<&str>,
    updated_at: &str,
    labels: &[&str],
) -> Result<AdapterResult, Box<dyn Error>> {
    let conn = |nodes| json!({"nodes": nodes, "pageInfo": {"hasNextPage": false}});
    let label_nodes: Vec<_> = labels.iter().map(|name| json!({"name": name})).collect();
    let state_json = state_name.map_or_else(
        || json!({"type": state_type}),
        |name| json!({"type": state_type, "name": name}),
    );
    let body = json!({
        "data": {
            "issues": conn(json!([{
                "id": "linear-uuid-42",
                "identifier": "ACME-42",
                "title": "Ship Bitbucket and Linear dispatch",
                "state": state_json,
                "createdAt": "2026-12-15T14:00:00Z",
                "updatedAt": updated_at,
                "priority": 2,
                "description": "Implement direct workflow dispatch for ACME-42",
                "creator": {"id": "linear-user-1"},
                "assignee": {"id": "linear-user-1"},
                "labels": conn(json!(label_nodes)),
                "comments": conn(json!([]))
            }]))
        }
    })
    .to_string();
    Ok(parse_linear_response(&body, ts(updated_at)?)?)
}

fn plan_reason(
    report: &agent_supervisor_runtime::run::RunReport,
    work: &str,
) -> Result<Option<Reason>, Box<dyn Error>> {
    Ok(report
        .plan
        .as_ref()
        .ok_or("plan")?
        .items
        .iter()
        .find(|item| item.candidate.work_id == work)
        .map(|item| item.reason))
}

#[test]
fn ordinary_same_revision_remains_handled_while_reopened_in_progress_reselects() -> TestResult {
    let h = PostMergeHarness::new("ordinary-update", true, &[])?;
    h.seed_merged_and_closed_implementation()?;

    let same_revision = linear_ticket_snapshot("unstarted", None, "2026-12-16T11:00:00Z", &[])?;
    let same = h.pass(18, same_revision, None)?;
    assert!(same.sent_decisions.is_empty());
    assert_eq!(plan_reason(&same, "ACME-42")?, Some(Reason::Handled));
    assert!(h.dispatcher.commands.calls.borrow().is_empty());

    let moved_back =
        linear_ticket_snapshot("started", Some("In Progress"), "2026-12-16T11:20:00Z", &[])?;
    let reopened = h.pass(20, moved_back, None)?;
    assert_eq!(reopened.sent_decisions.len(), 1);
    let state = h.store.load_state()?.ok_or("state after reopen")?;
    let exec = state
        .planning()
        .executions
        .get("ACME-42")
        .ok_or("reopened execution")?;
    assert_ne!(exec.step, "validate_post_merge");
    assert!(exec.expects_pr);
    Ok(())
}

fn assert_validation_question_surfaced(
    state: &agent_supervisor_store::store::MachineState,
    validation_id: &DecisionId,
) {
    assert_eq!(
        state
            .historical_decision(validation_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    assert!(
        state
            .decisions()
            .iter()
            .all(|decision| decision.kind().as_str() != "finished_without_pr"),
        "post-merge validation step without pr_opened must not emit finished_without_pr"
    );
    assert!(
        state.decisions().iter().any(|decision| {
            decision.kind().as_str() == "agent_question"
                && decision.human_context().is_some_and(|ctx| {
                    ctx.work_id.as_str() == "ACME-42"
                        && ctx.question.as_ref().is_some_and(|q| {
                            q.as_str().contains("confirm staging smoke test passed")
                        })
                })
        }),
        "operator question must be surfaced from validation run"
    );
}

#[test]
fn explicit_post_merge_validation_dispatches_once_deduplicates_updates_and_surfaces_questions()
-> TestResult {
    let h = PostMergeHarness::new("explicit-dispatch", true, &[])?;
    h.seed_merged_and_closed_implementation()?;

    let validation_request = linear_ticket_snapshot(
        "started",
        Some("In Progress"),
        "2026-12-16T11:20:00Z",
        &["post-merge-validation"],
    )?;
    let first = h.pass(20, validation_request.clone(), None)?;
    assert_eq!(first.sent_decisions.len(), 1);
    let validation_id = first.sent_decisions.first().ok_or("validation id")?.clone();
    let prompt = h
        .dispatcher
        .commands
        .last_prompt()
        .ok_or("validation prompt")?;
    assert!(prompt.starts_with("Validate merged "), "{prompt}");
    assert!(prompt.contains("ACME-42"), "{prompt}");
    assert!(
        prompt.contains(&format!(
            "agent-supervisor events reserve-linear-update --decision '{}' --state-dir '{}'",
            validation_id.as_str(),
            h.root.join("state").display()
        )),
        "{prompt}"
    );
    assert!(
        h.dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(p, args)| {
                p == "herdr"
                    && args.get(1).is_some_and(|sub| sub == "create")
                    && args
                        .iter()
                        .any(|arg| arg == "ACME-42-post-merge-validation")
            })
    );
    let after_launch = h.store.load_state()?.ok_or("state")?;
    let exec = after_launch
        .planning()
        .executions
        .get("ACME-42")
        .ok_or("execution")?;
    assert_eq!(exec.workflow, "ticket");
    assert_eq!(exec.step, "validate_post_merge");
    assert!(!exec.expects_pr);

    let while_working = h.pass(22, validation_request, None)?;
    assert!(while_working.sent_decisions.is_empty());

    let lock = acquire_lock(&h.store)?;
    let mut state = lock.load_state()?.ok_or("state before question")?;
    state.record_agent_question(
        &validation_id,
        NonEmptyText::parse("Please confirm staging smoke test passed before closing ACME-42.")?,
    )?;
    lock.save_state(&state)?;
    lock.release()?;

    h.dispatcher.commands.completion.set(Some(1));
    h.dispatcher.commands.seq.set(3);
    "done".clone_into(&mut h.dispatcher.commands.status.borrow_mut());

    let updated_during_validation = linear_ticket_snapshot(
        "started",
        Some("In Progress"),
        "2026-12-16T11:24:00Z",
        &["post-merge-validation"],
    )?;
    let observe_finish = h.pass(25, updated_during_validation.clone(), None)?;
    assert!(observe_finish.sent_decisions.is_empty());
    let confirm_finish = h.pass(26, updated_during_validation, None)?;
    assert!(confirm_finish.sent_decisions.is_empty());

    let state = h
        .store
        .load_state()?
        .ok_or("state after validation finish")?;
    assert_validation_question_surfaced(&state, &validation_id);

    h.dispatcher.commands.exists.set(false);
    h.dispatcher.commands.has_agent.set(false);
    let later_update = linear_ticket_snapshot(
        "started",
        Some("In Progress"),
        "2026-12-16T11:30:00Z",
        &["post-merge-validation"],
    )?;
    let repeated = h.pass(30, later_update, None)?;
    assert!(repeated.sent_decisions.is_empty());
    assert_eq!(plan_reason(&repeated, "ACME-42")?, Some(Reason::Handled));
    Ok(())
}

#[test]
fn degraded_pass_does_not_relaunch_same_request_but_readding_label_starts_new_episode() -> TestResult
{
    let h = PostMergeHarness::new("episodes", true, &[])?;
    h.seed_merged_and_closed_implementation()?;

    let req1 = linear_ticket_snapshot(
        "started",
        Some("In Progress"),
        "2026-12-16T11:20:00Z",
        &["post-merge-validation"],
    )?;
    let launched = h.pass(20, req1.clone(), None)?;
    assert_eq!(launched.sent_decisions.len(), 1);
    let first_id: DecisionId = launched.sent_decisions.first().ok_or("first id")?.clone();

    h.dispatcher.commands.completion.set(Some(1));
    h.dispatcher.commands.seq.set(3);
    "done".clone_into(&mut h.dispatcher.commands.status.borrow_mut());
    h.pass(25, req1.clone(), None)?;
    h.pass(26, req1.clone(), None)?;
    h.dispatcher.commands.exists.set(false);
    h.dispatcher.commands.has_agent.set(false);
    "idle".clone_into(&mut h.dispatcher.commands.status.borrow_mut());
    h.dispatcher.commands.seq.set(1);
    h.dispatcher.commands.completion.set(None);

    let degraded = linear_error_result(
        ts("2026-12-16T11:28:00Z")?,
        vec![PartialError::new(
            PartialErrorScope::Adapter,
            Some(ErrorCode::parse("graphql_partial")?),
            NonEmptyText::parse("Linear temporary outage")?,
        )],
    )?;
    assert!(h.pass(28, degraded, None)?.sent_decisions.is_empty());
    let after_recovery = h.pass(30, req1, None)?;
    assert!(after_recovery.sent_decisions.is_empty());

    let without_label =
        linear_ticket_snapshot("started", Some("In Review"), "2026-12-16T11:32:00Z", &[])?;
    assert!(h.pass(32, without_label, None)?.sent_decisions.is_empty());

    let req2 = linear_ticket_snapshot(
        "started",
        Some("In Progress"),
        "2026-12-16T11:40:00Z",
        &["post-merge-validation"],
    )?;
    let second_launch = h.pass(40, req2, None)?;
    assert_eq!(second_launch.sent_decisions.len(), 1);
    let second_id = second_launch.sent_decisions.first().ok_or("second id")?;
    assert_ne!(&first_id, second_id);
    Ok(())
}

#[test]
fn missing_validation_step_fails_closed_custom_label_works_and_open_pr_blocks() -> TestResult {
    let h_missing = PostMergeHarness::new("missing-step", false, &[])?;
    h_missing.seed_merged_and_closed_implementation()?;
    let req = linear_ticket_snapshot(
        "started",
        Some("In Progress"),
        "2026-12-16T11:20:00Z",
        &["post-merge-validation"],
    )?;
    let unresolved = h_missing.pass(20, req, None)?;
    assert!(unresolved.sent_decisions.is_empty());
    assert_eq!(
        plan_reason(&unresolved, "ACME-42")?,
        Some(Reason::UnresolvedWorkflowStep)
    );
    assert!(h_missing.dispatcher.commands.calls.borrow().is_empty());

    let h_custom = PostMergeHarness::new("custom-label", true, &["verify-merged"])?;
    h_custom.seed_merged_and_closed_implementation()?;
    let default_label = linear_ticket_snapshot(
        "unstarted",
        None,
        "2026-12-16T11:00:00Z",
        &["post-merge-validation"],
    )?;
    let ignored_default = h_custom.pass(20, default_label, None)?;
    assert!(ignored_default.sent_decisions.is_empty());
    assert_eq!(
        plan_reason(&ignored_default, "ACME-42")?,
        Some(Reason::Handled)
    );

    let custom_req = linear_ticket_snapshot(
        "started",
        Some("In Progress"),
        "2026-12-16T11:25:00Z",
        &["verify-merged"],
    )?;
    let open_pr = bitbucket_snapshot("SUCCESSFUL", "SUCCESSFUL", 0, ts("2026-12-16T11:25:00Z")?)?;
    let mut open_pr_json = serde_json::to_value(open_pr)?;
    *open_pr_json
        .pointer_mut("/pull_requests/0/title")
        .ok_or("pr title")? = json!("Follow-up (ACME-42)");
    let blocked_by_pr = h_custom.pass(
        25,
        custom_req.clone(),
        Some(serde_json::from_value(open_pr_json)?),
    )?;
    assert!(blocked_by_pr.sent_decisions.is_empty());
    assert_eq!(
        plan_reason(&blocked_by_pr, "ACME-42")?,
        Some(Reason::LinkedPr)
    );

    let launched = h_custom.pass(32, custom_req, None)?;
    assert_eq!(launched.sent_decisions.len(), 1);
    Ok(())
}

#[test]
fn github_targeted_linear_ticket_dispatches_post_merge_validation_despite_merged_impl_branch()
-> TestResult {
    let root = temp_dir("post-merge-github-target")?;
    let config_path = write_bitbucket_linear_config(&root, "github")?;
    fs::write(
        root.join("prompts/post-merge-validation.md"),
        "Validate merged {{ticket.id}} in {{repo}}: {{ticket.title}}",
    )?;
    let mut config_toml = fs::read_to_string(&config_path)?;
    config_toml.push_str(
        r#"
[workflows.ticket.steps.validate_post_merge]
on = ["post_merge_validation"]
when = ["assigned", "open"]
priority = 85
action = "agent"
prompt = "prompts/post-merge-validation.md"
variables = ["repo", "ticket.id", "ticket.title"]
required_variables = ["ticket.id", "ticket.title"]
"#,
    );
    fs::write(&config_path, config_toml)?;
    let sources = load_sources(&config_path)?;
    let mut dispatch = sources.dispatch.ok_or("dispatch config")?;
    dispatch.completion_confirm_secs = NonZeroU32::new(60).ok_or("confirmation period")?;
    let commands = DispatchFixtureCommands::default();
    "git@github.com:acme-corp/service.git".clone_into(&mut commands.origin.borrow_mut());
    let h = PostMergeHarness {
        store: StateStore::new(root.join("state"), RunMode::Live),
        root,
        dispatcher: WorkflowDispatcher {
            config: dispatch,
            commands,
            notifications: Box::new(DisabledWakeupDispatcher),
        },
        policies: RunPolicies {
            planning: sources.planning,
            ..RunPolicies::default()
        },
    };
    h.seed_merged_and_closed_implementation()?;

    let req = linear_ticket_snapshot(
        "started",
        Some("In Progress"),
        "2026-12-16T11:20:00Z",
        &["post-merge-validation"],
    )?;
    let launched = h.pass(20, req, None)?;
    assert_eq!(launched.sent_decisions.len(), 1);
    assert!(
        !h.dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, args)| {
                program == "gh" && args.first().is_some_and(|sub| sub == "pr")
            })
    );
    Ok(())
}
