use std::error::Error;

use agent_supervisor_collect::linear::parse_response;
use agent_supervisor_domain::{AdapterId, Timestamp, Tracker};

const COMPLETE: &str = include_str!("fixtures/linear/complete.json");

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
[ "$4" = '{{"filter":{{"team":{{"key":{{"eq":"ENG"}}}}}}}}' ] || exit 2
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
            include_str!("fixtures/linear/partial_errors.json"),
            "",
            1,
        ),
        (
            "limited",
            include_str!("fixtures/linear/rate_limited.json"),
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
fn standalone_command_and_run_flags_are_usable() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let _ = dir.script(
        "linear",
        &format!("cat <<'LINEAR_RESPONSE'\n{COMPLETE}\nLINEAR_RESPONSE"),
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["digest-linear", "--team", "ENG", "--json"])
        .env("HOME", &dir.0)
        .env("PATH", format!("{}:/usr/bin:/bin", dir.0.display()))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pass: agent_supervisor_collect::linear::LinearPass =
        serde_json::from_slice(&output.stdout)?;
    assert_eq!(pass.result.tickets().len(), 1);
    let _ = dir.script(
        "herdr",
        &format!(
            "cat <<'HERDR_RESPONSE'\n{}\nHERDR_RESPONSE",
            include_str!("fixtures/herdr/snapshot_no_agents.json")
        ),
    )?;
    let _ = dir.script("codexbar", "exit 1")?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--linear-team",
            "ENG",
            "--dry-run",
            "--json",
            "--state-dir",
        ])
        .arg(&dir.0)
        .env("HOME", &dir.0)
        .env("PATH", format!("{}:/usr/bin:/bin", dir.0.display()))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: agent_supervisor_runtime::run::RunReport = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        report.status,
        agent_supervisor_runtime::run::RunStatus::BaselineInitialized
    );
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--repo",
            "owner/repo",
            "--linear-team",
            "ENG",
            "--dry-run",
        ])
        .output()?;
    assert!(!output.status.success());
    Ok(())
}

#[path = "linear/polling.rs"]
mod polling;
