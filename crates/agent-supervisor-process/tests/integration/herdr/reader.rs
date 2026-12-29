use std::{fs, num::NonZeroU32};

use agent_supervisor_domain::{NonEmptyText, SCHEMA_VERSION, ValidationError};
use agent_supervisor_process::herdr::{
    AgentSnapshot, AgentStatus, HerdrSnapshot, HerdrSnapshotInput, HerdrSnapshotReader,
    READ_ONLY_ARGS, SnapshotCounters, parse_snapshot_str,
};
use serde_json::{Value, json};

use crate::support as root_support;

use super::support::{
    MIXED_FIXTURE, NO_AGENTS_FIXTURE, TempDir, TestResult, sample_agent, write_executable,
};

fn build_snapshot(
    schema_version: u32,
    counters: SnapshotCounters,
    agents: Vec<AgentSnapshot>,
) -> Result<Result<HerdrSnapshot, ValidationError>, Box<dyn std::error::Error>> {
    let protocol = NonZeroU32::new(22).ok_or("protocol must be non-zero")?;
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters,
        agents,
    }))
}

#[test]
fn normalized_herdr_snapshot_rejects_bad_schema_counters_and_unknown_fields() -> TestResult {
    let agent = sample_agent("term_1", "w1:p1", AgentStatus::Working)?;
    let one_working = SnapshotCounters {
        workspaces: 1,
        tabs: 1,
        panes: 1,
        agents: 1,
        idle: 0,
        working: 1,
        blocked: 0,
        done: 0,
        unknown: 0,
    };

    let wrong_schema = build_snapshot(2, one_working, vec![agent.clone()])?;
    assert!(matches!(
        wrong_schema,
        Err(ValidationError::UnsupportedSchemaVersion {
            found: 2,
            expected: SCHEMA_VERSION,
        })
    ));

    let bad_counters = build_snapshot(
        SCHEMA_VERSION,
        SnapshotCounters {
            idle: 1,
            working: 0,
            ..one_working
        },
        vec![agent.clone()],
    )?;
    assert!(matches!(
        bad_counters,
        Err(ValidationError::InvalidCombination { .. })
    ));

    let small_topology = build_snapshot(
        SCHEMA_VERSION,
        SnapshotCounters {
            workspaces: 0,
            ..one_working
        },
        vec![agent],
    )?;
    assert!(matches!(
        small_topology,
        Err(ValidationError::InvalidCombination { .. })
    ));

    let valid = parse_snapshot_str(NO_AGENTS_FIXTURE)?;
    let mut serialized: Value = serde_json::to_value(&valid)?;
    serialized
        .as_object_mut()
        .ok_or("expected JSON object")?
        .insert("unexpected".to_owned(), json!(true));
    assert!(serde_json::from_value::<HerdrSnapshot>(serialized).is_err());

    Ok(())
}

#[test]
fn normalized_herdr_snapshot_rejects_duplicate_terminal_and_pane_ids() -> TestResult {
    let two_working = SnapshotCounters {
        workspaces: 1,
        tabs: 1,
        panes: 2,
        agents: 2,
        idle: 0,
        working: 2,
        blocked: 0,
        done: 0,
        unknown: 0,
    };

    let dup_terminal = build_snapshot(
        SCHEMA_VERSION,
        two_working,
        vec![
            sample_agent("term_1", "w1:p1", AgentStatus::Working)?,
            sample_agent("term_1", "w1:p2", AgentStatus::Working)?,
        ],
    )?;
    assert!(matches!(
        dup_terminal,
        Err(ValidationError::DuplicateIdentifier {
            kind: "terminal",
            ..
        })
    ));

    let dup_pane = build_snapshot(
        SCHEMA_VERSION,
        two_working,
        vec![
            sample_agent("term_1", "w1:p1", AgentStatus::Working)?,
            sample_agent("term_2", "w1:p1", AgentStatus::Working)?,
        ],
    )?;
    assert!(matches!(
        dup_pane,
        Err(ValidationError::DuplicateIdentifier { kind: "pane", .. })
    ));

    Ok(())
}

#[test]
fn replacing_stub_does_not_execute_an_inode_still_open_for_writing() -> TestResult {
    let dir = TempDir::new("replace-stub")?;
    let stub = write_executable(dir.path(), "stub", "#!/bin/sh\nexit 1\n")?;
    let writer = fs::OpenOptions::new().write(true).open(&stub)?;

    write_executable(dir.path(), "stub", "#!/bin/sh\nprintf 'ready'\n")?;
    let output = std::process::Command::new(&stub).output();
    assert!(
        output.as_ref().is_ok_and(|output| {
            output.status.success() && output.stdout == b"ready" && output.stderr.is_empty()
        }),
        "stub must execute while the previous inode has a writer: {output:?}"
    );
    drop(writer);
    Ok(())
}

#[test]
fn failed_stub_publication_preserves_destination_and_removes_staging() -> TestResult {
    let dir = TempDir::new("failed-stub")?;
    let destination = dir.path().join("existing-directory");
    fs::create_dir(&destination)?;
    let existing = destination.join("keep");
    fs::write(&existing, "unchanged")?;

    assert!(root_support::write_executable(&destination, "#!/bin/sh\nexit 0\n").is_err());
    assert_eq!(fs::read_to_string(existing)?, "unchanged");
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    assert_eq!(fs::read_dir(destination)?.count(), 1);
    Ok(())
}

#[test]
fn reader_invokes_only_api_snapshot_and_reads_recorded_output() -> TestResult {
    assert_eq!(READ_ONLY_ARGS, ["api", "snapshot"]);

    let dir = TempDir::new("readonly-ok")?;
    let args_log = dir.path().join("args.log");
    let fixture_file = dir.path().join("snapshot.json");
    fs::write(&fixture_file, MIXED_FIXTURE)?;

    let script = format!(
        "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$#\" > '{}'\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\" >> '{}'; done\ncat > /dev/null\ncat '{}'\n",
        args_log.display(),
        args_log.display(),
        fixture_file.display()
    );
    let stub = write_executable(dir.path(), "herdr-stub", &script)?;

    let reader = HerdrSnapshotReader::with_program(&stub);
    assert_eq!(reader.program(), stub.as_path());
    let snapshot = reader.read_snapshot()?;
    assert_eq!(snapshot.counters().agents(), 5);
    assert_eq!(snapshot.counters().working(), 1);
    assert_eq!(snapshot.counters().blocked(), 1);

    let recorded = fs::read_to_string(&args_log)?;
    let lines: Vec<&str> = recorded.lines().collect();
    assert_eq!(lines, vec!["2", "api", "snapshot"]);

    Ok(())
}
