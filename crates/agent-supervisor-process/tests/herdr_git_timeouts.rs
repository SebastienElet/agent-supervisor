use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use agent_supervisor_domain::{AgentStatus, ErrorCode, HerdrId, PartialErrorScope};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, HerdrSnapshotReader};
use serde_json::{Value, json};

#[path = "../../../tests/support/mod.rs"]
mod support;

const MIXED_FIXTURE: &str =
    include_str!("../../../tests/fixtures/herdr/snapshot_mixed_statuses.json");

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-herdr-git-timeout-{label}-{pid}-{seq}"
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_snapshot_herdr(dir: &Path, payload: &Value) -> Result<PathBuf, Box<dyn Error>> {
    let fixture = dir.join("snapshot.json");
    fs::write(&fixture, serde_json::to_vec(payload)?)?;
    let fake_herdr = dir.join("herdr");
    support::write_executable(
        &fake_herdr,
        &format!("#!/bin/sh\n/bin/cat '{}'\n", fixture.display()),
    )?;
    Ok(fake_herdr)
}

fn two_workspace_payload(ws1: &Path, ws2: &Path) -> Result<Value, Box<dyn Error>> {
    let mut raw: Value = serde_json::from_str(MIXED_FIXTURE)?;
    *raw.pointer_mut("/result/snapshot/workspaces/0/worktree/checkout_path")
        .ok_or("checkout path 0")? = json!(ws1);
    *raw.pointer_mut("/result/snapshot/workspaces/1/worktree/checkout_path")
        .ok_or("checkout path 1")? = json!(ws2);
    Ok(raw)
}

fn multi_workspace_payload(checkouts: &[PathBuf]) -> Value {
    let mut workspaces = Vec::new();
    let mut tabs = Vec::new();
    let mut panes = Vec::new();
    let mut agents = Vec::new();
    for (idx, checkout) in checkouts.iter().enumerate() {
        let num = idx + 1;
        let ws_id = format!("w{num}");
        let tab_id = format!("w{num}:t1");
        let pane_id = format!("w{num}:p1");
        let term_id = format!("term_{num:04}");
        workspaces.push(json!({
            "workspace_id": ws_id,
            "number": num,
            "label": format!("workspace-{num}"),
            "focused": idx == 0,
            "pane_count": 1,
            "tab_count": 1,
            "active_tab_id": tab_id,
            "agent_status": "working",
            "worktree": {
                "checkout_path": checkout,
                "is_linked_worktree": true,
                "repo_key": checkout.join(".git"),
                "repo_name": format!("repo-{num}"),
                "repo_root": checkout
            }
        }));
        tabs.push(json!({
            "tab_id": tab_id,
            "workspace_id": ws_id,
            "number": 1,
            "label": "tab-1",
            "focused": idx == 0,
            "pane_count": 1,
            "agent_status": "working"
        }));
        panes.push(json!({
            "pane_id": pane_id,
            "terminal_id": term_id,
            "workspace_id": ws_id,
            "tab_id": tab_id,
            "focused": idx == 0,
            "agent": "codex",
            "agent_status": "working",
            "revision": 1
        }));
        agents.push(json!({
            "terminal_id": term_id,
            "workspace_id": ws_id,
            "tab_id": tab_id,
            "pane_id": pane_id,
            "agent": "codex",
            "agent_status": "working",
            "focused": idx == 0,
            "revision": 1,
            "state_change_seq": 1
        }));
    }
    json!({
        "id": "cli:api:snapshot",
        "result": {
            "type": "session_snapshot",
            "snapshot": {
                "version": "0.9.5",
                "protocol": 22,
                "focused_workspace_id": "w1",
                "focused_tab_id": "w1:t1",
                "focused_pane_id": "w1:p1",
                "workspaces": workspaces,
                "tabs": tabs,
                "panes": panes,
                "layouts": [],
                "agents": agents
            }
        }
    })
}

#[test]
fn reproduction_slow_git_read_on_one_workspace_does_not_discard_snapshot()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("repro")?;
    let ws1 = tmp.path().join("ws1");
    let ws2 = tmp.path().join("ws2");
    fs::create_dir(&ws1)?;
    fs::create_dir(&ws2)?;

    let fake_herdr = write_snapshot_herdr(tmp.path(), &two_workspace_payload(&ws1, &ws2)?)?;
    let fake_bin = tmp.path().join("bin");
    fs::create_dir(&fake_bin)?;
    let fake_git = fake_bin.join("git");
    support::write_executable(
        &fake_git,
        &format!(
            r#"#!/bin/sh
set -eu
checkout=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -C) checkout="$2"; shift 2 ;;
        config)
            if [ "$checkout" = "{ws2}" ]; then
                sleep 1.2
            fi
            printf 'https://github.com/acme-corp/service.git\n'
            exit 0
            ;;
        symbolic-ref)
            if [ "$checkout" = "{ws1}" ]; then
                printf 'issue-11-fast\n'
            else
                printf 'issue-22-slow\n'
            fi
            exit 0
            ;;
        *) shift ;;
    esac
done
exit 1
"#,
            ws1 = ws1.display(),
            ws2 = ws2.display(),
        ),
    )?;

    let original_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{original_path}", fake_bin.display());
    let output = std::process::Command::new(std::env::current_exe()?)
        .arg("--exact")
        .arg("reproduction_child_check")
        .env("PATH", test_path)
        .env("HERDR_REPRO_PROGRAM", &fake_herdr)
        .output()?;
    assert!(
        output.status.success(),
        "expected snapshot to remain usable; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(())
}

#[test]
fn reproduction_child_check() -> Result<(), Box<dyn Error>> {
    let Ok(program) = std::env::var("HERDR_REPRO_PROGRAM") else {
        return Ok(());
    };
    let reader = HerdrSnapshotReader::with_program(program);
    let (snapshot, worktrees) = reader.read_snapshot_with_worktrees()?;
    assert_eq!(worktrees.len(), 2);
    assert!(snapshot.partial_errors().is_empty());
    assert!(
        snapshot.unresolved_workspaces().is_empty(),
        "expected empty unresolved_workspaces, got {:?}, partial_errors: {:?}",
        snapshot.unresolved_workspaces(),
        snapshot.partial_errors()
    );
    assert_eq!(
        snapshot
            .active_issue_sessions()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec!["acme-corp/service#11", "acme-corp/service#22"]
    );
    Ok(())
}

#[test]
fn delayed_git_read_that_recovers_within_budget_yields_complete_snapshot()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("transient-recover")?;
    let ws1 = tmp.path().join("ws1");
    let ws2 = tmp.path().join("ws2");
    fs::create_dir(&ws1)?;
    fs::create_dir(&ws2)?;

    let fake_herdr = write_snapshot_herdr(tmp.path(), &two_workspace_payload(&ws1, &ws2)?)?;
    let marker = tmp.path().join("ws2_once");
    let fake_git = tmp.path().join("fake-git");
    support::write_executable(
        &fake_git,
        &format!(
            r#"#!/bin/sh
set -eu
checkout=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -C) checkout="$2"; shift 2 ;;
        config)
            if [ "$checkout" = "{ws2}" ] && [ ! -f "{marker}" ]; then
                : > "{marker}"
                exec sleep 2
            fi
            printf 'https://github.com/acme-corp/service.git\n'
            exit 0
            ;;
        symbolic-ref)
            if [ "$checkout" = "{ws1}" ]; then
                printf 'issue-11-fast\n'
            else
                printf 'issue-22-recovered\n'
            fi
            exit 0
            ;;
        *) shift ;;
    esac
done
exit 1
"#,
            ws1 = ws1.display(),
            ws2 = ws2.display(),
            marker = marker.display(),
        ),
    )?;

    let reader = HerdrSnapshotReader::with_program(&fake_herdr)
        .with_git_program(&fake_git)
        .with_git_command_timeout(Duration::from_millis(350))?
        .with_git_deadline(Duration::from_secs(3))?;
    let (snapshot, worktrees) = reader.read_snapshot_with_worktrees()?;

    assert!(
        snapshot.unresolved_workspaces().is_empty(),
        "expected empty unresolved_workspaces, got {:?}, partial_errors: {:?}",
        snapshot.unresolved_workspaces(),
        snapshot.partial_errors()
    );
    assert!(snapshot.partial_errors().is_empty());
    assert_eq!(worktrees.len(), 2);
    assert_eq!(
        snapshot
            .active_issue_sessions()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec!["acme-corp/service#11", "acme-corp/service#22"]
    );
    Ok(())
}

#[test]
fn bounded_parallel_reads_complete_many_workspaces_within_overall_budget()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("parallel-budget")?;
    let mut checkouts = Vec::new();
    for idx in 1..=8 {
        let path = tmp.path().join(format!("ws{idx}"));
        fs::create_dir(&path)?;
        checkouts.push(path);
    }

    let fake_herdr = write_snapshot_herdr(tmp.path(), &multi_workspace_payload(&checkouts))?;
    let fake_git = tmp.path().join("fake-git");
    support::write_executable(
        &fake_git,
        r#"#!/bin/sh
set -eu
checkout=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -C) checkout="$2"; shift 2 ;;
        config)
            sleep 0.15
            printf 'https://github.com/acme-corp/service.git\n'
            exit 0
            ;;
        symbolic-ref)
            sleep 0.15
            base=$(basename "$checkout")
            num=${base#ws}
            printf 'issue-%s-parallel\n' "$num"
            exit 0
            ;;
        *) shift ;;
    esac
done
exit 1
"#,
    )?;

    let reader = HerdrSnapshotReader::with_program(&fake_herdr)
        .with_git_program(&fake_git)
        .with_git_command_timeout(Duration::from_millis(800))?
        .with_git_deadline(Duration::from_millis(2200))?;
    let started = Instant::now();
    let (snapshot, worktrees) = reader.read_snapshot_with_worktrees()?;
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_millis(2200),
        "bounded parallel reads exceeded budget: {elapsed:?}"
    );
    assert!(
        snapshot.unresolved_workspaces().is_empty(),
        "expected empty unresolved_workspaces, got {:?}, partial_errors: {:?}",
        snapshot.unresolved_workspaces(),
        snapshot.partial_errors()
    );
    assert!(snapshot.partial_errors().is_empty());
    assert_eq!(worktrees.len(), 8);
    assert_eq!(snapshot.active_issue_sessions().len(), 8);
    Ok(())
}

#[test]
fn persistently_slow_and_failing_git_reads_preserve_other_workspaces_and_mark_affected_unknown()
-> Result<(), Box<dyn Error>> {
    assert_partial_failure_isolation("slow", "exec sleep 5", "herdr_git_command_timeout")?;
    assert_partial_failure_isolation(
        "exit_error",
        "echo 'permission denied' >&2; exit 2",
        "herdr_git_metadata_failed",
    )?;
    Ok(())
}

fn assert_partial_failure_isolation(
    failure_mode: &str,
    ws2_action: &str,
    expected_code: &str,
) -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new(&format!("partial-{failure_mode}"))?;
    let ws1 = tmp.path().join("ws1");
    let ws2 = tmp.path().join("ws2");
    fs::create_dir(&ws1)?;
    fs::create_dir(&ws2)?;

    let mut payload = two_workspace_payload(&ws1, &ws2)?;
    *payload
        .pointer_mut("/result/snapshot/workspaces/1/agent_status")
        .ok_or("ws2 status")? = json!("done");
    let fake_herdr = write_snapshot_herdr(tmp.path(), &payload)?;
    let fake_git = tmp.path().join("fake-git");
    support::write_executable(
        &fake_git,
        &format!(
            r#"#!/bin/sh
set -eu
checkout=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -C) checkout="$2"; shift 2 ;;
        config)
            if [ "$checkout" = "{ws2}" ]; then
                {ws2_action}
            fi
            printf 'https://github.com/acme-corp/service.git\n'
            exit 0
            ;;
        symbolic-ref)
            printf 'issue-11-healthy\n'
            exit 0
            ;;
        *) shift ;;
    esac
done
exit 1
"#,
            ws2 = ws2.display(),
        ),
    )?;

    let reader = HerdrSnapshotReader::with_program(&fake_herdr)
        .with_git_program(&fake_git)
        .with_git_command_timeout(Duration::from_millis(350))?
        .with_git_deadline(Duration::from_secs(3))?;
    let (snapshot, worktrees) = reader.read_snapshot_with_worktrees()?;

    assert_eq!(snapshot.active_issue_sessions().len(), 1);
    assert_eq!(
        snapshot
            .active_issue_sessions()
            .first()
            .map(ToString::to_string)
            .as_deref(),
        Some("acme-corp/service#11")
    );
    let w1_agent = snapshot
        .agent_by_terminal(&HerdrId::parse("term_0001")?)
        .ok_or("term_0001")?;
    assert_eq!(w1_agent.status(), AgentStatus::Blocked);
    assert_eq!(
        w1_agent.repository().map(ToString::to_string).as_deref(),
        Some("acme-corp/service")
    );

    assert_w2_marked_unknown(&snapshot, &worktrees, expected_code, &ws1, &ws2)?;
    Ok(())
}

fn assert_w2_marked_unknown(
    snapshot: &HerdrSnapshot,
    worktrees: &[agent_supervisor_process::herdr::ActiveWorktree],
    expected_code: &str,
    ws1: &Path,
    ws2: &Path,
) -> Result<(), Box<dyn Error>> {
    let w2_id = HerdrId::parse("w2")?;
    assert_eq!(
        snapshot.unresolved_workspaces(),
        std::slice::from_ref(&w2_id)
    );
    for terminal in ["term_0004", "term_0005", "term_0006"] {
        let agent = snapshot
            .agent_by_terminal(&HerdrId::parse(terminal)?)
            .ok_or("w2 agent")?;
        assert_eq!(agent.status(), AgentStatus::Unknown);
        assert!(agent.repository().is_none());
        assert!(agent.issue_key().is_none());
    }
    assert_eq!(snapshot.counters().unknown(), 3);
    assert_eq!(snapshot.counters().working(), 0);
    assert_eq!(snapshot.counters().idle(), 0);

    let w2_worktree = worktrees
        .iter()
        .find(|worktree| worktree.workspace_id == w2_id)
        .ok_or("w2 must remain present in active_worktrees as unknown")?;
    assert_eq!(w2_worktree.agent_status, AgentStatus::Unknown);
    assert!(w2_worktree.repository.is_none());
    assert!(w2_worktree.issue_key.is_none());

    assert_eq!(snapshot.partial_errors().len(), 1);
    let partial = snapshot.partial_errors().first().ok_or("partial error")?;
    assert_eq!(
        partial.scope(),
        &PartialErrorScope::HerdrWorkspace {
            workspace_id: w2_id,
        }
    );
    assert_eq!(partial.code().map(ErrorCode::as_str), Some(expected_code));

    let serialized = serde_json::to_string(snapshot)?;
    assert!(!serialized.contains(ws1.to_str().ok_or("ws1")?));
    assert!(!serialized.contains(ws2.to_str().ok_or("ws2")?));
    let round_tripped: HerdrSnapshot = serde_json::from_str(&serialized)?;
    assert_eq!(&round_tripped, snapshot);
    Ok(())
}

#[test]
fn timeout_errors_distinguish_herdr_api_git_command_and_overall_git_deadline()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("distinct-timeouts")?;

    assert!(matches!(
        HerdrSnapshotReader::new().with_git_command_timeout(Duration::ZERO),
        Err(HerdrError::InvalidConfig {
            field: "git_command_timeout",
            ..
        })
    ));
    assert!(matches!(
        HerdrSnapshotReader::new().with_git_deadline(Duration::ZERO),
        Err(HerdrError::InvalidConfig {
            field: "git_deadline",
            ..
        })
    ));

    let api_msg = observe_api_timeout_message(tmp.path())?;
    let cmd_msg = observe_git_command_timeout_message(tmp.path())?;
    let deadline_msg = observe_git_deadline_message(tmp.path())?;

    assert_ne!(api_msg, cmd_msg);
    assert_ne!(api_msg, deadline_msg);
    assert_ne!(cmd_msg, deadline_msg);
    Ok(())
}

fn observe_api_timeout_message(dir: &Path) -> Result<String, Box<dyn Error>> {
    let slow_herdr = dir.join("slow-herdr");
    support::write_executable(&slow_herdr, "#!/bin/sh\nexec sleep 5\n")?;
    let api_timeout = Duration::from_millis(120);
    let api_err = HerdrSnapshotReader::with_program(&slow_herdr)
        .with_timeout(api_timeout)?
        .read_snapshot_with_worktrees()
        .err()
        .ok_or("expected herdr API timeout")?;
    assert!(matches!(
        api_err,
        HerdrError::TimedOut { timeout } if timeout == api_timeout
    ));
    let api_msg = api_err.to_string();
    assert!(
        api_msg.contains("herdr api snapshot timed out"),
        "{api_msg}"
    );
    assert!(api_msg.contains("120ms"), "{api_msg}");
    Ok(api_msg)
}

fn observe_git_command_timeout_message(dir: &Path) -> Result<String, Box<dyn Error>> {
    let ws1 = dir.join("ws1");
    let ws2 = dir.join("ws2");
    fs::create_dir(&ws1)?;
    fs::create_dir(&ws2)?;
    let fast_herdr = write_snapshot_herdr(dir, &two_workspace_payload(&ws1, &ws2)?)?;
    let slow_cmd_git = dir.join("slow-cmd-git");
    support::write_executable(
        &slow_cmd_git,
        &format!(
            r#"#!/bin/sh
set -eu
checkout=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -C) checkout="$2"; shift 2 ;;
        config)
            if [ "$checkout" = "{ws2}" ]; then
                exec sleep 5
            fi
            printf 'https://github.com/acme-corp/service.git\n'
            exit 0
            ;;
        symbolic-ref)
            printf 'issue-11-ok\n'
            exit 0
            ;;
        *) shift ;;
    esac
done
exit 1
"#,
            ws2 = ws2.display(),
        ),
    )?;
    let (cmd_snapshot, _) = HerdrSnapshotReader::with_program(&fast_herdr)
        .with_git_program(&slow_cmd_git)
        .with_git_command_timeout(Duration::from_millis(350))?
        .with_git_deadline(Duration::from_secs(3))?
        .read_snapshot_with_worktrees()?;
    let cmd_partial = cmd_snapshot
        .partial_errors()
        .first()
        .ok_or("expected per-command timeout partial error")?;
    assert_eq!(
        cmd_partial.code().map(ErrorCode::as_str),
        Some("herdr_git_command_timeout")
    );
    let cmd_msg = cmd_partial.message().as_str().to_owned();
    assert!(cmd_msg.contains("git command"), "{cmd_msg}");
    assert!(cmd_msg.contains("350ms"), "{cmd_msg}");
    assert!(!cmd_msg.contains("herdr api snapshot"), "{cmd_msg}");
    Ok(cmd_msg)
}

fn observe_git_deadline_message(dir: &Path) -> Result<String, Box<dyn Error>> {
    let mut deadline_checkouts = Vec::new();
    for idx in 1..=8 {
        let checkout = dir.join(format!("dl-ws{idx}"));
        fs::create_dir(&checkout)?;
        deadline_checkouts.push(checkout);
    }
    let multi_herdr = dir.join("multi-herdr");
    let multi_fixture = dir.join("multi-snapshot.json");
    fs::write(
        &multi_fixture,
        serde_json::to_vec(&multi_workspace_payload(&deadline_checkouts))?,
    )?;
    support::write_executable(
        &multi_herdr,
        &format!("#!/bin/sh\n/bin/cat '{}'\n", multi_fixture.display()),
    )?;
    let steady_slow_git = dir.join("steady-slow-git");
    support::write_executable(
        &steady_slow_git,
        r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    case "$1" in
        config)
            sleep 0.35
            printf 'https://github.com/acme-corp/service.git\n'
            exit 0
            ;;
        symbolic-ref)
            sleep 0.35
            printf 'issue-1-ok\n'
            exit 0
            ;;
        *) shift ;;
    esac
done
exit 1
"#,
    )?;
    let (deadline_snapshot, _) = HerdrSnapshotReader::with_program(&multi_herdr)
        .with_git_program(&steady_slow_git)
        .with_git_command_timeout(Duration::from_millis(1200))?
        .with_git_deadline(Duration::from_millis(650))?
        .read_snapshot_with_worktrees()?;
    let deadline_partial = deadline_snapshot
        .partial_errors()
        .iter()
        .find(|err| err.code().map(ErrorCode::as_str) == Some("herdr_git_deadline_exceeded"))
        .ok_or("expected overall git deadline partial error")?;
    let deadline_msg = deadline_partial.message().as_str().to_owned();
    assert!(deadline_msg.contains("overall deadline"), "{deadline_msg}");
    assert!(deadline_msg.contains("650ms"), "{deadline_msg}");
    assert!(
        !deadline_msg.contains("herdr api snapshot"),
        "{deadline_msg}"
    );
    Ok(deadline_msg)
}
