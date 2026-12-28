use std::{cell::RefCell, collections::VecDeque, error::Error};

use agent_supervisor_collect::github::{
    DigestConfig, DigestError, GithubRepo, GraphqlRequest, GraphqlTransport, RawGraphqlResponse,
    build_graphql_request, digest_github,
};
use agent_supervisor_domain::{AdapterResult, Timestamp};
use graphql_parser::query::{
    Definition, OperationDefinition, Selection, SelectionSet, Value as Argument, parse_query,
};
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

#[derive(Default)]
struct Document {
    nodes: u64,
    fields: Vec<String>,
}

impl Document {
    fn parse(request: &GraphqlRequest) -> TestResult<Self> {
        let parsed = parse_query::<String>(&request.query)?;
        let [Definition::Operation(OperationDefinition::Query(query))] =
            parsed.definitions.as_slice()
        else {
            return Err("expected a single query".into());
        };
        let mut document = Self::default();
        document.visit(&query.selection_set, 1)?;
        assert!(document.nodes <= 50_000);
        let repositories = query
            .selection_set
            .items
            .iter()
            .filter(|item| matches!(item,Selection::Field(field) if field.name=="repository"))
            .count();
        assert_eq!(repositories, 1);
        for field in ["rateLimit", "cost", "remaining", "limit", "resetAt"] {
            assert!(document.has(field), "missing {field}");
        }
        Ok(document)
    }

    fn has(&self, name: &str) -> bool {
        self.fields.iter().any(|field| field == name)
    }

    fn visit(&mut self, set: &SelectionSet<'_, String>, parents: u64) -> TestResult {
        for selection in &set.items {
            match selection {
                Selection::Field(field) => {
                    self.fields.push(field.name.clone());
                    let mut instances = parents;
                    for (name, value) in &field.arguments {
                        if matches!(name.as_str(), "first" | "last") {
                            let Argument::Int(count) = value else {
                                return Err("unknown page size".into());
                            };
                            let size = u64::try_from(count.as_i64().ok_or("integer")?)?;
                            assert!((1..=100).contains(&size));
                            instances = parents.checked_mul(size).ok_or("multiplicity overflow")?;
                            self.nodes =
                                self.nodes.checked_add(instances).ok_or("node overflow")?;
                        }
                    }
                    self.visit(&field.selection_set, instances)?;
                }
                Selection::InlineFragment(fragment) => {
                    self.visit(&fragment.selection_set, parents)?;
                }
                Selection::FragmentSpread(_) => return Err("unexpanded fragment".into()),
            }
        }
        Ok(())
    }
}

struct Recording {
    responses: RefCell<VecDeque<Result<RawGraphqlResponse, DigestError>>>,
    requests: RefCell<Vec<GraphqlRequest>>,
}

impl Recording {
    fn new(pages: impl IntoIterator<Item = Value>) -> Self {
        Self {
            responses: RefCell::new(
                pages
                    .into_iter()
                    .map(|page| {
                        Ok(RawGraphqlResponse {
                            status_code: 200,
                            body: page.to_string(),
                        })
                    })
                    .collect(),
            ),
            requests: RefCell::default(),
        }
    }

    fn collect(&self, count: usize, issues: bool) -> TestResult<AdapterResult> {
        Ok(digest_github(
            &config(count, issues)?,
            None,
            Timestamp::parse("2026-12-15T14:00:00Z")?,
            self,
        )?)
    }
}

impl GraphqlTransport for Recording {
    fn execute(&self, request: &GraphqlRequest) -> Result<RawGraphqlResponse, DigestError> {
        self.requests.borrow_mut().push(request.clone());
        self.responses
            .borrow_mut()
            .pop_front()
            .ok_or(DigestError::InvalidConfig {
                reason: "unexpected request",
            })?
    }
}

fn config(count: usize, issues: bool) -> Result<DigestConfig, DigestError> {
    DigestConfig::new(
        (0..count)
            .map(|i| GithubRepo::parse(&format!("example/repo-{i}")))
            .collect::<Result<_, _>>()?,
    )
    .map(|config| config.with_include_issues(issues))
}

fn page(index: usize, issues: bool) -> TestResult<Value> {
    let source: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/github_graphql_complete.json"
    ))?;
    let pr = source
        .pointer("/data/r0/pullRequests/nodes/0")
        .ok_or("PR")?;
    let mut repo = json!({"nameWithOwner":format!("example/repo-{index}"),"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[pr]}});
    if issues {
        let mut ticket = source
            .pointer("/data/r0/issues/nodes/0")
            .ok_or("issue")?
            .clone();
        *ticket.get_mut("id").ok_or("id")? = json!(format!("ticket-{index}"));
        repo.as_object_mut().ok_or("repo")?.insert(
            "issues".into(),
            json!({"pageInfo":{"hasNextPage":false},"nodes":[ticket]}),
        );
    }
    Ok(
        json!({"data":{"rateLimit":{"cost":2,"remaining":4000-index,"limit":5000,"resetAt":"2026-12-15T16:00:00Z"},"r0":repo}}),
    )
}

#[test]
fn one_bounded_request_per_repository_with_optional_issues() -> TestResult {
    for issues in [true, false] {
        for count in [1, 8, 9, 11, 25, 30, 50, 51] {
            let recording = Recording::new(
                (0..count)
                    .map(|i| page(i, issues))
                    .collect::<TestResult<Vec<_>>>()?,
            );
            let result = recording.collect(count, issues)?;
            assert!(!result.is_partial());
            assert_eq!(result.pull_requests().len(), count);
            assert_eq!(result.tickets().len(), if issues { count } else { 0 });
            assert_eq!(
                result.api_consumption().consumed(),
                u64::try_from(count)? * 2
            );
            let requests = recording.requests.borrow();
            assert_eq!(requests.len(), count);
            for (i, request) in requests.iter().enumerate() {
                let doc = Document::parse(request)?;
                assert_eq!(doc.nodes, if issues { 14_730 } else { 1_910 });
                assert_eq!(doc.has("issues"), issues);
                for field in [
                    "pullRequests",
                    "headRefOid",
                    "statusCheckRollup",
                    "databaseId",
                    "runAttempt",
                    "reviews",
                    "comments",
                    "reviewThreads",
                ] {
                    assert!(doc.has(field), "missing {field}");
                }
                assert_eq!(
                    request.variables.get("name"),
                    Some(&json!(format!("repo-{i}")))
                );
                assert_eq!(
                    result
                        .pull_requests()
                        .get(i)
                        .ok_or("PR")?
                        .repository()
                        .as_str(),
                    format!("example/repo-{i}")
                );
                if issues {
                    assert_eq!(
                        result.tickets().get(i).ok_or("issue")?.id().as_str(),
                        format!("ticket-{i}")
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn builder_requires_exactly_one_repository() -> TestResult {
    for issues in [false, true] {
        assert!(build_graphql_request(&[], issues).is_err());
        assert!(build_graphql_request(&config(2, issues)?.repositories, issues).is_err());
    }
    Ok(())
}

fn set(value: &mut Value, path: &str, replacement: Value) -> TestResult {
    *value
        .pointer_mut(path)
        .ok_or_else(|| format!("missing {path}"))? = replacement;
    Ok(())
}

fn next(value: &mut Value, list: &str, cursor: &Value) -> TestResult {
    set(
        value,
        &format!("/data/r0/{list}/pageInfo"),
        json!({"hasNextPage":true,"endCursor":cursor}),
    )
}

fn continuation(list: &str) -> TestResult<Value> {
    let mut page = page(0, true)?;
    let repo = page
        .pointer_mut("/data/r0")
        .and_then(Value::as_object_mut)
        .ok_or("repo")?;
    if list == "issues" {
        repo.remove("pullRequests");
        set(&mut page, "/data/r0/issues/nodes/0/id", json!("second"))?;
    } else {
        repo.remove("issues");
    }
    set(
        &mut page,
        &format!("/data/r0/{list}/nodes/0/number"),
        json!(77),
    )?;
    Ok(page)
}

#[test]
fn independent_cursors_request_only_the_unfinished_list() -> TestResult {
    let mut initial = page(0, true)?;
    for list in ["issues", "pullRequests"] {
        next(&mut initial, list, &json!("next"))?;
    }
    let recording = Recording::new([
        initial,
        continuation("pullRequests")?,
        continuation("issues")?,
        page(1, true)?,
    ]);
    let result = recording.collect(2, true)?;
    assert!(!result.is_partial(), "{:?}", result.partial_errors());
    assert_eq!(result.pull_requests().len(), 3);
    assert_eq!(result.tickets().len(), 3);
    assert_eq!(result.api_consumption().consumed(), 8);
    let requests = recording.requests.borrow();
    assert_eq!(requests.len(), 4);
    for (index, nodes, list, other) in [
        (1, 1910, "pullRequests", "issues"),
        (2, 38460, "issues", "pullRequests"),
    ] {
        let request = requests.get(index).ok_or("missing continuation")?;
        let doc = Document::parse(request)?;
        assert_eq!(doc.nodes, nodes);
        assert!(doc.has(list));
        assert!(!doc.has(other));
        assert_eq!(request.variables.get("cursor"), Some(&json!("next")));
        assert_eq!(request.variables.get("name"), Some(&json!("repo-0")));
    }
    Ok(())
}

#[test]
fn invalid_cursors_and_duplicate_entities_never_complete_a_list() -> TestResult {
    for list in ["issues", "pullRequests"] {
        for failure in ["missing", "repeated", "duplicate", "pageInfo"] {
            let mut initial = page(0, true)?;
            let mut second = continuation(list)?;
            next(&mut initial, list, &json!("cursor"))?;
            match failure {
                "missing" => next(&mut initial, list, &Value::Null)?,
                "repeated" => next(&mut second, list, &json!("cursor"))?,
                "duplicate" => second = page(0, true)?,
                _ => set(
                    &mut second,
                    &format!("/data/r0/{list}/pageInfo"),
                    Value::Null,
                )?,
            }
            let recording = Recording::new([initial, second]);
            let result = recording.collect(1, true)?;
            assert_eq!(result.tickets().is_empty(), list == "issues");
            assert_eq!(result.pull_requests().is_empty(), list == "pullRequests");
            let error = result
                .partial_errors()
                .first()
                .ok_or("missing list failure")?;
            assert!(error.message().as_str().contains(failure), "{error:?}");
            assert_eq!(
                recording.requests.borrow().len(),
                if failure == "missing" { 1 } else { 2 }
            );
        }
    }
    Ok(())
}

#[test]
fn partial_continuation_keeps_cost_latest_quota_and_other_repositories_live() -> TestResult {
    use agent_supervisor_collect::github::{DigestSnapshot, reconcile_snapshot};
    use agent_supervisor_runtime::run::DegradedScopes;
    let previous = Recording::new([page(0, true)?, page(1, true)?]).collect(2, true)?;
    let snapshot = reconcile_snapshot(&DigestSnapshot::empty(), &previous).snapshot;
    let mut initial = page(0, true)?;
    next(&mut initial, "issues", &json!("next"))?;
    let mut second = continuation("issues")?;
    second.as_object_mut().ok_or("page")?.insert(
        "errors".into(),
        json!([{"path":["r0","issues"],"message":"unavailable"}]),
    );
    set(&mut second, "/data/rateLimit/cost", json!(7))?;
    let mut healthy = page(1, true)?;
    set(
        &mut healthy,
        "/data/rateLimit",
        json!({"cost":3,"remaining":2345,"limit":4200,"resetAt":"2026-12-15T17:15:00Z"}),
    )?;
    let result = Recording::new([initial, second, healthy]).collect(2, true)?;
    let quota = result.api_consumption();
    assert_eq!(quota.consumed(), 12);
    assert_eq!(quota.remaining(), Some(2345));
    assert_eq!(quota.limit().map(std::num::NonZeroU64::get), Some(4200));
    assert_eq!(
        quota.reset_at().map(Timestamp::as_str),
        Some("2026-12-15T17:15:00Z")
    );
    assert_eq!(result.pull_requests().len(), 2);
    assert_eq!(result.tickets().len(), 1);
    let scopes = DegradedScopes::from_adapter_result(&result);
    for ticket in previous.tickets() {
        assert_eq!(
            scopes.covers_ticket(ticket.tracker(), ticket.id(), Some(ticket)),
            ticket.id().as_str() == "ticket-0"
        );
    }
    assert!(
        previous
            .pull_requests()
            .iter()
            .all(|pr| !scopes.covers_pr(&pr.key()))
    );
    let reconciled = reconcile_snapshot(&snapshot, &result);
    assert_eq!(reconciled.snapshot.tickets.len(), 2);
    assert!(reconciled.new_events.is_empty());
    Ok(())
}

#[path = "digest/overflow.rs"]
mod overflow;

#[test]
fn errors_on_the_first_and_later_issue_pages_are_scoped_by_node() -> TestResult {
    for index in [0, 1] {
        let mut initial = page(0, true)?;
        next(&mut initial, "issues", &json!("next"))?;
        let mut pages = [initial, continuation("issues")?];
        pages
            .get_mut(index)
            .and_then(Value::as_object_mut)
            .ok_or("response")?
            .insert(
                "errors".into(),
                json!([{"path":["r0","issues","nodes",0,"comments"],"message":"denied"}]),
            );
        let result = Recording::new(pages).collect(1, true)?;
        assert_eq!(result.tickets().len(), 1);
        assert_eq!(
            result.tickets().first().ok_or("missing")?.id().as_str(),
            if index == 0 { "second" } else { "ticket-0" }
        );
        assert_eq!(result.partial_errors().len(), 1);
    }
    Ok(())
}

#[path = "digest/isolation.rs"]
mod isolation;

#[path = "digest/freshness.rs"]
mod freshness;
