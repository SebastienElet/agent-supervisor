use std::num::NonZeroU32;

use agent_supervisor_domain::{
    AdapterResultInput, PartialError, PartialErrorScope, SCHEMA_VERSION,
};

use super::*;
use agent_supervisor_store::store::MachineState;

struct CompletionHarness {
    store: StateStore,
    dispatcher: WorkflowDispatcher<DispatchFixtureCommands>,
    policies: RunPolicies,
}

impl CompletionHarness {
    fn new() -> Result<Self, Box<dyn Error>> {
        let root = temp_dir("linked-pr-completion")?;
        let path = write_bitbucket_linear_config(&root, "bitbucket")?;
        let sources = load_sources(&path)?;
        let mut config = sources.dispatch.ok_or("dispatch config")?;
        config.completion_confirm_secs = NonZeroU32::new(60).ok_or("confirmation period")?;
        Ok(Self {
            store: StateStore::new(root.join("state"), RunMode::Live),
            dispatcher: WorkflowDispatcher {
                config,
                commands: DispatchFixtureCommands::default(),
                notifications: Box::new(DisabledWakeupDispatcher),
            },
            policies: RunPolicies {
                planning: sources.planning,
                ..RunPolicies::default()
            },
        })
    }

    fn pass(
        &self,
        minute: u8,
        forge: Option<&AdapterResult>,
    ) -> Result<agent_supervisor_runtime::run::RunReport, Box<dyn Error>> {
        let forge = forge.map(|result| StaticAdapter {
            id: result.adapter(),
            result: result.clone(),
        });
        self.pass_with_source(
            minute,
            forge.as_ref().map(|source| source as &dyn AdapterSource),
        )
    }

    fn pass_with_source(
        &self,
        minute: u8,
        forge: Option<&dyn AdapterSource>,
    ) -> Result<agent_supervisor_runtime::run::RunReport, Box<dyn Error>> {
        let now = ts(&format!("2026-12-16T11:{minute:02}:00Z"))?;
        let linear = StaticAdapter {
            id: AdapterId::Linear,
            result: linear_snapshot(0, now.clone())?,
        };
        let mut adapters: Vec<&dyn AdapterSource> = vec![&linear];
        adapters.extend(forge);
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

    fn start_then_stop(&self, forge: &AdapterResult) -> TestResult {
        self.pass(0, None)?;
        assert_eq!(self.pass(2, None)?.sent_decisions.len(), 1);
        let commands = &self.dispatcher.commands;
        commands.completion.set(Some(1));
        commands.seq.set(3);
        "done".clone_into(&mut commands.status.borrow_mut());
        self.pass(12, Some(forge))?;
        self.pass(13, Some(forge))?;
        Ok(())
    }
}

struct MergeLookup {
    repository: RepositoryId,
    empty: AdapterResult,
    merged: AdapterResult,
}

impl AdapterSource for MergeLookup {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Bitbucket
    }

    fn collect(&self, _: Option<&ApiConsumption>, _: Timestamp) -> Result<AdapterResult, RunError> {
        Ok(self.empty.clone())
    }

    fn collect_for_pass(
        &self,
        _: Option<&agent_supervisor_store::store::AdapterMemory>,
        _: Timestamp,
        targets: &std::collections::BTreeMap<RepositoryId, std::collections::BTreeSet<String>>,
    ) -> Result<AdapterResult, RunError> {
        Ok(
            if targets
                .get(&self.repository)
                .is_some_and(|keys| keys.contains("ACME-42"))
            {
                self.merged.clone()
            } else {
                self.empty.clone()
            },
        )
    }
}

#[test]
fn completed_linear_ticket_looks_up_merged_pr_by_ticket_on_a_different_branch() -> TestResult {
    for (key, expected_alert) in [("ACME-42", false), ("ACME-421", true)] {
        let h = CompletionHarness::new()?;
        h.pass(0, None)?;
        assert_eq!(h.pass(2, None)?.sent_decisions.len(), 1);
        let commands = &h.dispatcher.commands;
        commands.completion.set(Some(1));
        commands.seq.set(3);
        "done".clone_into(&mut commands.status.borrow_mut());

        let mut merged = serde_json::to_value(collected_pr(
            &format!("Implement example ({key})"),
            &format!("feature/{}", key.to_ascii_lowercase()),
        )?)?;
        *merged
            .pointer_mut("/pull_requests/0/state")
            .ok_or("PR state")? = json!("merged");
        let mut empty = merged.clone();
        *empty.get_mut("pull_requests").ok_or("pull requests")? = json!([]);
        let forge = MergeLookup {
            repository: RepositoryId::parse(REPO)?,
            empty: serde_json::from_value(empty)?,
            merged: serde_json::from_value(merged)?,
        };
        h.pass_with_source(12, Some(&forge))?;
        let report = h.pass_with_source(13, Some(&forge))?;
        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            outstanding_alerts(&state).count(),
            usize::from(expected_alert),
            "{key}"
        );
        assert_eq!(
            state.planning().incidents.active.contains_key("ACME-42"),
            expected_alert,
            "{key}"
        );
        if !expected_alert {
            assert!(report.sent_decisions.is_empty());
            assert!(report.plan.ok_or("plan")?.items.iter().any(|item| {
                item.candidate.work_id == "ACME-42" && item.reason == Reason::Handled
            }));
            commands.has_agent.set(false);
            let report = h.pass_with_source(24, Some(&forge))?;
            assert!(report.sent_decisions.is_empty());
            assert!(
                report
                    .plan
                    .ok_or("plan after terminal loss")?
                    .items
                    .iter()
                    .any(|item| {
                        item.candidate.work_id == "ACME-42" && item.reason == Reason::Handled
                    })
            );
        }
    }
    Ok(())
}

fn collected_pr(title: &str, branch: &str) -> Result<AdapterResult, Box<dyn Error>> {
    let path = format!("/repositories/{REPO}/pullrequests?state=OPEN&pagelen=50");
    let mut fixtures = bitbucket_responses_json("SUCCESSFUL", "SUCCESSFUL", 0);
    let pr = fixtures
        .get_mut(&path)
        .and_then(|list| list.pointer_mut("/values/0"))
        .and_then(Value::as_object_mut)
        .ok_or("fixture PR")?;
    pr.insert("title".to_owned(), json!(title));
    pr.insert(
        "source".to_owned(),
        json!({
            "commit": { "hash": SHORT_SHA },
            "branch": { "name": branch },
        }),
    );
    let config = BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?;
    Ok(digest_bitbucket(
        &config,
        None,
        ts("2026-12-16T11:12:00Z")?,
        &StubBktTransport(fixtures),
    )?)
}

fn outstanding_alerts(state: &MachineState) -> impl Iterator<Item = &DecisionRecord> {
    state
        .decisions()
        .iter()
        .filter(|decision| decision.kind().as_str() == "finished_without_pr")
}

#[test]
fn completed_linear_ticket_uses_collected_title_and_branch_without_matching_a_longer_key()
-> TestResult {
    for (title, branch, expected_alert) in [
        ("Implement example (ACME-42)", "feature/unrelated", false),
        ("Implement example", "feature/acme-42-workflow", false),
        (
            "Implement example (ACME-421)",
            "feature/acme-421-workflow",
            true,
        ),
    ] {
        let forge = collected_pr(title, branch)?;
        assert!(forge.partial_errors().is_empty());
        assert_eq!(
            forge
                .pull_requests()
                .first()
                .and_then(agent_supervisor_domain::PullRequest::source_branch)
                .map(NonEmptyText::as_str),
            Some(branch),
        );
        let h = CompletionHarness::new()?;
        h.start_then_stop(&forge)?;
        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            outstanding_alerts(&state).count(),
            usize::from(expected_alert),
            "{title}, {branch}"
        );
    }
    Ok(())
}

#[test]
fn unverified_forge_collection_defers_alert_then_linked_pr_retires_sent_and_awaiting_human()
-> TestResult {
    let h = CompletionHarness::new()?;
    let unrelated = collected_pr("Implement example (ACME-421)", "feature/acme-421-workflow")?;
    h.start_then_stop(&unrelated)?;
    let lock = acquire_lock(&h.store)?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let alert = outstanding_alerts(&state)
        .next()
        .ok_or("missing PR alert")?
        .clone();
    let at = ts("2026-12-16T11:13:00Z")?;
    state.mark_decision_sent(alert.id(), at.clone())?;
    state.await_decision_human(
        alert.id(),
        at.clone(),
        NonEmptyText::parse("Waiting for operator")?,
    )?;
    let sent = DecisionId::parse("previous-completion-alert")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        sent.clone(),
        alert.kind().clone(),
        alert.event_ids().to_vec(),
        NonEmptyText::parse("Existing completion alert")?,
        at.clone(),
    )?)?;
    state.mark_decision_sent(&sent, at.clone())?;
    lock.save_state(&state)?;
    lock.release()?;

    let unavailable = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Bitbucket,
        collected_at: at,
        api_consumption: unrelated.api_consumption().clone(),
        pull_requests: vec![],
        tickets: vec![],
        partial_errors: vec![
            PartialError::new(
                PartialErrorScope::PullRequest {
                    forge: Forge::Bitbucket,
                    repository: RepositoryId::parse(REPO)?,
                    number: PullRequestNumber::new(42)?,
                },
                None,
                NonEmptyText::parse("Pull request unavailable")?,
            )
            .with_pull_request_references(vec![NonEmptyText::parse("feature/acme-42-workflow")?]),
        ],
    })?;
    h.pass(15, Some(&unavailable))?;
    assert_eq!(
        outstanding_alerts(&h.store.load_state()?.ok_or("state during outage")?).count(),
        2
    );

    let linked = collected_pr("Implement example", "feature/acme-42-workflow")?;
    let report = h.pass(16, Some(&linked))?;
    assert!(report.obsoleted_decisions.contains(alert.id()));
    assert!(report.obsoleted_decisions.contains(&sent));
    let state = h.store.load_state()?.ok_or("state after linked PR")?;
    assert_eq!(outstanding_alerts(&state).count(), 0);
    for id in [alert.id(), &sent] {
        assert_eq!(
            state.historical_decision(id).map(DecisionRecord::status),
            Some(DecisionStatus::Obsolete)
        );
    }
    Ok(())
}

#[test]
fn matching_keys_on_another_repository_or_forge_do_not_cover_the_ticket() -> TestResult {
    let source = collected_pr("Implement example (ACME-42)", "feature/acme-42-workflow")?;
    let original = serde_json::to_value(source)?;
    let mut other_repository = original.clone();
    *other_repository
        .pointer_mut("/pull_requests/0/repository")
        .ok_or("repository")? = json!("example/other");
    let mut other_forge = original;
    *other_forge.get_mut("adapter").ok_or("adapter")? = json!("github");
    *other_forge
        .pointer_mut("/pull_requests/0/forge")
        .ok_or("forge")? = json!("github");

    for raw in [other_repository, other_forge] {
        let h = CompletionHarness::new()?;
        h.start_then_stop(&serde_json::from_value(raw)?)?;
        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(outstanding_alerts(&state).count(), 1);
    }
    Ok(())
}

fn plan_linear_fixture(
    h: &CompletionHarness,
    linear: Value,
    forge: AdapterResult,
) -> Result<Reason, Box<dyn Error>> {
    let now = ts("2026-12-16T11:00:00Z")?;
    let linear = StaticAdapter {
        id: AdapterId::Linear,
        result: serde_json::from_value(linear)?,
    };
    let forge = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: forge,
    };
    let report = run_pass_with_planning(
        &h.store,
        now,
        &EmptyHerdr,
        &[&linear, &forge],
        &Quota,
        &h.dispatcher,
        &h.policies,
    )?;
    Ok(report
        .plan
        .ok_or("plan")?
        .items
        .iter()
        .find(|item| item.candidate.work_id == "ACME-42")
        .ok_or("ticket")?
        .reason)
}

#[test]
fn an_open_prerequisite_requires_proof_of_a_merge() -> TestResult {
    let linked = collected_pr("Implement example (ACME-17)", "feature/acme-17-workflow")?;
    let mut linear = serde_json::to_value(linear_snapshot(0, ts("2026-12-16T11:00:00Z")?)?)?;
    *linear
        .pointer_mut("/tickets/0/scheduling/dependencies")
        .ok_or("dependencies")? = json!([
        {"key":"ACME-17","resolution":"open","forge_lookup":true}
    ]);
    for (state, expected) in [
        ("open", Reason::WaitDependency),
        ("closed", Reason::WaitDependency),
        ("merged", Reason::Selected),
    ] {
        let h = CompletionHarness::new()?;
        let mut forge = serde_json::to_value(&linked)?;
        *forge
            .pointer_mut("/pull_requests/0/state")
            .ok_or("PR state")? = json!(state);
        assert_eq!(
            plan_linear_fixture(&h, linear.clone(), serde_json::from_value(forge)?)?,
            expected,
            "{state}"
        );
    }
    Ok(())
}

struct GithubMergedTransport {
    merged_base: &'static str,
    calls: std::cell::Cell<usize>,
}

impl agent_supervisor_collect::github::GraphqlTransport for &GithubMergedTransport {
    fn execute(
        &self,
        request: &agent_supervisor_collect::github::GraphqlRequest,
    ) -> Result<
        agent_supervisor_collect::github::RawGraphqlResponse,
        agent_supervisor_collect::github::DigestError,
    > {
        self.calls.set(self.calls.get() + 1);
        let body = if request.query.contains("states: [MERGED]") {
            json!({
                "data": {
                    "rateLimit": {"cost": 1, "remaining": 4990, "limit": 5000, "resetAt": "2026-12-16T12:00:00Z"},
                    "r0": {
                        "nameWithOwner": REPO,
                        "defaultBranchRef": {"name": "main"},
                        "pullRequests": {
                            "pageInfo": {"hasNextPage": false, "endCursor": null},
                            "nodes": [{
                                "number": 17,
                                "title": "Implement prerequisite (ACME-17)",
                                "state": "MERGED",
                                "isDraft": false,
                                "headRefOid": FULL_SHA,
                                "headRefName": "acme-17-prereq",
                                "baseRefName": self.merged_base,
                                "updatedAt": "2026-12-16T10:30:00Z",
                                "author": {"login": "work-bot"}
                            }]
                        }
                    }
                }
            })
        } else {
            json!({
                "data": {
                    "rateLimit": {"cost": 1, "remaining": 4991, "limit": 5000, "resetAt": "2026-12-16T12:00:00Z"},
                    "r0": {
                        "nameWithOwner": REPO,
                        "pullRequests": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": []}
                    }
                }
            })
        };
        Ok(agent_supervisor_collect::github::RawGraphqlResponse {
            status_code: 200,
            body: body.to_string(),
        })
    }
}

#[test]
fn linear_prerequisite_targeting_github_unblocks_when_merged_into_default_branch() -> TestResult {
    use agent_supervisor_collect::github::{DigestConfig, GithubRepo};
    use agent_supervisor_runtime::run::GithubAdapterSource;
    use std::cell::Cell;

    let now = ts("2026-12-16T11:00:00Z")?;
    let mut linear_json = serde_json::to_value(linear_snapshot(0, now.clone())?)?;
    *linear_json
        .pointer_mut("/tickets/0/scheduling/dependencies")
        .ok_or("dependencies")? = json!([
        {"key": "ACME-17", "resolution": "open", "forge_lookup": true}
    ]);
    let linear = StaticAdapter {
        id: AdapterId::Linear,
        result: serde_json::from_value(linear_json)?,
    };

    for (merged_base, expected) in [
        ("feature/other", Reason::WaitDependency),
        ("main", Reason::Selected),
    ] {
        let root = temp_dir(&format!("linear-github-merge-{merged_base}").replace('/', "-"))?;
        let path = write_bitbucket_linear_config(&root, "github")?;
        let sources = load_sources(&path)?;
        let store = StateStore::new(root.join("state"), RunMode::Live);
        let transport = GithubMergedTransport {
            merged_base,
            calls: Cell::new(0),
        };
        let github = GithubAdapterSource::new(
            DigestConfig::new(vec![GithubRepo::parse(REPO)?])?.with_include_issues(false),
            &transport,
        );
        let report = run_pass_with_planning(
            &store,
            now.clone(),
            &EmptyHerdr,
            &[&linear, &github],
            &Quota,
            &DisabledWakeupDispatcher,
            &RunPolicies {
                planning: sources.planning,
                ..RunPolicies::default()
            },
        )?;
        assert_eq!(transport.calls.get(), 2, "{merged_base}");
        let item = report
            .plan
            .ok_or("plan")?
            .items
            .into_iter()
            .find(|item| item.candidate.work_id == "ACME-42")
            .ok_or("ACME-42")?;
        assert_eq!(item.reason, expected, "{merged_base}");
    }
    Ok(())
}

#[test]
fn tracked_attachment_status_is_resolved_without_losing_other_metadata() -> TestResult {
    let mut linear = serde_json::to_value(linear_snapshot(0, ts("2026-12-16T11:00:00Z")?)?)?;
    linear
        .pointer_mut("/tickets/0/scheduling")
        .and_then(Value::as_object_mut)
        .ok_or("metadata")?
        .insert(
            "unresolved_pull_requests".to_owned(),
            json!([PullRequestKey::new(
                Forge::Bitbucket,
                RepositoryId::parse(REPO)?,
                PullRequestNumber::new(42)?
            )]),
        );
    let linked = collected_pr("Implement example", "feature/unrelated")?;
    for (state, expected) in [("open", Reason::LinkedPr), ("merged", Reason::Selected)] {
        let h = CompletionHarness::new()?;
        let mut forge = serde_json::to_value(&linked)?;
        *forge
            .pointer_mut("/pull_requests/0/state")
            .ok_or("PR state")? = json!(state);
        assert_eq!(
            plan_linear_fixture(&h, linear.clone(), serde_json::from_value(forge)?)?,
            expected
        );
    }
    Ok(())
}

#[test]
fn intermittent_forge_reads_do_not_recreate_starts_for_a_draft_pr() -> TestResult {
    let h = CompletionHarness::new()?;
    let draft = collected_pr("Implement example (ACME-42)", "feature/acme-42-workflow")?;
    let mut draft = serde_json::to_value(draft)?;
    *draft
        .pointer_mut("/pull_requests/0/is_draft")
        .ok_or("draft flag")? = json!(true);
    let draft: AdapterResult = serde_json::from_value(draft)?;
    let unavailable = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Bitbucket,
        collected_at: ts("2026-12-16T11:00:00Z")?,
        api_consumption: draft.api_consumption().clone(),
        pull_requests: vec![],
        tickets: vec![],
        partial_errors: vec![PartialError::new(
            PartialErrorScope::Adapter,
            None,
            NonEmptyText::parse("Forge unavailable")?,
        )],
    })?;

    for (minute, source) in [
        (0, &unavailable),
        (10, &draft),
        (20, &unavailable),
        (30, &draft),
    ] {
        h.pass(minute, Some(source))?;
        let state = h.store.load_state()?.ok_or("state")?;
        assert!(
            state
                .decisions()
                .iter()
                .chain(state.history())
                .all(|decision| { decision.kind().as_str() != "issue_start" })
        );
    }
    Ok(())
}

fn dependent_linear_tickets(now: Timestamp) -> Result<Value, Box<dyn Error>> {
    let mut linear_json = serde_json::to_value(linear_snapshot(0, now)?)?;
    let first = linear_json
        .pointer("/tickets/0")
        .ok_or("first ticket")?
        .clone();
    let mut second = first.clone();
    let fields = second.as_object_mut().ok_or("second ticket")?;
    fields.insert("id".to_owned(), json!("linear-43"));
    fields.insert("key".to_owned(), json!("ACME-43"));
    fields.insert("title".to_owned(), json!("Follow-up dependent work"));
    *second
        .pointer_mut("/scheduling/dependencies")
        .ok_or("dependencies")? = json!([
        {"key": "ACME-42", "resolution": "open", "forge_lookup": true}
    ]);
    *linear_json.get_mut("tickets").ok_or("tickets")? = json!([first, second]);
    Ok(linear_json)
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
fn historical_partial_merge_in_adapter_memory_does_not_block_open_ticket_or_resolve_dependency()
-> TestResult {
    let mut h = CompletionHarness::new()?;
    let repo = RepositoryId::parse(REPO)?;
    h.policies
        .planning
        .linear_targets
        .insert("ACME-43".to_owned(), vec![repo.clone()]);

    let mut merged = serde_json::to_value(collected_pr(
        "Partial delivery (ACME-42)",
        "feature/acme-42-part-1",
    )?)?;
    *merged
        .pointer_mut("/pull_requests/0/state")
        .ok_or("PR state")? = json!("merged");
    let mut persisted = MachineState::empty(RunMode::Live, ts("2026-12-16T10:30:00Z")?);
    persisted.upsert_adapter(serde_json::from_value(merged)?);
    let lock = acquire_lock(&h.store)?;
    lock.save_state(&persisted)?;
    lock.release()?;

    let now = ts("2026-12-16T11:30:00Z")?;
    let linear_json = dependent_linear_tickets(now.clone())?;
    let linear = StaticAdapter {
        id: AdapterId::Linear,
        result: serde_json::from_value(linear_json.clone())?,
    };
    let empty_bitbucket = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![repo], false)?,
        StubBktTransport(json!({
            format!("/repositories/{REPO}/pullrequests?state=OPEN&pagelen=50"): {"values": []},
            format!("/repositories/{REPO}/pullrequests?state=MERGED&pagelen=25&q=title%20~%20%22ACME-42%22%20OR%20source.branch.name%20~%20%22ACME-42%22"): {"values": []}
        })),
    );
    let preview = preview_pass(
        &h.store,
        now.clone(),
        &EmptyHerdr,
        &[&linear, &empty_bitbucket],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(plan_reason(&preview, "ACME-42")?, Some(Reason::Selected));
    assert_eq!(
        plan_reason(&preview, "ACME-43")?,
        Some(Reason::WaitDependency)
    );

    let open_forge = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: collected_pr("Remaining delivery (ACME-42)", "feature/acme-42-part-2")?,
    };
    let with_open = preview_pass(
        &h.store,
        now.clone(),
        &EmptyHerdr,
        &[&linear, &open_forge],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(plan_reason(&with_open, "ACME-42")?, Some(Reason::LinkedPr));
    assert_eq!(
        plan_reason(&with_open, "ACME-43")?,
        Some(Reason::WaitDependency)
    );

    let mut terminal_linear = linear_json;
    *terminal_linear
        .pointer_mut("/tickets/0/state")
        .ok_or("state")? = json!("done");
    let terminal_linear = StaticAdapter {
        id: AdapterId::Linear,
        result: serde_json::from_value(terminal_linear)?,
    };
    let with_terminal = preview_pass(
        &h.store,
        now,
        &EmptyHerdr,
        &[&terminal_linear, &empty_bitbucket],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(
        plan_reason(&with_terminal, "ACME-43")?,
        Some(Reason::Selected)
    );
    Ok(())
}

#[test]
fn delivered_revision_blocks_duplicate_execution_across_reload_until_follow_up_update() -> TestResult
{
    let mut h = CompletionHarness::new()?;
    let repo = RepositoryId::parse(REPO)?;
    h.policies
        .planning
        .linear_targets
        .insert("ACME-43".to_owned(), vec![repo.clone()]);
    h.pass(0, None)?;
    assert_eq!(h.pass(2, None)?.sent_decisions.len(), 1);
    let commands = &h.dispatcher.commands;
    commands.completion.set(Some(1));
    commands.seq.set(3);
    "done".clone_into(&mut commands.status.borrow_mut());

    let mut merged = serde_json::to_value(collected_pr(
        "Deliver prerequisite (ACME-42)",
        "feature/acme-42-delivered",
    )?)?;
    *merged
        .pointer_mut("/pull_requests/0/state")
        .ok_or("PR state")? = json!("merged");
    let mut empty = merged.clone();
    *empty.get_mut("pull_requests").ok_or("pull requests")? = json!([]);
    let forge = MergeLookup {
        repository: repo,
        empty: serde_json::from_value(empty)?,
        merged: serde_json::from_value(merged)?,
    };
    h.pass_with_source(12, Some(&forge))?;
    h.pass_with_source(13, Some(&forge))?;

    commands.has_agent.set(false);
    let now = ts("2026-12-16T11:24:00Z")?;
    let mut linear_json = dependent_linear_tickets(now.clone())?;
    let linear_same_revision = StaticAdapter {
        id: AdapterId::Linear,
        result: serde_json::from_value(linear_json.clone())?,
    };
    let same_revision = preview_pass(
        &h.store,
        now,
        &EmptyHerdr,
        &[&linear_same_revision, &forge],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(
        plan_reason(&same_revision, "ACME-42")?,
        Some(Reason::Handled)
    );
    assert_eq!(
        plan_reason(&same_revision, "ACME-43")?,
        Some(Reason::Selected)
    );

    *linear_json
        .pointer_mut("/tickets/0/updated_at")
        .ok_or("updated_at")? = json!("2026-12-16T11:25:00Z");
    let linear_follow_up = StaticAdapter {
        id: AdapterId::Linear,
        result: serde_json::from_value(linear_json)?,
    };
    let follow_up = preview_pass(
        &h.store,
        ts("2026-12-16T11:26:00Z")?,
        &EmptyHerdr,
        &[&linear_follow_up, &forge],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(plan_reason(&follow_up, "ACME-42")?, Some(Reason::Selected));
    assert_eq!(
        plan_reason(&follow_up, "ACME-43")?,
        Some(Reason::WaitDependency)
    );
    Ok(())
}
