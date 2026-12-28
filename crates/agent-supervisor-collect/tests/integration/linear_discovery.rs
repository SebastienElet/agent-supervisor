use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    error::Error,
};

use agent_supervisor_collect::linear::{
    LinearConfig, LinearError, LinearPass, LinearRequest, LinearResponse, LinearTransport,
    digest_linear,
};
use agent_supervisor_domain::{DependencyResolution, PullRequestKey, PullRequestState, Timestamp};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

struct Page {
    operation: &'static str,
    variables: Value,
    response: Value,
}

struct Discovery {
    pages: RefCell<VecDeque<Page>>,
    statuses: BTreeMap<u64, PullRequestState>,
    forge_calls: RefCell<Vec<String>>,
}

impl Discovery {
    fn new(pages: impl Into<VecDeque<Page>>) -> Self {
        Self {
            pages: RefCell::new(pages.into()),
            statuses: BTreeMap::from([
                (1, PullRequestState::Merged),
                (2, PullRequestState::Closed),
                (3, PullRequestState::Open),
            ]),
            forge_calls: RefCell::new(Vec::new()),
        }
    }

    fn collect(&self) -> Result<LinearPass, Box<dyn Error>> {
        let config = LinearConfig::discovery(Vec::new(), "user-id".to_owned())?
            .with_workspace("example".to_owned())?;
        let pass = digest_linear(
            &config,
            None,
            Timestamp::parse("2026-12-01T10:00:00Z")?,
            self,
        )?;
        assert_eq!(self.pages.borrow().len(), 0);
        Ok(pass)
    }
}

impl LinearTransport for Discovery {
    fn execute(&self, request: &LinearRequest) -> Result<LinearResponse, LinearError> {
        let page = self
            .pages
            .borrow_mut()
            .pop_front()
            .ok_or_else(|| LinearError::new("unexpected request"))?;
        assert!(request.query.starts_with(page.operation));
        assert_eq!(request.variables, page.variables);
        assert_eq!(request.workspace.as_deref(), Some("example"));
        Ok(LinearResponse {
            status_code: 200,
            headers: BTreeMap::from([("X-Complexity".to_owned(), "100".to_owned())]),
            body: page.response.to_string(),
        })
    }

    fn pull_request_state(&self, key: &PullRequestKey) -> Option<PullRequestState> {
        self.forge_calls.borrow_mut().push(key.to_string());
        self.statuses.get(&key.number().get()).copied()
    }
}

fn connection(nodes: Vec<Value>, after: Option<&str>) -> Value {
    Value::Object(serde_json::Map::from_iter([
        ("nodes".to_owned(), Value::Array(nodes)),
        (
            "pageInfo".to_owned(),
            json!({"hasNextPage": after.is_some(), "endCursor": after}),
        ),
    ]))
}

fn issue(number: u64, attachments: &Value, relations: &Value) -> Value {
    json!({
        "id": format!("issue-{number}"),
        "identifier": format!("ENG-{number}"),
        "title": "Example ticket",
        "state": {"type": "started", "name": "In Progress"},
        "createdAt": "2026-12-01T09:00:00Z",
        "updatedAt": "2026-12-01T09:00:00Z",
        "priority": 2,
        "creator": {"id": "user-2"},
        "assignee": {"id": "user-id"},
        "labels": connection(vec![], None),
        "comments": connection(vec![], None),
        "attachments": attachments,
        "inverseRelations": relations,
    })
}

fn issues(nodes: Vec<Value>) -> Page {
    Page {
        operation: "query SupervisorLinear(",
        variables: json!({"filter": {
            "assignee": {"id": {"eq": "user-id"}},
            "state": {"type": {"in": ["backlog", "unstarted", "started"]}},
        }}),
        response: json!({"data": {"issues": connection(nodes, None)}}),
    }
}

fn continuation(operation: &'static str, field: &str, id: &str, after: &str, page: &Value) -> Page {
    Page {
        operation,
        variables: json!({"id": id, "after": after}),
        response: json!({"data": {"issue": {field: page}}}),
    }
}

fn pull(number: u64) -> Value {
    json!({
        "url": format!("https://bitbucket.org/example/service/pull-requests/{number}"),
        "metadata": {},
    })
}

fn relation(id: u64, kind: &str, attachments: &Value) -> Value {
    json!({
        "type": kind,
        "issue": {
            "id": format!("issue-{id}"),
            "identifier": format!("ENG-{id}"),
            "state": {"type": "started"},
            "attachments": attachments,
        }
    })
}

#[test]
fn discovery_uses_forge_status_for_attachments_and_prerequisites() -> TestResult {
    let empty = connection(vec![], None);
    let initial = issues(vec![
        issue(10, &connection(vec![pull(1), pull(2)], None), &empty),
        issue(11, &connection(vec![pull(3)], None), &empty),
        issue(12, &connection(vec![pull(4)], None), &empty),
        issue(
            13,
            &empty,
            &connection(
                vec![relation(
                    9,
                    "blocks",
                    &connection(vec![pull(1), pull(2)], None),
                )],
                None,
            ),
        ),
    ]);
    let transport = Discovery::new([initial]);
    let pass = transport.collect()?;
    assert_eq!(pass.result.partial_errors().len(), 0);
    let [finished, open, unknown, dependent] = pass.result.tickets() else {
        return Err("expected all four tickets".into());
    };
    assert!(finished.scheduling().complete);
    assert!(!finished.has_open_pull_request());
    assert!(open.has_open_pull_request());
    assert_eq!(
        open.scheduling().linked_pull_requests,
        ["bitbucket:example/service#3"]
    );
    assert!(!unknown.has_open_pull_request());
    assert!(!unknown.has_complete_scheduling_metadata());
    assert_eq!(
        dependent
            .scheduling()
            .dependencies
            .first()
            .map(|dependency| dependency.resolution),
        Some(DependencyResolution::Completed)
    );
    assert_eq!(transport.forge_calls.borrow().len(), 4);
    Ok(())
}

#[test]
fn discovery_reads_followup_attachments_relations_and_prerequisite_attachments() -> TestResult {
    let references = || {
        (1..=5)
            .map(|page| json!({"url": format!("https://example.com/doc/{page}"), "metadata": {}}))
            .collect()
    };
    let first_relations = (20..25)
        .map(|id| relation(id, "related", &connection(vec![], None)))
        .collect();
    let first = issues(vec![issue(
        10,
        &connection(references(), Some("attachments-2")),
        &connection(first_relations, Some("relations-2")),
    )]);
    let transport = Discovery::new([
        first,
        continuation(
            "query SupervisorLinearAttachments(",
            "attachments",
            "issue-10",
            "attachments-2",
            &connection(vec![pull(3)], None),
        ),
        continuation(
            "query SupervisorLinearRelations(",
            "inverseRelations",
            "issue-10",
            "relations-2",
            &connection(
                vec![relation(
                    25,
                    "blocks",
                    &connection(references(), Some("prerequisite-2")),
                )],
                None,
            ),
        ),
        continuation(
            "query SupervisorLinearAttachments(",
            "attachments",
            "issue-25",
            "prerequisite-2",
            &connection(vec![pull(1)], None),
        ),
    ]);
    let pass = transport.collect()?;
    assert_eq!(pass.result.partial_errors().len(), 0);
    assert_eq!(pass.result.api_consumption().consumed(), 4);
    assert_eq!(pass.complexity.ok_or("complexity")?.consumed(), 400);
    let ticket = pass.result.tickets().first().ok_or("ticket missing")?;
    assert!(ticket.has_open_pull_request());
    assert_eq!(
        ticket
            .scheduling()
            .dependencies
            .first()
            .map(|dependency| dependency.resolution),
        Some(DependencyResolution::Completed)
    );
    Ok(())
}

#[test]
fn nested_linear_rate_limit_defers_collection() -> TestResult {
    let transport = Discovery::new([
        issues(vec![issue(
            10,
            &connection(vec![], Some("attachments-2")),
            &connection(vec![], None),
        )]),
        Page {
            operation: "query SupervisorLinearAttachments(",
            variables: json!({"id": "issue-10", "after": "attachments-2"}),
            response: json!({"errors": [{"extensions": {"code": "RATELIMITED"}}]}),
        },
    ]);
    let pass = transport.collect()?;
    assert_eq!(pass.result.api_consumption().consumed(), 2);
    assert_eq!(pass.result.tickets().len(), 0);
    assert_eq!(
        pass.result
            .partial_errors()
            .first()
            .and_then(|error| error.code())
            .map(agent_supervisor_domain::ErrorCode::as_str),
        Some("rate_limit_low")
    );
    Ok(())
}

#[test]
fn single_team_linear_reads_blocking_relations_and_requests_forge_lookup_when_closed_only()
-> TestResult {
    let empty = connection(vec![], None);
    let page = Page {
        operation: "query SupervisorLinear(",
        variables: json!({"filter": {
            "state": {"type": {"nin": ["completed", "canceled"]}},
            "team": {"key": {"eq": "ENG"}},
        }}),
        response: json!({"data": {"issues": connection(vec![
            issue(
                14,
                &empty,
                &connection(
                    vec![
                        relation(9, "blocks", &connection(vec![pull(2)], None)),
                        relation(10, "blocks", &connection(vec![pull(1)], None)),
                    ],
                    None,
                ),
            ),
        ], None)}}),
    };
    let transport = Discovery::new([page]);
    let config = LinearConfig::new("ENG".to_owned())?.with_workspace("example".to_owned())?;
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
        &transport,
    )?;
    assert!(pass.result.partial_errors().is_empty());
    let ticket = pass.result.tickets().first().ok_or("ticket missing")?;
    let dependencies = &ticket.scheduling().dependencies;
    assert_eq!(dependencies.len(), 2);
    assert_eq!(
        dependencies.first().map(|dep| dep.key.as_str()),
        Some("ENG-9")
    );
    assert_eq!(
        dependencies.first().map(|dep| dep.resolution),
        Some(DependencyResolution::Open)
    );
    assert_eq!(dependencies.first().map(|dep| dep.forge_lookup), Some(true));
    assert_eq!(
        dependencies.get(1).map(|dep| dep.key.as_str()),
        Some("ENG-10")
    );
    assert_eq!(
        dependencies.get(1).map(|dep| dep.resolution),
        Some(DependencyResolution::Completed)
    );
    Ok(())
}
