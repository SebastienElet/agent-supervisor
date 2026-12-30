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

    fn start_and_finish(&self) -> TestResult {
        self.pass(0, None)?;
        assert_eq!(self.pass(2, None)?.sent_decisions.len(), 1);
        let commands = &self.dispatcher.commands;
        commands.completion.set(Some(1));
        commands.seq.set(3);
        "done".clone_into(&mut commands.status.borrow_mut());
        Ok(())
    }

    fn start_then_stop(&self, forge: &AdapterResult) -> TestResult {
        self.start_and_finish()?;
        self.pass(12, Some(forge))?;
        self.pass(13, Some(forge))?;
        Ok(())
    }
}

fn merge_lookup_fixture(
    repository: RepositoryId,
    title: &str,
    branch: &str,
) -> Result<MergeLookup, Box<dyn Error>> {
    let mut merged = serde_json::to_value(collected_pr(title, branch)?)?;
    *merged
        .pointer_mut("/pull_requests/0/state")
        .ok_or("PR state")? = json!("merged");
    let mut empty = merged.clone();
    *empty.get_mut("pull_requests").ok_or("pull requests")? = json!([]);
    Ok(MergeLookup {
        repository,
        empty: serde_json::from_value(empty)?,
        merged: serde_json::from_value(merged)?,
    })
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
        h.start_and_finish()?;
        let forge = merge_lookup_fixture(
            RepositoryId::parse(REPO)?,
            &format!("Implement example ({key})"),
            &format!("feature/{}", key.to_ascii_lowercase()),
        )?;
        h.pass_with_source(12, Some(&forge))?;
        let report = h.pass_with_source(13, Some(&forge))?;
        let state = h.store.load_state()?.ok_or("state")?;
        assert_eq!(
            outstanding_alerts(&state).count(),
            usize::from(expected_alert),
            "{key}"
        );
        if !expected_alert {
            assert!(report.sent_decisions.is_empty());
            assert_eq!(plan_reason(&report, "ACME-42")?, Some(Reason::Handled));
            h.dispatcher.commands.has_agent.set(false);
            let report = h.pass_with_source(24, Some(&forge))?;
            assert!(report.sent_decisions.is_empty());
            assert_eq!(plan_reason(&report, "ACME-42")?, Some(Reason::Handled));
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
    h.start_and_finish()?;
    let forge = merge_lookup_fixture(
        repo,
        "Deliver prerequisite (ACME-42)",
        "feature/acme-42-delivered",
    )?;
    h.pass_with_source(12, Some(&forge))?;
    h.pass_with_source(13, Some(&forge))?;

    h.dispatcher.commands.has_agent.set(false);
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

struct CleanupStubGithub;

impl agent_supervisor_forge::cleanup::CleanupForgePort for CleanupStubGithub {
    fn authenticated_actor(
        &self,
    ) -> agent_supervisor_forge::Result<agent_supervisor_domain::ActorId> {
        Err("github_unused".to_owned())
    }

    fn list_pull_requests_for_branch(
        &self,
        _: &RepositoryId,
        _: &str,
    ) -> agent_supervisor_forge::Result<
        Vec<agent_supervisor_forge::cleanup::CleanupPullRequestSummary>,
    > {
        Err("github_unused".to_owned())
    }

    fn view_issue(
        &self,
        _: &RepositoryId,
        _: PullRequestNumber,
    ) -> agent_supervisor_forge::Result<agent_supervisor_forge::cleanup::CleanupIssue> {
        Err("github_unused".to_owned())
    }
}

struct CleanupStubGit {
    checkout: std::path::PathBuf,
    branch: String,
    head: agent_supervisor_domain::CommitSha,
}

impl agent_supervisor_process::git::GitRepositoryPort for CleanupStubGit {
    fn origin_url(&self, _: &std::path::Path) -> Result<String, String> {
        Ok(format!("git@bitbucket.org:{REPO}.git"))
    }

    fn worktrees(
        &self,
        _: &std::path::Path,
    ) -> Result<Vec<agent_supervisor_process::git::GitWorktree>, String> {
        Ok(vec![
            agent_supervisor_process::git::GitWorktree {
                path: self
                    .checkout
                    .parent()
                    .unwrap_or(&self.checkout)
                    .to_path_buf(),
                branch: Some("main".to_owned()),
                locked: false,
            },
            agent_supervisor_process::git::GitWorktree {
                path: self.checkout.clone(),
                branch: Some(self.branch.clone()),
                locked: false,
            },
        ])
    }

    fn head(&self, _: &std::path::Path) -> Result<agent_supervisor_domain::CommitSha, String> {
        Ok(self.head.clone())
    }

    fn remote_contains(
        &self,
        _: &std::path::Path,
        _: &agent_supervisor_domain::CommitSha,
    ) -> Result<bool, String> {
        Ok(true)
    }

    fn is_worktree_clean(&self, _: &std::path::Path) -> Result<bool, String> {
        Ok(true)
    }
}

struct CleanupStubHerdr {
    workspaces: std::cell::RefCell<Vec<agent_supervisor_process::herdr::WorkspaceSummary>>,
    closed: std::cell::RefCell<Vec<agent_supervisor_domain::HerdrId>>,
}

impl agent_supervisor_process::herdr::HerdrWorkspacePort for CleanupStubHerdr {
    fn list_workspaces(
        &self,
    ) -> Result<Vec<agent_supervisor_process::herdr::WorkspaceSummary>, String> {
        Ok(self.workspaces.borrow().clone())
    }

    fn close_workspace(&self, workspace: &agent_supervisor_domain::HerdrId) -> Result<(), String> {
        self.closed.borrow_mut().push(workspace.clone());
        self.workspaces
            .borrow_mut()
            .retain(|entry| &entry.id != workspace);
        Ok(())
    }
}

struct BitbucketActorSource {
    inner: MergeLookup,
}

impl AdapterSource for BitbucketActorSource {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Bitbucket
    }

    fn collect(
        &self,
        previous: Option<&ApiConsumption>,
        now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        self.inner.collect(previous, now)
    }

    fn collect_for_pass(
        &self,
        memory: Option<&agent_supervisor_store::store::AdapterMemory>,
        now: Timestamp,
        targets: &std::collections::BTreeMap<RepositoryId, std::collections::BTreeSet<String>>,
    ) -> Result<AdapterResult, RunError> {
        self.inner.collect_for_pass(memory, now, targets)
    }

    fn cleanup_actor(&self) -> Result<Option<agent_supervisor_domain::ActorId>, RunError> {
        Ok(Some(
            agent_supervisor_domain::ActorId::parse("{work-bot}").map_err(RunError::Validation)?,
        ))
    }
}

fn close_acme_42_workspace(h: &CompletionHarness, forge: &BitbucketActorSource) -> TestResult {
    let lock = acquire_lock(&h.store)?;
    let mut state = lock.load_state()?.ok_or("state before cleanup")?;
    let checkout_root = h.store.paths().root().join("repo-root");
    let checkout = checkout_root.join("acme-42-worktree");
    fs::create_dir_all(&checkout)?;
    if let Some(launch) = state
        .planning_mut()
        .session_cleanups
        .get_mut("term-1")
        .and_then(|record| record.launch.as_mut())
    {
        launch.checkout.clone_from(&checkout);
    }
    let linear_v1 = linear_snapshot(0, ts("2026-12-16T11:13:00Z")?)?;
    let linear_source = StaticAdapter {
        id: AdapterId::Linear,
        result: linear_v1.clone(),
    };
    let herdr_snapshot = h.dispatcher.commands.read_snapshot()?;
    let herdr_cleanup = CleanupStubHerdr {
        workspaces: std::cell::RefCell::new(vec![
            agent_supervisor_process::herdr::WorkspaceSummary {
                id: agent_supervisor_domain::HerdrId::parse("w1")?,
                label: Some("ACME-42".to_owned()),
                pane_id: Some(agent_supervisor_domain::HerdrId::parse("pane-1")?),
                agent_name: None,
                terminal_id: Some(agent_supervisor_domain::HerdrId::parse("term-1")?),
                agent_status: agent_supervisor_process::herdr::AgentStatus::Done,
                completion_seq: Some(1),
                worktree: Some(agent_supervisor_process::herdr::WorkspaceWorktree {
                    checkout_path: checkout.clone(),
                    repo_root: Some(checkout_root),
                    is_linked_worktree: true,
                }),
                tab_count: 1,
                pane_count: 1,
            },
        ]),
        closed: std::cell::RefCell::default(),
    };
    let git_cleanup = CleanupStubGit {
        checkout,
        branch: "ACME-42-workflow".to_owned(),
        head: agent_supervisor_domain::CommitSha::parse(FULL_SHA)?,
    };
    let adapters_for_cleanup = vec![linear_v1, forge.inner.merged.clone()];
    let sources_for_cleanup: Vec<&dyn AdapterSource> = vec![&linear_source, forge];
    agent_supervisor_runtime::cleanup::run_with_ports(
        &lock,
        &mut state,
        &agent_supervisor_runtime::cleanup::CleanupInputs {
            policy: &h.policies.planning,
            snapshot: &herdr_snapshot,
            adapters: &adapters_for_cleanup,
            sources: &sources_for_cleanup,
        },
        &agent_supervisor_runtime::cleanup::CleanupPorts {
            github: &CleanupStubGithub,
            herdr: &herdr_cleanup,
            git: &git_cleanup,
        },
    )?;
    lock.release()?;
    Ok(())
}

fn legacy_merged_cleanup(
    checkout: std::path::PathBuf,
    workspace: &str,
    pane: &str,
) -> Result<agent_supervisor_store::cleanup::SessionCleanup, Box<dyn Error>> {
    let mut legacy = agent_supervisor_store::cleanup::SessionCleanup::new(
        "ACME-42".to_owned(),
        Some(agent_supervisor_store::cleanup::WorkspaceLaunch {
            workspace: agent_supervisor_domain::HerdrId::parse(workspace)?,
            root_pane: agent_supervisor_domain::HerdrId::parse(pane)?,
            checkout,
            legacy_agent_name: None,
            repository: RepositoryId::parse(REPO)?,
            forge: Forge::Bitbucket,
            branch: "ACME-42-workflow".to_owned(),
        }),
    );
    legacy.request = Some(agent_supervisor_store::cleanup::CloseRequest {
        reason: "pull_request_merged".to_owned(),
        merged_pull_request: Some(PullRequestKey::new(
            Forge::Bitbucket,
            RepositoryId::parse(REPO)?,
            PullRequestNumber::new(42)?,
        )),
    });
    legacy.closed = true;
    legacy.event(
        &ts("2026-12-16T11:13:00Z")?,
        "closed:pull_request_merged".to_owned(),
    );
    Ok(legacy)
}

#[test]
fn reopened_ticket_after_pull_request_merged_cleanup_reselects_and_links_open_pr_across_reload()
-> TestResult {
    let mut h = CompletionHarness::new()?;
    let repo = RepositoryId::parse(REPO)?;
    h.policies
        .planning
        .linear_targets
        .insert("ACME-43".to_owned(), vec![repo.clone()]);

    h.start_and_finish()?;
    let forge = BitbucketActorSource {
        inner: merge_lookup_fixture(repo, "Deliver prerequisite (ACME-42)", "ACME-42-workflow")?,
    };
    h.pass_with_source(12, Some(&forge))?;
    h.pass_with_source(13, Some(&forge))?;
    close_acme_42_workspace(&h, &forge)?;

    let reloaded_store = StateStore::new(h.store.paths().root().to_path_buf(), RunMode::Live);
    let persisted = reloaded_store.load_state()?.ok_or("reloaded state")?;
    let cleanup = persisted
        .planning()
        .session_cleanups
        .get("term-1")
        .ok_or("closed session cleanup")?;
    assert!(cleanup.closed, "cleanup not closed: {:?}", cleanup.events);
    assert_eq!(
        cleanup.request.as_ref().map(|r| r.reason.as_str()),
        Some("pull_request_merged")
    );
    assert!(cleanup.delivered_event.is_some());

    let day_later = ts("2026-12-17T11:00:00Z")?;
    let mut linear_json = dependent_linear_tickets(day_later.clone())?;
    let linear_same_v1 = StaticAdapter {
        id: AdapterId::Linear,
        result: serde_json::from_value(linear_json.clone())?,
    };
    let same_v1 = preview_pass(
        &reloaded_store,
        day_later.clone(),
        &EmptyHerdr,
        &[&linear_same_v1, &forge],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(plan_reason(&same_v1, "ACME-42")?, Some(Reason::Handled));
    assert_eq!(plan_reason(&same_v1, "ACME-43")?, Some(Reason::Selected));

    *linear_json
        .pointer_mut("/tickets/0/updated_at")
        .ok_or("updated_at")? = json!("2026-12-17T10:00:00Z");
    let linear_v2 = StaticAdapter {
        id: AdapterId::Linear,
        result: serde_json::from_value(linear_json)?,
    };
    let empty_forge = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: forge.inner.empty,
    };
    let reopened_v2 = preview_pass(
        &reloaded_store,
        day_later.clone(),
        &EmptyHerdr,
        &[&linear_v2, &empty_forge],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(
        plan_reason(&reopened_v2, "ACME-42")?,
        Some(Reason::Selected)
    );
    assert_eq!(
        plan_reason(&reopened_v2, "ACME-43")?,
        Some(Reason::WaitDependency)
    );

    let open_v2_pr = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: collected_pr("Follow-up delivery (ACME-42)", "feature/acme-42-v2")?,
    };
    let linked_v2 = preview_pass(
        &reloaded_store,
        day_later.clone(),
        &EmptyHerdr,
        &[&linear_v2, &open_v2_pr],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(plan_reason(&linked_v2, "ACME-42")?, Some(Reason::LinkedPr));

    reset_idle_commands(&h.dispatcher.commands);
    let dispatched_v2 = run_pass_with_planning(
        &reloaded_store,
        day_later,
        &h.dispatcher.commands,
        &[&linear_v2, &empty_forge],
        &Quota,
        &h.dispatcher,
        &h.policies,
    )?;
    assert_eq!(dispatched_v2.sent_decisions.len(), 1);
    Ok(())
}

fn reset_idle_commands(commands: &DispatchFixtureCommands) {
    commands.exists.set(false);
    commands.has_agent.set(false);
    "idle".clone_into(&mut commands.status.borrow_mut());
    commands.seq.set(1);
    commands.completion.set(None);
}

#[test]
fn legacy_pull_request_merged_cleanup_reuses_stored_execution_proof_across_reload() -> TestResult {
    let h = CompletionHarness::new()?;
    let repo = RepositoryId::parse(REPO)?;
    h.start_and_finish()?;
    let forge = merge_lookup_fixture(repo, "Deliver prerequisite (ACME-42)", "ACME-42-workflow")?;
    h.pass_with_source(12, Some(&forge))?;
    h.pass_with_source(13, Some(&forge))?;

    let lock = acquire_lock(&h.store)?;
    let mut state = lock.load_state()?.ok_or("state")?;
    let legacy = legacy_merged_cleanup(
        h.store.paths().root().join("legacy-checkout"),
        "w1",
        "pane-1",
    )?;
    assert!(legacy.delivered_event.is_none());
    state.planning_mut().session_cleanups.clear();
    state
        .planning_mut()
        .session_cleanups
        .insert("term-legacy".to_owned(), legacy);
    state.planning_mut().executions.clear();
    lock.save_state(&state)?;
    lock.release()?;

    let reloaded = StateStore::new(h.store.paths().root().to_path_buf(), RunMode::Live);
    let day_later = ts("2026-12-17T11:00:00Z")?;
    let mut linear_json = serde_json::to_value(linear_snapshot(0, day_later.clone())?)?;
    let linear_v1 = StaticAdapter {
        id: AdapterId::Linear,
        result: serde_json::from_value(linear_json.clone())?,
    };
    let empty_forge = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: forge.empty,
    };
    let same_v1 = preview_pass(
        &reloaded,
        day_later.clone(),
        &EmptyHerdr,
        &[&linear_v1, &empty_forge],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(plan_reason(&same_v1, "ACME-42")?, Some(Reason::Handled));
    assert!(same_v1.created_decisions.is_empty());

    *linear_json
        .pointer_mut("/tickets/0/updated_at")
        .ok_or("updated_at")? = json!("2026-12-17T10:00:00Z");
    let linear_v2 = StaticAdapter {
        id: AdapterId::Linear,
        result: serde_json::from_value(linear_json)?,
    };
    let reopened_v2 = preview_pass(
        &reloaded,
        day_later.clone(),
        &EmptyHerdr,
        &[&linear_v2, &empty_forge],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(
        plan_reason(&reopened_v2, "ACME-42")?,
        Some(Reason::Selected)
    );

    let open_v2_pr = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: collected_pr("Follow-up (ACME-42)", "feature/acme-42-v2")?,
    };
    let linked_v2 = preview_pass(
        &reloaded,
        day_later,
        &EmptyHerdr,
        &[&linear_v2, &open_v2_pr],
        &Quota,
        &h.policies,
    )?;
    assert_eq!(plan_reason(&linked_v2, "ACME-42")?, Some(Reason::LinkedPr));
    Ok(())
}

struct AmbiguitySpyNotifications {
    sent_meta: Rc<std::cell::RefCell<Vec<agent_supervisor_webhook::WebhookDecisionMeta>>>,
}

impl WakeupDispatcher for AmbiguitySpyNotifications {
    fn dispatch_to_target(
        &self,
        _target: &agent_supervisor_runtime::webhook::WebhookRouteTarget,
        batch: &agent_supervisor_runtime::run::WakeupBatch,
    ) -> Result<
        (
            agent_supervisor_runtime::run::WakeupOutcome,
            Option<agent_supervisor_webhook::WebhookDelivery>,
        ),
        RunError,
    > {
        use agent_supervisor_webhook::WebhookBatch as _;
        for meta in batch
            .decision_metadata()
            .map_err(|err| RunError::WakeupDispatch {
                message: err.to_string(),
            })?
        {
            self.sent_meta.borrow_mut().push(meta);
        }
        Ok((agent_supervisor_runtime::run::WakeupOutcome::Sent, None))
    }
}

fn seed_orphaned_legacy_cleanup(store: &StateStore, checkout: std::path::PathBuf) -> TestResult {
    let legacy = legacy_merged_cleanup(checkout, "w-legacy", "pane-legacy")?;
    let mut persisted = MachineState::empty(RunMode::Live, ts("2026-12-16T11:13:00Z")?);
    persisted
        .planning_mut()
        .session_cleanups
        .insert("term-orphan".to_owned(), legacy);
    let lock = acquire_lock(store)?;
    lock.save_state(&persisted)?;
    lock.release()?;
    Ok(())
}

fn count_ambiguity_alerts(store: &StateStore) -> Result<usize, Box<dyn Error>> {
    let state = store.load_state()?.ok_or("persisted state")?;
    Ok(state
        .decisions()
        .iter()
        .filter(|decision| decision.kind().as_str() == "cleanup_revision_ambiguous")
        .count())
}

fn ambiguity_alert_id(
    store: &StateStore,
) -> Result<agent_supervisor_store::store::DecisionId, Box<dyn Error>> {
    let state = store.load_state()?.ok_or("persisted state")?;
    state
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "cleanup_revision_ambiguous")
        .map(|decision| decision.id().clone())
        .ok_or_else(|| "missing cleanup_revision_ambiguous decision".into())
}

struct AmbiguityFixture {
    root: std::path::PathBuf,
    dispatcher: WorkflowDispatcher<DispatchFixtureCommands>,
    policies: RunPolicies,
    sent_meta: Rc<std::cell::RefCell<Vec<agent_supervisor_webhook::WebhookDecisionMeta>>>,
    empty_forge: StaticAdapter,
}

fn ambiguity_fixture(name: &str) -> Result<AmbiguityFixture, Box<dyn Error>> {
    let root = temp_dir(name)?;
    let path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&path)?;
    let mut config = sources.dispatch.ok_or("dispatch config")?;
    config.completion_confirm_secs = NonZeroU32::new(60).ok_or("confirmation period")?;
    let sent_meta = Rc::new(std::cell::RefCell::new(Vec::new()));
    let dispatcher = WorkflowDispatcher {
        config,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(AmbiguitySpyNotifications {
            sent_meta: Rc::clone(&sent_meta),
        }),
    };
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };
    let forge = merge_lookup_fixture(
        RepositoryId::parse(REPO)?,
        "Legacy merge (ACME-42)",
        "ACME-42-workflow",
    )?;
    Ok(AmbiguityFixture {
        root,
        dispatcher,
        policies,
        sent_meta,
        empty_forge: StaticAdapter {
            id: AdapterId::Bitbucket,
            result: forge.empty,
        },
    })
}

fn seed_legacy_cleanup_event(
    root: &std::path::Path,
    name: &str,
    outcome: Option<(&str, &str)>,
) -> Result<StateStore, Box<dyn Error>> {
    let store = StateStore::new(root.join(name), RunMode::Live);
    let mut legacy = legacy_merged_cleanup(
        root.join(format!("checkout-{name}")),
        &format!("w-{name}"),
        &format!("pane-{name}"),
    )?;
    legacy.events.clear();
    if let Some((at, label)) = outcome {
        legacy.event(&ts(at)?, label.to_owned());
    }
    let mut persisted = MachineState::empty(RunMode::Live, ts("2026-12-28T14:12:36Z")?);
    persisted
        .planning_mut()
        .session_cleanups
        .insert("term-orphan".to_owned(), legacy);
    let lock = acquire_lock(&store)?;
    lock.save_state(&persisted)?;
    lock.release()?;
    Ok(store)
}

fn linear_ticket_at(now: Timestamp, updated_at: &str) -> Result<StaticAdapter, Box<dyn Error>> {
    let mut linear_json = serde_json::to_value(linear_snapshot(0, now)?)?;
    *linear_json
        .pointer_mut("/tickets/0/updated_at")
        .ok_or("updated_at")? = json!(updated_at);
    Ok(StaticAdapter {
        id: AdapterId::Linear,
        result: serde_json::from_value(linear_json)?,
    })
}

#[test]
fn legacy_pull_request_merged_cleanup_without_proof_surfaces_ambiguity_once_and_clears_on_open_pr()
-> TestResult {
    let f = ambiguity_fixture("legacy-cleanup-ambiguous")?;
    let store = StateStore::new(f.root.join("state"), RunMode::Live);
    seed_orphaned_legacy_cleanup(&store, f.root.join("legacy-checkout"))?;

    let reloaded = StateStore::new(f.root.join("state"), RunMode::Live);
    let day_later = ts("2026-12-17T11:00:00Z")?;
    let linear_v1 = linear_ticket_at(day_later.clone(), "2026-12-16T10:00:00Z")?;
    let first = run_pass_with_planning(
        &reloaded,
        day_later.clone(),
        &EmptyHerdr,
        &[&linear_v1, &f.empty_forge],
        &Quota,
        &f.dispatcher,
        &f.policies,
    )?;
    assert_eq!(plan_reason(&first, "ACME-42")?, Some(Reason::Handled));
    {
        let sent = f.sent_meta.borrow();
        assert_eq!(sent.len(), 1);
        let first_meta = sent.first().ok_or("sent meta")?;
        assert_eq!(first_meta.kind, "cleanup_revision_ambiguous");
        assert_eq!(first_meta.work_id.as_deref(), Some("ACME-42"));
        let expected_cmd = format!(
            "agent-supervisor events resolve-cleanup-ambiguity --decision {} --resolution <rerun|delivered>",
            first_meta.id
        );
        assert!(
            first_meta
                .question
                .as_deref()
                .is_some_and(|question| question.contains(&expected_cmd)),
            "wakeup question missing resolution command: {:?}",
            first_meta.question
        );
    }
    assert!(f.dispatcher.commands.calls.borrow().is_empty());

    let linear_at_closure = linear_ticket_at(day_later, "2026-12-16T11:13:00.000Z")?;
    let second = run_pass_with_planning(
        &reloaded,
        ts("2026-12-17T12:00:00Z")?,
        &EmptyHerdr,
        &[&linear_at_closure, &f.empty_forge],
        &Quota,
        &f.dispatcher,
        &f.policies,
    )?;
    assert_eq!(plan_reason(&second, "ACME-42")?, Some(Reason::Blocked));
    assert_eq!(f.sent_meta.borrow().len(), 1);
    assert_eq!(count_ambiguity_alerts(&reloaded)?, 1);

    let open_pr = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: collected_pr("Follow-up (ACME-42)", "feature/acme-42-v3")?,
    };
    let third = run_pass_with_planning(
        &reloaded,
        ts("2026-12-17T12:15:00Z")?,
        &EmptyHerdr,
        &[&linear_at_closure, &open_pr],
        &Quota,
        &f.dispatcher,
        &f.policies,
    )?;
    assert_eq!(plan_reason(&third, "ACME-42")?, Some(Reason::LinkedPr));
    assert_eq!(count_ambiguity_alerts(&reloaded)?, 0);
    Ok(())
}

#[test]
fn legacy_closed_cleanup_selects_ticket_updated_after_closure_and_keeps_older_ambiguous()
-> TestResult {
    let f = ambiguity_fixture("legacy-cleanup-timestamp-cutoff")?;
    let now = ts("2026-12-30T10:00:00Z")?;
    let linear_after = linear_ticket_at(now.clone(), "2026-12-29T18:30:41Z")?;
    let linear_before = linear_ticket_at(now.clone(), "2026-12-27T14:12:36Z")?;

    let store_newer = seed_legacy_cleanup_event(
        &f.root,
        "state-newer",
        Some(("2026-12-28T14:12:36Z", "closed:pull_request_merged")),
    )?;
    let preview_after = preview_pass(
        &store_newer,
        now.clone(),
        &EmptyHerdr,
        &[&linear_after, &f.empty_forge],
        &Quota,
        &f.policies,
    )?;
    assert_eq!(
        plan_reason(&preview_after, "ACME-42")?,
        Some(Reason::Selected)
    );
    assert!(
        !preview_after
            .created_decisions
            .iter()
            .any(|id| id.as_str().starts_with("cleanup-revision-ambiguous-"))
    );

    let store_unknown = seed_legacy_cleanup_event(
        &f.root,
        "state-unknown",
        Some(("2026-12-28T14:12:36Z", "skipped:work_not_published")),
    )?;
    let pass_unknown = run_pass_with_planning(
        &store_unknown,
        now.clone(),
        &EmptyHerdr,
        &[&linear_after, &f.empty_forge],
        &Quota,
        &f.dispatcher,
        &f.policies,
    )?;
    assert_ne!(
        plan_reason(&pass_unknown, "ACME-42")?,
        Some(Reason::Selected)
    );
    assert_eq!(count_ambiguity_alerts(&store_unknown)?, 1);

    let store_older = seed_legacy_cleanup_event(
        &f.root,
        "state-older",
        Some(("2026-12-28T14:12:36Z", "closed:pull_request_merged")),
    )?;
    let pass_before = run_pass_with_planning(
        &store_older,
        now,
        &EmptyHerdr,
        &[&linear_before, &f.empty_forge],
        &Quota,
        &f.dispatcher,
        &f.policies,
    )?;
    assert_ne!(
        plan_reason(&pass_before, "ACME-42")?,
        Some(Reason::Selected)
    );
    assert_eq!(count_ambiguity_alerts(&store_older)?, 1);
    assert_eq!(f.sent_meta.borrow().len(), 2);

    let auto_unblocked = run_pass_with_planning(
        &store_older,
        ts("2026-12-30T10:30:00Z")?,
        &EmptyHerdr,
        &[&linear_after, &f.empty_forge],
        &Quota,
        &f.dispatcher,
        &f.policies,
    )?;
    assert_eq!(
        plan_reason(&auto_unblocked, "ACME-42")?,
        Some(Reason::Selected)
    );
    assert_eq!(count_ambiguity_alerts(&store_older)?, 0);
    Ok(())
}

#[test]
fn legacy_cleanup_ambiguity_operator_resolution_supports_rerun_and_delivered() -> TestResult {
    use agent_supervisor_store::cleanup::CleanupRevisionResolutionKind;

    let f = ambiguity_fixture("legacy-cleanup-operator-resolution")?;
    let now = ts("2026-12-17T11:00:00Z")?;
    let linear_v1 = linear_ticket_at(now.clone(), "2026-12-16T10:00:00Z")?;

    let resolve_in_store = |store: &StateStore,
                            resolution: CleanupRevisionResolutionKind|
     -> TestResult {
        let id = ambiguity_alert_id(store)?;
        let lock = acquire_lock(store)?;
        let mut state = lock.load_state()?.ok_or("state")?;
        state.resolve_cleanup_revision_ambiguity(&id, resolution, ts("2026-12-17T11:05:00Z")?)?;
        lock.save_state(&state)?;
        lock.release()?;
        Ok(())
    };

    let store_rerun = StateStore::new(f.root.join("state-rerun"), RunMode::Live);
    seed_orphaned_legacy_cleanup(&store_rerun, f.root.join("checkout-rerun"))?;
    let _ = run_pass_with_planning(
        &store_rerun,
        now.clone(),
        &EmptyHerdr,
        &[&linear_v1, &f.empty_forge],
        &Quota,
        &f.dispatcher,
        &f.policies,
    )?;
    resolve_in_store(&store_rerun, CleanupRevisionResolutionKind::Rerun)?;
    let after_rerun = preview_pass(
        &store_rerun,
        ts("2026-12-17T11:10:00Z")?,
        &EmptyHerdr,
        &[&linear_v1, &f.empty_forge],
        &Quota,
        &f.policies,
    )?;
    assert_eq!(
        plan_reason(&after_rerun, "ACME-42")?,
        Some(Reason::Selected)
    );
    assert_eq!(count_ambiguity_alerts(&store_rerun)?, 0);

    let store_delivered = StateStore::new(f.root.join("state-delivered"), RunMode::Live);
    seed_orphaned_legacy_cleanup(&store_delivered, f.root.join("checkout-delivered"))?;
    let _ = run_pass_with_planning(
        &store_delivered,
        now.clone(),
        &EmptyHerdr,
        &[&linear_v1, &f.empty_forge],
        &Quota,
        &f.dispatcher,
        &f.policies,
    )?;
    resolve_in_store(&store_delivered, CleanupRevisionResolutionKind::Delivered)?;
    let after_delivered_same = preview_pass(
        &store_delivered,
        ts("2026-12-17T11:10:00Z")?,
        &EmptyHerdr,
        &[&linear_v1, &f.empty_forge],
        &Quota,
        &f.policies,
    )?;
    assert_eq!(
        plan_reason(&after_delivered_same, "ACME-42")?,
        Some(Reason::Handled)
    );
    assert_eq!(count_ambiguity_alerts(&store_delivered)?, 0);

    let linear_v2 = linear_ticket_at(now, "2026-12-16T10:30:00Z")?;
    let after_delivered_new_rev = preview_pass(
        &store_delivered,
        ts("2026-12-17T11:15:00Z")?,
        &EmptyHerdr,
        &[&linear_v2, &f.empty_forge],
        &Quota,
        &f.policies,
    )?;
    assert_eq!(
        plan_reason(&after_delivered_new_rev, "ACME-42")?,
        Some(Reason::Selected)
    );
    Ok(())
}
