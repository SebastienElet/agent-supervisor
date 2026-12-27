use std::{cell::RefCell, rc::Rc};

use agent_supervisor_domain::{PullRequestState, TicketKey};

use super::*;

struct CountingBktTransport {
    responses: RefCell<Value>,
    calls: Rc<Cell<usize>>,
}

impl BktTransport for CountingBktTransport {
    fn get(
        &self,
        path: &str,
    ) -> Result<String, agent_supervisor_collect::bitbucket::BitbucketError> {
        self.calls.set(self.calls.get() + 1);
        self.responses
            .borrow()
            .get(path)
            .map(ToString::to_string)
            .ok_or_else(|| {
                agent_supervisor_collect::bitbucket::BitbucketError::Transport(format!(
                    "unexpected bkt path {path}"
                ))
            })
    }
}

struct IssueSpec<'a> {
    id: &'a str,
    identifier: &'a str,
    title: &'a str,
    state_type: &'a str,
    state_name: &'a str,
    updated_at: &'a str,
    attachments: Value,
    relations: Value,
}

fn linear_issue_node(spec: &IssueSpec<'_>) -> Value {
    json!({
        "id": spec.id,
        "identifier": spec.identifier,
        "title": spec.title,
        "updatedAt": spec.updated_at,
        "createdAt": "2026-12-16T10:00:00Z",
        "priority": 1,
        "creator": { "id": "linear-user-1" },
        "assignee": { "id": "linear-user-1" },
        "state": { "type": spec.state_type, "name": spec.state_name },
        "labels": { "nodes": [{ "name": "coord:supervisor" }], "pageInfo": { "hasNextPage": false } },
        "attachments": { "nodes": spec.attachments, "pageInfo": { "hasNextPage": false } },
        "inverseRelations": { "nodes": spec.relations, "pageInfo": { "hasNextPage": false } },
        "comments": { "nodes": [], "pageInfo": { "hasNextPage": false } }
    })
}

fn linear_source(
    nodes: &Value,
) -> Result<LinearAdapterSource<CountingLinearTransport>, Box<dyn Error>> {
    let body = json!({
        "data": {
            "issues": {
                "pageInfo": { "hasNextPage": false },
                "nodes": nodes
            }
        }
    })
    .to_string();
    Ok(LinearAdapterSource::new(
        LinearConfig::discovery(vec!["ACME".to_owned()], "linear-user-1".to_owned())?,
        CountingLinearTransport {
            body,
            calls: Rc::new(Cell::new(0)),
        },
    ))
}

fn two_ticket_linear_source() -> Result<LinearAdapterSource<CountingLinearTransport>, Box<dyn Error>>
{
    linear_source(&json!([
        linear_issue_node(&IssueSpec {
            id: "lin-42",
            identifier: "ACME-42",
            title: "Already has open PR",
            state_type: "started",
            state_name: "In Progress",
            updated_at: "2026-12-16T10:50:00Z",
            attachments: json!([]),
            relations: json!([]),
        }),
        linear_issue_node(&IssueSpec {
            id: "lin-43",
            identifier: "ACME-43",
            title: "Eligible ticket without PR",
            state_type: "unstarted",
            state_name: "Todo",
            updated_at: "2026-12-16T10:55:00Z",
            attachments: json!([]),
            relations: json!([{
                "type": "blocks",
                "issue": {
                    "id": "lin-41",
                    "identifier": "ACME-41",
                    "state": { "type": "started" },
                    "attachments": { "nodes": [], "pageInfo": { "hasNextPage": false } }
                }
            }]),
        }),
    ]))
}

fn single_ticket_linear_source(
    spec: &IssueSpec<'_>,
) -> Result<LinearAdapterSource<CountingLinearTransport>, Box<dyn Error>> {
    linear_source(&json!([linear_issue_node(spec)]))
}

fn bitbucket_snapshot_with_open_and_merged(
    open_prs: &Value,
    open_details: &[(u64, &str, &str)],
    include_merged_41: bool,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(
        format!("/repositories/{REPO}/pullrequests?state=OPEN&pagelen=50"),
        json!({ "values": open_prs }),
    );
    for (number, short_sha, full_sha) in open_details {
        map.insert(
            format!("/repositories/{REPO}/commit/{short_sha}"),
            json!({ "hash": full_sha }),
        );
        map.insert(
            format!("/repositories/{REPO}/commit/{full_sha}/statuses?pagelen=100"),
            json!({
                "values": [{
                    "key": "tests:unit",
                    "state": "SUCCESSFUL",
                    "name": "Unit tests",
                    "updated_on": "2026-12-16T10:58:00Z"
                }]
            }),
        );
        map.insert(
            format!("/repositories/{REPO}/pipelines?target.commit.hash={full_sha}&pagelen=100"),
            json!({ "values": [] }),
        );
        map.insert(
            format!("/repositories/{REPO}/pullrequests/{number}/comments?pagelen=100"),
            json!({ "values": [] }),
        );
        map.insert(
            format!("/repositories/{REPO}/pullrequests/{number}/tasks?pagelen=100"),
            json!({ "values": [] }),
        );
    }
    if include_merged_41 {
        let merged_query = "/repositories/acme-corp/service/pullrequests?state=MERGED&pagelen=25&q=title%20%7E%20%22ACME-41%22%20OR%20title%20%7E%20%22acme-41%22%20OR%20source.branch.name%20%7E%20%22ACME-41%22%20OR%20source.branch.name%20%7E%20%22acme-41%22";
        map.insert(
            merged_query.to_owned(),
            json!({
                "values": [{
                    "id": 41,
                    "title": "Prerequisite ACME-41",
                    "state": "MERGED",
                    "draft": false,
                    "updated_on": "2026-12-16T09:00:00Z",
                    "author": { "uuid": "{work-bot}" },
                    "source": {
                        "commit": { "hash": SHORT_SHA },
                        "branch": { "name": "feature/acme-41" }
                    },
                    "reviewers": [],
                    "participants": []
                }]
            }),
        );
        map.insert(
            format!("/repositories/{REPO}/commit/{SHORT_SHA}"),
            json!({ "hash": FULL_SHA }),
        );
    }
    Value::Object(map)
}

fn open_pr_json(
    number: u64,
    title: &str,
    branch: &str,
    short_sha: &str,
    updated_on: &str,
) -> Value {
    json!({
        "id": number,
        "title": title,
        "state": "OPEN",
        "draft": false,
        "updated_on": updated_on,
        "author": { "uuid": "{work-bot}" },
        "source": {
            "commit": { "hash": short_sha },
            "branch": { "name": branch }
        },
        "reviewers": [],
        "participants": []
    })
}

fn bkt_source(
    responses: Value,
    calls: &Rc<Cell<usize>>,
) -> Result<BitbucketAdapterSource<CountingBktTransport>, Box<dyn Error>> {
    Ok(BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?,
        CountingBktTransport {
            responses: RefCell::new(responses),
            calls: Rc::clone(calls),
        },
    ))
}

fn write_two_ticket_config(root: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let path = write_bitbucket_linear_config(root, "bitbucket")?;
    let content = fs::read_to_string(&path)?.replace(
        "\"ACME-42\" = [\"acme-corp/service\"]",
        "\"ACME-42\" = [\"acme-corp/service\"]\n\"ACME-43\" = [\"acme-corp/service\"]\n\"ACME-41\" = [\"acme-corp/service\"]",
    );
    fs::write(&path, content)?;
    Ok(path)
}

fn ticket_reason(
    plan: &agent_supervisor_runtime::plan::Plan,
    work_id: &str,
) -> Result<Reason, Box<dyn Error>> {
    plan.items
        .iter()
        .find(|item| item.candidate.work_id == work_id)
        .map(|item| item.reason)
        .ok_or_else(|| format!("missing plan item for {work_id}").into())
}

fn observed_bitbucket(store: &StateStore) -> Result<AdapterResult, Box<dyn Error>> {
    agent_supervisor_runtime::observations::Observations::load(store.paths())?
        .adapters
        .into_iter()
        .find(|adapter| adapter.adapter() == AdapterId::Bitbucket)
        .ok_or_else(|| "missing Bitbucket observation".into())
}

fn has_pr(adapter: &AdapterResult, number: u64, state: PullRequestState) -> bool {
    adapter
        .pull_requests()
        .iter()
        .any(|pr| pr.number().get() == number && pr.state() == state)
}

fn assert_retained_open_and_merged(store: &StateStore) -> TestResult {
    let state = store.load_state()?.ok_or("state")?;
    let rebuilt = state
        .adapter_memory(AdapterId::Bitbucket)
        .ok_or("bitbucket memory")?
        .polling_result(AdapterId::Bitbucket)?;
    assert!(has_pr(&rebuilt, 42, PullRequestState::Open));
    assert!(has_pr(&rebuilt, 41, PullRequestState::Merged));
    Ok(())
}

fn assert_only_acme_43_prompted(commands: &DispatchFixtureCommands) {
    let prompts: Vec<_> = commands
        .calls
        .borrow()
        .iter()
        .filter(|(p, a)| p == "herdr" && a.get(1).is_some_and(|sub| sub == "prompt"))
        .cloned()
        .collect();
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts
            .iter()
            .all(|(_, args)| args.iter().any(|arg| arg.contains("ACME-43")))
    );
}

fn assert_refreshed_snapshot_replaces_old_open_pr(
    store: &StateStore,
    dispatcher: &WorkflowDispatcher<DispatchFixtureCommands>,
    linear: &LinearAdapterSource<CountingLinearTransport>,
    policies: &RunPolicies,
    bkt_calls: &Rc<Cell<usize>>,
    calls_before_refresh: usize,
) -> TestResult {
    let new_short_sha = "b2c3d4e5f601";
    let new_full_sha = "b2c3d4e5f60123456789abcdef0123456789abcd";
    let refreshed = bitbucket_snapshot_with_open_and_merged(
        &json!([open_pr_json(
            45,
            "Fresh PR for ACME-45",
            "feature/acme-45",
            new_short_sha,
            "2026-12-16T11:09:00Z"
        )]),
        &[(45, new_short_sha, new_full_sha)],
        true,
    );
    let bkt = bkt_source(refreshed, bkt_calls)?;
    run_pass_with_planning(
        store,
        ts("2026-12-16T11:10:00Z")?,
        &dispatcher.commands,
        &[&bkt, linear],
        &Quota,
        dispatcher,
        policies,
    )?;
    let calls_after_refresh = bkt_calls.get();
    assert!(calls_after_refresh > calls_before_refresh);

    let state = store.load_state()?.ok_or("state after refresh")?;
    let mem = state
        .adapter_memory(AdapterId::Bitbucket)
        .ok_or("bitbucket memory after refresh")?;
    let rebuilt = mem.polling_result(AdapterId::Bitbucket)?;
    let open_numbers: Vec<_> = rebuilt
        .pull_requests()
        .iter()
        .filter(|pr| pr.state() == PullRequestState::Open)
        .map(|pr| pr.number().get())
        .collect();
    assert_eq!(open_numbers, vec![45]);
    let bb4 = observed_bitbucket(store)?;
    assert!(has_pr(&bb4, 45, PullRequestState::Open));
    assert!(bb4.pull_requests().iter().all(|pr| pr.number().get() != 42));

    let bb5 = bkt.collect_for_pass(
        Some(mem),
        ts("2026-12-16T11:12:00Z")?,
        &std::collections::BTreeMap::new(),
    )?;
    assert_eq!(bkt_calls.get(), calls_after_refresh);
    assert!(has_pr(&bb5, 45, PullRequestState::Open));
    assert!(bb5.pull_requests().iter().all(|pr| pr.number().get() != 42));
    Ok(())
}

#[test]
fn skipped_bitbucket_pass_retains_open_and_merged_prs_avoids_degraded_and_refreshes_on_next_full_poll()
-> TestResult {
    let root = temp_dir("bb-poll-retention")?;
    let sources = load_sources(&write_two_ticket_config(&root)?)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: sources.dispatch.clone().ok_or("dispatch config")?,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher
        .commands
        .branch
        .replace("ACME-43-workflow".to_owned());
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };
    let linear = two_ticket_linear_source()?;
    let bkt_calls = Rc::new(Cell::new(0));
    let bkt = bkt_source(
        bitbucket_snapshot_with_open_and_merged(
            &json!([open_pr_json(
                42,
                "Implement ACME-42",
                "feature/acme-42",
                SHORT_SHA,
                "2026-12-16T10:59:00Z"
            )]),
            &[(42, SHORT_SHA, FULL_SHA)],
            true,
        ),
        &bkt_calls,
    )?;

    let pass1 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &dispatcher.commands,
        &[&bkt, &linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let calls_after_full = bkt_calls.get();
    assert!(calls_after_full > 0);
    assert_eq!(
        ticket_reason(pass1.plan.as_ref().ok_or("pass1 plan")?, "ACME-42")?,
        Reason::LinkedPr
    );
    assert_eq!(
        ticket_reason(pass1.plan.as_ref().ok_or("pass1 plan")?, "ACME-43")?,
        Reason::Selected
    );
    assert_retained_open_and_merged(&store)?;

    let pass2 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:02:00Z")?,
        &dispatcher.commands,
        &[&bkt, &linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(bkt_calls.get(), calls_after_full);
    let bb2 = observed_bitbucket(&store)?;
    assert!(has_pr(&bb2, 42, PullRequestState::Open));
    assert!(has_pr(&bb2, 41, PullRequestState::Merged));
    let pass2_plan = pass2.plan.as_ref().ok_or("pass2 plan")?;
    assert_eq!(ticket_reason(pass2_plan, "ACME-42")?, Reason::LinkedPr);
    assert_eq!(ticket_reason(pass2_plan, "ACME-43")?, Reason::Selected);
    assert_eq!(pass2.sent_decisions.len(), 1);
    assert_only_acme_43_prompted(&dispatcher.commands);

    let pass3 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:04:00Z")?,
        &dispatcher.commands,
        &[&bkt, &linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(bkt_calls.get(), calls_after_full);
    assert!(has_pr(
        &observed_bitbucket(&store)?,
        42,
        PullRequestState::Open
    ));
    assert!(pass3.sent_decisions.is_empty());
    let pass3_plan = pass3.plan.as_ref().ok_or("pass3 plan")?;
    assert_eq!(ticket_reason(pass3_plan, "ACME-42")?, Reason::LinkedPr);
    assert_eq!(ticket_reason(pass3_plan, "ACME-43")?, Reason::ActiveSession);

    assert_refreshed_snapshot_replaces_old_open_pr(
        &store,
        &dispatcher,
        &linear,
        &policies,
        &bkt_calls,
        calls_after_full,
    )?;

    let _ = TicketKey::parse("ACME-42")?;
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn assert_changed_and_closed_full_polls(
    store: &StateStore,
    dispatcher: &WorkflowDispatcher<DispatchFixtureCommands>,
    linear: &LinearAdapterSource<CountingLinearTransport>,
    policies: &RunPolicies,
    bkt_calls: &Rc<Cell<usize>>,
) -> TestResult {
    let updated_short = "c3d4e5f60123";
    let updated_full = "c3d4e5f60123456789abcdef0123456789abcdef";
    let bkt_changed = bkt_source(
        bitbucket_snapshot_with_open_and_merged(
            &json!([open_pr_json(
                42,
                "Updated ACME-42",
                "feature/acme-42-v2",
                updated_short,
                "2026-12-16T11:09:00Z"
            )]),
            &[(42, updated_short, updated_full)],
            false,
        ),
        bkt_calls,
    )?;
    run_pass_with_planning(
        store,
        ts("2026-12-16T11:10:00Z")?,
        &dispatcher.commands,
        &[&bkt_changed, linear],
        &Quota,
        dispatcher,
        policies,
    )?;
    let state_changed = store.load_state()?.ok_or("state after changed full poll")?;
    let open_after_change = &state_changed
        .adapter_memory(AdapterId::Bitbucket)
        .ok_or("bb mem")?
        .open_pull_requests;
    assert_eq!(
        open_after_change.first().map(|pr| pr.head_sha().as_str()),
        Some(updated_full)
    );
    assert_eq!(
        open_after_change.first().map(|pr| pr.title().as_str()),
        Some("Updated ACME-42")
    );

    let bkt_empty = bkt_source(
        bitbucket_snapshot_with_open_and_merged(&json!([]), &[], false),
        bkt_calls,
    )?;
    run_pass_with_planning(
        store,
        ts("2026-12-16T11:20:00Z")?,
        &dispatcher.commands,
        &[&bkt_empty, linear],
        &Quota,
        dispatcher,
        policies,
    )?;
    let state_closed = store.load_state()?.ok_or("state after closed full poll")?;
    assert!(
        state_closed
            .adapter_memory(AdapterId::Bitbucket)
            .ok_or("bb mem closed")?
            .open_pull_requests
            .is_empty()
    );
    Ok(())
}

#[test]
fn retained_open_pr_blocks_duplicate_launch_on_ticket_update_and_replaces_changed_or_merged_pr()
-> TestResult {
    let root = temp_dir("bb-poll-update-no-dup")?;
    let sources = load_sources(&write_two_ticket_config(&root)?)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: sources.dispatch.clone().ok_or("dispatch config")?,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };
    let bkt_calls = Rc::new(Cell::new(0));
    let bkt_initial = bkt_source(
        bitbucket_snapshot_with_open_and_merged(
            &json!([open_pr_json(
                42,
                "Implement ACME-42",
                "feature/acme-42",
                SHORT_SHA,
                "2026-12-16T10:59:00Z"
            )]),
            &[(42, SHORT_SHA, FULL_SHA)],
            false,
        ),
        &bkt_calls,
    )?;
    let linear1 = single_ticket_linear_source(&IssueSpec {
        id: "lin-42",
        identifier: "ACME-42",
        title: "Already has open PR",
        state_type: "started",
        state_name: "In Progress",
        updated_at: "2026-12-16T10:50:00Z",
        attachments: json!([]),
        relations: json!([]),
    })?;
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &dispatcher.commands,
        &[&bkt_initial, &linear1],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let calls_after_initial = bkt_calls.get();

    let linear2 = single_ticket_linear_source(&IssueSpec {
        id: "lin-42",
        identifier: "ACME-42",
        title: "Already has open PR",
        state_type: "started",
        state_name: "In Progress",
        updated_at: "2026-12-16T11:01:30Z",
        attachments: json!([]),
        relations: json!([]),
    })?;
    let skipped = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:02:00Z")?,
        &dispatcher.commands,
        &[&bkt_initial, &linear2],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(bkt_calls.get(), calls_after_initial);
    assert!(skipped.sent_decisions.is_empty());
    assert!(dispatcher.commands.calls.borrow().is_empty());
    assert_eq!(
        ticket_reason(skipped.plan.as_ref().ok_or("skipped plan")?, "ACME-42")?,
        Reason::LinkedPr
    );

    assert_changed_and_closed_full_polls(&store, &dispatcher, &linear2, &policies, &bkt_calls)?;

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn poll_interval_skip_preserves_real_bitbucket_errors() -> TestResult {
    let root = temp_dir("bb-poll-real-error")?;
    let sources = load_sources(&write_two_ticket_config(&root)?)?;
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };
    let linear_43 = single_ticket_linear_source(&IssueSpec {
        id: "lin-43",
        identifier: "ACME-43",
        title: "Ticket during outage",
        state_type: "unstarted",
        state_name: "Todo",
        updated_at: "2026-12-16T10:55:00Z",
        attachments: json!([]),
        relations: json!([]),
    })?;
    let store = StateStore::new(root.join("state-error"), RunMode::Live);
    let bkt_error_calls = Rc::new(Cell::new(0));
    let bkt_broken = bkt_source(json!({}), &bkt_error_calls)?;

    let pass1 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &EmptyHerdr,
        &[&bkt_broken, &linear_43],
        &Quota,
        &DisabledWakeupDispatcher,
        &policies,
    )?;
    assert_eq!(
        ticket_reason(pass1.plan.as_ref().ok_or("err pass1")?, "ACME-43")?,
        Reason::Degraded
    );
    let calls_after_err = bkt_error_calls.get();
    let pass2 = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:02:00Z")?,
        &EmptyHerdr,
        &[&bkt_broken, &linear_43],
        &Quota,
        &DisabledWakeupDispatcher,
        &policies,
    )?;
    assert_eq!(bkt_error_calls.get(), calls_after_err);
    assert_eq!(
        ticket_reason(pass2.plan.as_ref().ok_or("err pass2")?, "ACME-43")?,
        Reason::Degraded
    );

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn poll_interval_skip_preserves_capacity_and_unseen_attachments() -> TestResult {
    let root = temp_dir("bb-poll-cap-attachments")?;
    let sources = load_sources(&write_two_ticket_config(&root)?)?;
    let policies = RunPolicies {
        planning: sources.planning.clone(),
        ..RunPolicies::default()
    };
    let mut capped_planning = sources.planning;
    capped_planning.caps.open_tasks = 1;
    let capped_policies = RunPolicies {
        planning: capped_planning,
        ..RunPolicies::default()
    };
    let linear_43 = single_ticket_linear_source(&IssueSpec {
        id: "lin-43",
        identifier: "ACME-43",
        title: "Ticket without PR",
        state_type: "unstarted",
        state_name: "Todo",
        updated_at: "2026-12-16T10:55:00Z",
        attachments: json!([]),
        relations: json!([]),
    })?;
    let store = StateStore::new(root.join("state-guards"), RunMode::Live);
    let bkt_open = bkt_source(
        bitbucket_snapshot_with_open_and_merged(
            &json!([open_pr_json(
                42,
                "Implement ACME-42",
                "feature/acme-42",
                SHORT_SHA,
                "2026-12-16T10:59:00Z"
            )]),
            &[(42, SHORT_SHA, FULL_SHA)],
            false,
        ),
        &Rc::new(Cell::new(0)),
    )?;
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &EmptyHerdr,
        &[&bkt_open, &linear_43],
        &Quota,
        &DisabledWakeupDispatcher,
        &capped_policies,
    )?;
    let cap_skipped = preview_pass(
        &store,
        ts("2026-12-16T11:02:00Z")?,
        &EmptyHerdr,
        &[&bkt_open, &linear_43],
        &Quota,
        &capped_policies,
    )?;
    assert_eq!(
        ticket_reason(cap_skipped.plan.as_ref().ok_or("cap skipped")?, "ACME-43")?,
        Reason::OpenTaskCapacity
    );

    let linear_unseen = single_ticket_linear_source(&IssueSpec {
        id: "lin-43",
        identifier: "ACME-43",
        title: "Ticket with newly attached PR",
        state_type: "unstarted",
        state_name: "Todo",
        updated_at: "2026-12-16T11:01:00Z",
        attachments: json!([{
            "url": format!("https://bitbucket.org/{REPO}/pull-requests/99"),
            "metadata": {}
        }]),
        relations: json!([]),
    })?;
    let unseen_skipped = preview_pass(
        &store,
        ts("2026-12-16T11:02:00Z")?,
        &EmptyHerdr,
        &[&bkt_open, &linear_unseen],
        &Quota,
        &policies,
    )?;
    assert_eq!(
        ticket_reason(
            unseen_skipped.plan.as_ref().ok_or("unseen skipped")?,
            "ACME-43"
        )?,
        Reason::Degraded
    );

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn poll_interval_skip_defers_finished_without_pr_until_next_full_bitbucket_poll() -> TestResult {
    let root = temp_dir("bb-poll-finish-defer")?;
    let sources = load_sources(&write_two_ticket_config(&root)?)?;
    let mut dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    dispatch.completion_confirm_secs =
        std::num::NonZeroU32::new(60).ok_or("confirmation period")?;
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };
    let linear_43 = single_ticket_linear_source(&IssueSpec {
        id: "lin-43",
        identifier: "ACME-43",
        title: "Ticket finishing between polls",
        state_type: "unstarted",
        state_name: "Todo",
        updated_at: "2026-12-16T10:55:00Z",
        attachments: json!([]),
        relations: json!([]),
    })?;
    let store = StateStore::new(root.join("state-finish"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher
        .commands
        .branch
        .replace("ACME-43-workflow".to_owned());
    let bkt = bkt_source(
        bitbucket_snapshot_with_open_and_merged(&json!([]), &[], false),
        &Rc::new(Cell::new(0)),
    )?;

    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &dispatcher.commands,
        &[&bkt, &linear_43],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let launched = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:02:00Z")?,
        &dispatcher.commands,
        &[&bkt, &linear_43],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(launched.sent_decisions.len(), 1);

    dispatcher.commands.completion.set(Some(1));
    dispatcher.commands.seq.set(3);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    for at in ["2026-12-16T11:04:00Z", "2026-12-16T11:06:00Z"] {
        run_pass_with_planning(
            &store,
            ts(at)?,
            &dispatcher.commands,
            &[&bkt, &linear_43],
            &Quota,
            &dispatcher,
            &policies,
        )?;
    }
    let state = store.load_state()?.ok_or("state skipped finish")?;
    assert!(
        state
            .decisions()
            .iter()
            .all(|d| d.kind().as_str() != "finished_without_pr")
    );

    let _ = fs::remove_dir_all(&root);
    Ok(())
}
