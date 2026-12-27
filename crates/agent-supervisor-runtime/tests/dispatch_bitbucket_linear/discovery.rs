use std::collections::BTreeMap;

use agent_supervisor_collect::linear::{
    LinearError, LinearRequest, LinearResponse, LinearTransport,
};
use agent_supervisor_runtime::run::{BitbucketAdapterSource, LinearAdapterSource};

use super::*;

struct DiscoveryLinear {
    variables: Value,
    issue: Value,
    unavailable: Cell<bool>,
    new_comment: Cell<bool>,
    requests: Cell<usize>,
}

impl LinearTransport for &DiscoveryLinear {
    fn execute(&self, request: &LinearRequest) -> Result<LinearResponse, LinearError> {
        assert_eq!(&request.variables, &self.variables);
        self.requests.set(self.requests.get() + 1);
        let body = if self.unavailable.get() {
            json!({"errors": [{"message": "unavailable"}]})
        } else {
            let mut issue = self.issue.clone();
            if self.new_comment.get() {
                let comments = issue
                    .get_mut("comments")
                    .ok_or_else(|| LinearError::new("fixture omitted comments"))?;
                *comments = connection(&json!([{
                    "id": "comment-1",
                    "user": {"id": "user-2"},
                    "createdAt": "2026-12-16T11:05:00Z",
                    "updatedAt": "2026-12-16T11:05:00Z",
                }]));
            }
            json!({"data": {"issues": connection(&json!([issue]))}})
        };
        Ok(LinearResponse {
            status_code: 200,
            headers: BTreeMap::new(),
            body: body.to_string(),
        })
    }
}

fn connection(nodes: &Value) -> Value {
    json!({"nodes": nodes, "pageInfo": {"hasNextPage": false}})
}

struct DiscoveryHerdr(bool);

impl HerdrSource for DiscoveryHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let mut snapshot =
            serde_json::to_value(EmptyHerdr.read_snapshot()?).map_err(HerdrError::InvalidJson)?;
        if self.0 {
            let sessions = snapshot.get_mut("active_issue_sessions").ok_or_else(|| {
                HerdrError::InvalidSnapshot {
                    reason: "fixture omitted active_issue_sessions".to_owned(),
                }
            })?;
            *sessions = json!(["ACME-42"]);
        }
        serde_json::from_value(snapshot).map_err(HerdrError::InvalidJson)
    }
}

#[test]
fn assigned_linear_discovery_dispatches_with_polling_and_respects_launch_guards() -> TestResult {
    for (name, state_type, state_name, expected) in [
        ("backlog", "backlog", "Backlog", true),
        ("todo", "unstarted", "Todo", true),
        ("started", "started", "In Progress", true),
        ("merged-prerequisite", "unstarted", "Todo", true),
        ("open-prerequisite", "unstarted", "Todo", false),
        ("excluded-ticket", "unstarted", "Todo", false),
        ("excluded-label", "unstarted", "Todo", false),
        ("existing-session", "unstarted", "Todo", false),
        ("in-review", "started", "In Review", false),
        ("open-pr", "started", "In Progress", false),
        ("open-forge-pr", "started", "In Progress", false),
        ("other-assignee", "unstarted", "Todo", false),
        ("outage", "unstarted", "Todo", false),
        ("incomplete", "unstarted", "Todo", false),
    ] {
        check_discovery_pass(name, state_type, state_name, expected)?;
    }
    Ok(())
}

fn check_discovery_pass(
    name: &str,
    state_type: &str,
    state_name: &str,
    expected: bool,
) -> TestResult {
    let root = temp_dir(name)?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let original = fs::read_to_string(&config_path)?;
    let team_scope = if name == "todo" {
        "teams = [\"ACME\", \"WEB\"]\n"
    } else {
        ""
    };
    let excluded_ticket = if name == "excluded-ticket" {
        "\"ACME-42\""
    } else {
        ""
    };
    let config = original
        .replace("team = \"ACME\"", &format!("discover = true\n{team_scope}exclude_tickets = [{excluded_ticket}]\nexclude_labels = [\"manual\"]"))
        .replace(
            &format!("[linear.targets]\n\"ACME-42\" = [\"{REPO}\"]"),
            &format!("[linear.team_targets]\nACME = \"{REPO}\""),
        );
    fs::write(&config_path, config)?;
    let sources = load_sources(&config_path)?;
    assert!(sources.planning.linear_targets.is_empty());

    let mut filter = json!({
        "state": {"type": {"in": ["backlog", "unstarted", "started"]}},
        "assignee": {"id": {"eq": "linear-user-1"}},
    });
    if name == "todo" {
        filter
            .as_object_mut()
            .ok_or("expected filter object")?
            .insert("team".to_owned(), json!({"key": {"in": ["ACME", "WEB"]}}));
    }
    let linear = DiscoveryLinear {
        variables: json!({"filter": filter}),
        issue: discovery_issue(name, state_type, state_name),
        unavailable: Cell::new(false),
        new_comment: Cell::new(false),
        requests: Cell::new(0),
    };
    let collector =
        LinearAdapterSource::new(sources.linear_config()?.ok_or("Linear config")?, &linear);
    let bitbucket = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?,
        discovery_bitbucket(name == "open-forge-pr"),
    );
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: sources.dispatch.ok_or("dispatch config")?,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };
    let run = |at| {
        Ok::<_, Box<dyn Error>>(run_pass_with_planning(
            &store,
            ts(at)?,
            &DiscoveryHerdr(name == "existing-session"),
            &[&collector, &bitbucket],
            &Quota,
            &dispatcher,
            &policies,
        )?)
    };
    run("2026-12-16T11:00:00Z")?;
    linear.unavailable.set(name == "outage");
    linear.new_comment.set(matches!(
        name,
        "open-pr" | "open-forge-pr" | "in-review" | "existing-session"
    ));
    let report = run("2026-12-16T11:10:00Z")?;
    assert_eq!(report.sent_decisions.len(), usize::from(expected), "{name}");
    assert_eq!(linear.requests.get(), 2, "{name}");
    if matches!(name, "outage" | "incomplete") {
        assert!(!report.partial_errors.is_empty(), "{name}");
    }
    let calls = dispatcher.commands.calls.borrow();
    let starts = calls
        .iter()
        .filter(|(program, args)| {
            program == "herdr" && args.starts_with(&["worktree".to_owned(), "create".to_owned()])
        })
        .count();
    assert_eq!(starts, usize::from(expected), "{name}");
    assert!(!calls.iter().any(|(program, args)| {
        program == "herdr" && args.starts_with(&["workspace".to_owned(), "create".to_owned()])
    }));
    Ok(())
}

fn discovery_issue(name: &str, state_type: &str, state_name: &str) -> Value {
    let labels = if name == "excluded-label" {
        json!([{"name": "Manual"}])
    } else {
        json!([])
    };
    let related = if matches!(name, "merged-prerequisite" | "open-prerequisite") {
        let status = if name == "merged-prerequisite" {
            "merged"
        } else {
            "open"
        };
        json!([{
            "type": "blocks",
            "issue": {
                "id": "issue-dependency",
                "identifier": "WEB-1",
                "state": {"type": "started"},
                "attachments": connection(&json!([{
                    "url": format!("https://bitbucket.org/{REPO}/pull-requests/17"),
                    "metadata": {"status": status},
                }])),
            }
        }])
    } else {
        json!([])
    };
    let attachments = if name == "open-pr" {
        json!([{
            "url": format!("https://bitbucket.org/{REPO}/pull-requests/42"),
            "metadata": {"status": "open"},
        }])
    } else {
        json!([])
    };
    let assignee = if name == "other-assignee" {
        "user-2"
    } else {
        "linear-user-1"
    };
    json!({
        "id": "issue-42",
        "identifier": "ACME-42",
        "title": "Implement example workflow",
        "state": {"type": state_type, "name": state_name},
        "createdAt": "2026-12-15T14:00:00Z",
        "updatedAt": "2026-12-16T11:00:00Z",
        "priority": 2,
        "creator": {"id": "user-2"},
        "assignee": {"id": assignee},
        "labels": connection(&labels),
        "comments": connection(&json!([])),
        "attachments": connection(&attachments),
        "inverseRelations": {"nodes": related, "pageInfo": {"hasNextPage": name == "incomplete"}},
    })
}

fn discovery_bitbucket(has_pull_request: bool) -> StubBktTransport {
    let values = if has_pull_request {
        json!([{
            "id": 42,
            "title": "[ACME-42] Existing implementation",
            "state": "OPEN",
            "draft": false,
            "source": {"commit": {"hash": FULL_SHA}},
            "author": {"uuid": "{work-bot}"},
            "updated_on": "2026-12-16T11:00:00+00:00"
        }])
    } else {
        json!([])
    };
    StubBktTransport(json!({
        format!("/repositories/{REPO}/pullrequests?state=OPEN&pagelen=50"): {"values": values},
        format!("/repositories/{REPO}/commit/{FULL_SHA}/statuses?pagelen=100"): {"values": []},
        format!("/repositories/{REPO}/pullrequests/42/comments?pagelen=100"): {"values": []},
        format!("/repositories/{REPO}/pullrequests/42/tasks?pagelen=100"): {"values": []},
        format!("/repositories/{REPO}/pipelines?target.commit.hash={FULL_SHA}&pagelen=100"): {"values": []},
    }))
}

struct PollingBitbucket {
    requests: Cell<usize>,
    open: Cell<bool>,
}

impl BktTransport for &PollingBitbucket {
    fn get(
        &self,
        path: &str,
    ) -> Result<String, agent_supervisor_collect::bitbucket::BitbucketError> {
        self.requests.set(self.requests.get() + 1);
        if path.starts_with(&format!("/repositories/{REPO}/pullrequests?state=MERGED&")) {
            return Ok(json!({"values": [{
                "id": 17,
                "title": "[ACME-17] Completed prerequisite",
                "state": "MERGED",
                "source": {"commit": {"hash": FULL_SHA}},
                "author": {"uuid": "{work-bot}"},
                "updated_on": "2026-12-16T10:00:00+00:00"
            }]})
            .to_string());
        }
        discovery_bitbucket(self.open.get()).get(path)
    }
}

fn polling_linear() -> Result<LinearAdapterSource<CountingLinearTransport>, Box<dyn Error>> {
    let mut issue = discovery_issue("open-forge-pr", "started", "In Progress");
    *issue.get_mut("inverseRelations").ok_or("issue relations")? = connection(&json!([{
        "type": "blocks",
        "issue": {
            "id": "issue-dependency",
            "identifier": "ACME-17",
            "state": {"type": "started"},
            "attachments": connection(&json!([])),
        }
    }]));
    Ok(LinearAdapterSource::new(
        LinearConfig::discovery(vec!["ACME".to_owned()], "linear-user-1".to_owned())?,
        CountingLinearTransport {
            body: json!({"data": {"issues": connection(&json!([issue]))}}).to_string(),
            calls: Rc::new(Cell::new(0)),
        },
    ))
}

fn observed_bitbucket(store: &StateStore, at: &str) -> Result<AdapterResult, Box<dyn Error>> {
    let inspection = agent_supervisor_runtime::inspection::read_snapshot_at(store, Some(at))?;
    inspection
        .observations
        .adapters
        .into_iter()
        .find(|adapter| adapter.adapter() == AdapterId::Bitbucket)
        .ok_or_else(|| "Bitbucket observation".into())
}

fn assert_ticket_reason(
    report: agent_supervisor_runtime::run::RunReport,
    reason: Reason,
) -> TestResult {
    let plan = report.plan.ok_or("plan")?;
    assert!(
        plan.items
            .iter()
            .any(|item| { item.candidate.work_id == "ACME-42" && item.reason == reason }),
        "{:?}",
        plan.items
    );
    Ok(())
}

#[test]
fn polling_reuses_open_and_merged_prs_until_the_next_collection() -> TestResult {
    use agent_supervisor_domain::PullRequestState;

    let root = temp_dir("bitbucket-snapshot")?;
    let sources = load_sources(&write_bitbucket_linear_config(&root, "bitbucket")?)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };
    let dispatcher = WorkflowDispatcher {
        config: sources.dispatch.ok_or("dispatch config")?,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let transport = PollingBitbucket {
        requests: Cell::new(0),
        open: Cell::new(true),
    };
    let bitbucket = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?,
        &transport,
    );
    let linear = polling_linear()?;
    let run = |at, active| {
        run_pass_with_planning(
            &store,
            Timestamp::parse(at).map_err(RunError::Validation)?,
            &DiscoveryHerdr(active),
            &[&linear, &bitbucket],
            &Quota,
            &dispatcher,
            &policies,
        )
    };
    let observed = |at| observed_bitbucket(&store, at);
    let baseline_at = "2026-12-16T11:00:00Z";
    let baseline = run(baseline_at, false)?;
    assert!(
        baseline.partial_errors.is_empty(),
        "{:?}",
        baseline.partial_errors
    );
    let snapshot = observed(baseline_at)?;
    assert_eq!(snapshot.pull_requests().len(), 2);
    for state in [PullRequestState::Open, PullRequestState::Merged] {
        assert!(
            snapshot
                .pull_requests()
                .iter()
                .any(|pr| pr.state() == state)
        );
    }
    let requests = transport.requests.get();

    transport.open.set(false);
    for at in ["2026-12-16T11:02:00Z", "2026-12-16T11:04:00Z"] {
        let skipped = run(at, false)?;
        assert!(skipped.sent_decisions.is_empty());
        assert!(skipped.new_events.is_empty());
        assert_eq!(transport.requests.get(), requests);
        let observed = observed(at)?;
        assert_eq!(observed.collected_at(), snapshot.collected_at());
        assert_eq!(observed.partial_errors().len(), 1);
        assert_eq!(
            observed
                .partial_errors()
                .first()
                .and_then(PartialError::code)
                .map(ErrorCode::as_str),
            Some(POLL_INTERVAL_CODE)
        );
        assert_eq!(observed.pull_requests(), snapshot.pull_requests());
        assert_ticket_reason(skipped, Reason::LinkedPr)?;
    }

    let refreshed_at = "2026-12-16T11:10:00Z";
    let refreshed = run(refreshed_at, true)?;
    assert!(refreshed.sent_decisions.is_empty());
    assert!(dispatcher.commands.calls.borrow().is_empty());
    assert!(transport.requests.get() > requests);
    let snapshot = observed(refreshed_at)?;
    assert!(snapshot.partial_errors().is_empty());
    assert_eq!(snapshot.pull_requests().len(), 1);
    assert_eq!(
        snapshot
            .pull_requests()
            .first()
            .map(agent_supervisor_domain::PullRequest::state),
        Some(PullRequestState::Merged)
    );
    assert_ticket_reason(refreshed, Reason::ActiveSession)?;
    let after_refresh = "2026-12-16T11:12:00Z";
    let requests = transport.requests.get();
    let skipped = run(after_refresh, true)?;
    assert!(skipped.sent_decisions.is_empty());
    assert_ticket_reason(skipped, Reason::ActiveSession)?;
    assert_eq!(transport.requests.get(), requests);
    assert_eq!(
        observed(after_refresh)?.pull_requests(),
        snapshot.pull_requests()
    );
    fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn bitbucket_poll_skip_keeps_an_unlinked_ticket_selectable_but_retains_real_errors() -> TestResult {
    let root = temp_dir("bitbucket-poll-availability")?;
    let sources = load_sources(&write_bitbucket_linear_config(&root, "bitbucket")?)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };
    let transport = PollingBitbucket {
        requests: Cell::new(0),
        open: Cell::new(false),
    };
    let repository = RepositoryId::parse(REPO)?;
    let bitbucket = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![repository.clone()], false)?,
        &transport,
    );
    let failing_bitbucket = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![repository], true)?,
        &transport,
    );
    let linear = polling_linear()?;
    let run = |at, bitbucket: &dyn AdapterSource| {
        run_pass_with_planning(
            &store,
            Timestamp::parse(at).map_err(RunError::Validation)?,
            &EmptyHerdr,
            &[&linear, bitbucket],
            &Quota,
            &DisabledWakeupDispatcher,
            &policies,
        )
    };
    assert_ticket_reason(run("2026-12-16T11:00:00Z", &bitbucket)?, Reason::Selected)?;
    let requests = transport.requests.get();
    assert_ticket_reason(run("2026-12-16T11:02:00Z", &bitbucket)?, Reason::Selected)?;
    assert_eq!(transport.requests.get(), requests);

    let failed = run("2026-12-16T11:10:00Z", &failing_bitbucket)?;
    assert!(failed.partial_errors.iter().any(|error| {
        error.scope() == &PartialErrorScope::Adapter
            && error.code().map(ErrorCode::as_str) == Some("bitbucket_discovery_partial")
    }));
    assert_ticket_reason(failed, Reason::Degraded)?;
    let requests = transport.requests.get();
    assert_ticket_reason(
        run("2026-12-16T11:12:00Z", &failing_bitbucket)?,
        Reason::Degraded,
    )?;
    assert_eq!(transport.requests.get(), requests);
    fs::remove_dir_all(&root)?;
    Ok(())
}
