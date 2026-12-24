use std::error::Error;

use agent_supervisor_collect::linear::parse_response;
use agent_supervisor_domain::{AdapterId, Timestamp, Tracker};

const COMPLETE: &str = include_str!("../../../tests/fixtures/linear/complete.json");

#[test]
fn normalizes_tickets_and_excludes_dot() -> Result<(), Box<dyn Error>> {
    let result = parse_response(COMPLETE, Timestamp::parse("2026-12-01T10:01:00Z")?)?;
    assert_eq!(result.adapter(), AdapterId::Linear);
    assert_eq!(result.tickets().len(), 1);
    let ticket = result.tickets().first().ok_or("ticket missing")?;
    assert_eq!(ticket.tracker(), Tracker::Linear);
    assert_eq!(ticket.key().as_str(), "ENG-42");
    assert_eq!(ticket.state().as_str(), "in_progress");
    assert_eq!(
        ticket
            .coordinator()
            .map(agent_supervisor_domain::CoordinatorId::as_str),
        Some("supervisor")
    );
    assert_eq!(ticket.comments().len(), 1);
    assert_eq!(
        ticket.event_id().to_string(),
        "linear:b6bfed59-57c4-458d-b954-5326e41066f2:state=in_progress:updated=2026-12-01T10:00:00.000Z"
    );
    Ok(())
}

#[test]
fn compares_comments_by_id_even_when_count_and_ticket_timestamp_are_unchanged()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_collect::github::{DigestSnapshot, reconcile_snapshot};
    let now = Timestamp::parse("2026-12-01T10:01:00Z")?;
    let previous = parse_response(COMPLETE, now.clone())?;
    let mut body: serde_json::Value = serde_json::from_str(COMPLETE)?;
    *body
        .pointer_mut("/data/issues/nodes/0/comments/nodes/0/id")
        .ok_or("comment id")? = serde_json::json!("new-comment");
    let current = parse_response(&body.to_string(), now)?;
    let snapshot = DigestSnapshot {
        tickets: previous.tickets().to_vec(),
        ..DigestSnapshot::empty()
    };
    let delta = reconcile_snapshot(&snapshot, &current);
    let events: Vec<String> = delta.new_events.iter().map(ToString::to_string).collect();
    assert_eq!(
        events,
        vec!["linear:b6bfed59-57c4-458d-b954-5326e41066f2:comment=new-comment"]
    );
    let replay = reconcile_snapshot(&delta.snapshot, &current);
    assert!(replay.new_events.is_empty());
    Ok(())
}

use agent_supervisor_collect::linear::{
    LinearConfig, LinearError, LinearRequest, LinearResponse, LinearTransport, digest_linear,
};
use std::{cell::RefCell, collections::BTreeMap};

struct RecordingTransport {
    calls: RefCell<Vec<LinearRequest>>,
    response: LinearResponse,
}

impl RecordingTransport {
    fn complete() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            response: LinearResponse {
                status_code: 200,
                body: COMPLETE.to_owned(),
                headers: BTreeMap::from([
                    ("X-Complexity".to_owned(), "850".to_owned()),
                    ("X-RateLimit-Requests-Limit".to_owned(), "2500".to_owned()),
                    (
                        "X-RateLimit-Requests-Remaining".to_owned(),
                        "2499".to_owned(),
                    ),
                    (
                        "X-RateLimit-Complexity-Limit".to_owned(),
                        "3000000".to_owned(),
                    ),
                    (
                        "X-RateLimit-Complexity-Remaining".to_owned(),
                        "2999150".to_owned(),
                    ),
                ]),
            },
        }
    }
}

impl LinearTransport for RecordingTransport {
    fn execute(&self, request: &LinearRequest) -> Result<LinearResponse, LinearError> {
        self.calls.borrow_mut().push(request.clone());
        Ok(self.response.clone())
    }
}

#[path = "linear/collection.rs"]
mod collection;

use agent_supervisor_collect::linear::LinearCliTransport;
use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

#[path = "../../../tests/support/mod.rs"]
mod support;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Result<Self, Box<dyn Error>> {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-linear-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn script(&self, name: &str, body: &str) -> Result<PathBuf, Box<dyn Error>> {
        let path = self.0.join(name);
        support::write_executable(&path, &format!("#!/bin/sh\n{body}\n"))?;
        Ok(path)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn cli_transport_uses_documented_arguments_and_preserves_partial_errors()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let script = format!(
        r#"
[ "$1" = api ] || exit 2
[ "$3" = --variables-json ] || exit 2
[ "$4" = '{{"filter":{{"state":{{"type":{{"nin":["completed","canceled"]}}}},"team":{{"key":{{"eq":"ENG"}}}}}}}}' ] || exit 2
[ "$5" = --no-input ] || exit 2
[ "$6" = --workspace ] || exit 2
[ "$7" = example ] || exit 2
[ "$LINEAR_IGNORE_ENV_FILE" = 1 ] || exit 2
[ "$#" = 7 ] || exit 2
cat <<'LINEAR_RESPONSE'
{COMPLETE}
LINEAR_RESPONSE
"#
    );
    let binary = dir.script("linear", &script)?;
    let config = LinearConfig::new("ENG".to_owned())?.with_workspace("example".to_owned())?;
    let transport = LinearCliTransport::with_binary(binary, Duration::from_secs(2));
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
        &transport,
    )?;
    assert_eq!(pass.result.tickets().len(), 1);
    assert!(pass.complexity.is_none());
    for (name, body, stream, status) in [
        (
            "partial",
            include_str!("../../../tests/fixtures/linear/partial_errors.json"),
            "",
            1,
        ),
        (
            "limited",
            include_str!("../../../tests/fixtures/linear/rate_limited.json"),
            " >&2",
            5,
        ),
    ] {
        let binary = dir.script(
            name,
            &format!("cat{stream} <<'LINEAR_RESPONSE'\n{body}\nLINEAR_RESPONSE\nexit {status}"),
        )?;
        let transport = LinearCliTransport::with_binary(binary, Duration::from_secs(2));
        let pass = digest_linear(
            &config,
            None,
            Timestamp::parse("2026-12-01T10:00:00Z")?,
            &transport,
        )?;
        assert!(pass.result.is_partial());
        assert!(pass.result.event_ids().is_empty());
    }
    Ok(())
}

#[test]
fn cli_transport_fails_explicitly_and_kills_a_timed_out_child() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let request = LinearConfig::new("ENG".to_owned())?.request();
    for (name, script) in [
        ("auth", "exit 4"),
        ("network", "exit 5"),
        ("invalid", "printf 'broken json'"),
        ("empty", "exit 0"),
    ] {
        let binary = dir.script(name, script)?;
        assert!(
            LinearCliTransport::with_binary(binary, Duration::from_secs(2))
                .execute(&request)
                .is_err()
        );
    }
    assert!(
        LinearCliTransport::with_binary(dir.0.join("missing"), Duration::from_secs(2))
            .execute(&request)
            .is_err()
    );
    let pid_path = dir.0.join("pid");
    let binary = dir.script(
        "timeout",
        &format!(
            "printf '%s' \"$$\" > '{}'\nexec /bin/sleep 10",
            pid_path.display()
        ),
    )?;
    let start = Instant::now();
    let result = LinearCliTransport::with_binary(binary, Duration::from_secs(1)).execute(&request);
    assert!(result.is_err());
    assert!(start.elapsed() < Duration::from_secs(4));
    let pid = fs::read_to_string(pid_path)?;
    assert!(
        !Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .output()?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn cli_transport_paginates_active_issues_beyond_20_with_cursor_and_state_filter()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let page1_nodes: Vec<_> = (1..=25)
        .map(|index| {
            serde_json::json!({
                "id": format!("id-{index}"),
                "identifier": format!("ENG-{index}"),
                "title": format!("Active issue {index}"),
                "state": { "type": "started" },
                "updatedAt": "2026-12-01T10:00:00.000Z",
                "labels": { "nodes": [], "pageInfo": { "hasNextPage": false } },
                "comments": { "nodes": [], "pageInfo": { "hasNextPage": false } }
            })
        })
        .collect();
    let page1 = serde_json::json!({
        "data": {
            "issues": {
                "nodes": page1_nodes,
                "pageInfo": { "hasNextPage": true, "endCursor": "cursor-page-1" }
            }
        }
    });
    let page2 = serde_json::json!({
        "data": {
            "issues": {
                "nodes": [{
                    "id": "id-26",
                    "identifier": "ENG-26",
                    "title": "Active issue 26",
                    "state": { "type": "unstarted" },
                    "updatedAt": "2026-12-01T10:00:00.000Z",
                    "labels": { "nodes": [], "pageInfo": { "hasNextPage": false } },
                    "comments": { "nodes": [], "pageInfo": { "hasNextPage": false } }
                }],
                "pageInfo": { "hasNextPage": false, "endCursor": "cursor-page-2" }
            }
        }
    });
    let expected_page1_vars = r#"{"filter":{"assignee":{"id":{"eq":"user-1"}},"state":{"type":{"nin":["completed","canceled"]}},"team":{"key":{"eq":"ENG"}}}}"#;
    let expected_page2_vars = r#"{"after":"cursor-page-1","filter":{"assignee":{"id":{"eq":"user-1"}},"state":{"type":{"nin":["completed","canceled"]}},"team":{"key":{"eq":"ENG"}}}}"#;
    let script = format!(
        r#"
if [ "$4" = '{expected_page1_vars}' ]; then
cat <<'LINEAR_RESPONSE'
{page1}
LINEAR_RESPONSE
elif [ "$4" = '{expected_page2_vars}' ]; then
cat <<'LINEAR_RESPONSE'
{page2}
LINEAR_RESPONSE
else
  exit 2
fi
"#
    );
    let binary = dir.script("linear", &script)?;
    let config = LinearConfig::new("ENG".to_owned())?.with_assignee_id("user-1".to_owned())?;
    let transport = LinearCliTransport::with_binary(binary, Duration::from_secs(2));
    let pass = digest_linear(
        &config,
        None,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
        &transport,
    )?;
    assert!(!pass.result.is_partial());
    assert_eq!(pass.result.tickets().len(), 26);
    assert_eq!(pass.result.api_consumption().consumed(), 2);
    Ok(())
}
