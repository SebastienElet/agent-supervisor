use super::*;

#[test]
fn normalized_herdr_snapshot_rejects_bad_schema_counters_and_unknown_fields()
-> Result<(), Box<dyn Error>> {
    let agent = sample_agent("term_1", "w1:p1", AgentStatus::Working)?;
    let protocol = NonZeroU32::new(22).ok_or("protocol must be non-zero")?;

    let wrong_schema = HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: 2,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: SnapshotCounters {
            workspaces: 1,
            tabs: 1,
            panes: 1,
            agents: 1,
            idle: 0,
            working: 1,
            blocked: 0,
            done: 0,
            unknown: 0,
        },
        agents: vec![agent.clone()],
    });
    assert!(matches!(
        wrong_schema,
        Err(ValidationError::UnsupportedSchemaVersion {
            found: 2,
            expected: SCHEMA_VERSION,
        })
    ));

    let bad_counters = HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: SnapshotCounters {
            workspaces: 1,
            tabs: 1,
            panes: 1,
            agents: 1,
            idle: 1,
            working: 0,
            blocked: 0,
            done: 0,
            unknown: 0,
        },
        agents: vec![agent.clone()],
    });
    assert!(matches!(
        bad_counters,
        Err(ValidationError::InvalidCombination { .. })
    ));

    let small_topology = HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: SnapshotCounters {
            workspaces: 0,
            tabs: 1,
            panes: 1,
            agents: 1,
            idle: 0,
            working: 1,
            blocked: 0,
            done: 0,
            unknown: 0,
        },
        agents: vec![agent],
    });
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
fn normalized_herdr_snapshot_rejects_duplicate_terminal_and_pane_ids() -> Result<(), Box<dyn Error>>
{
    let protocol = NonZeroU32::new(22).ok_or("protocol must be non-zero")?;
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

    let dup_terminal = HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: two_working,
        agents: vec![
            sample_agent("term_1", "w1:p1", AgentStatus::Working)?,
            sample_agent("term_1", "w1:p2", AgentStatus::Working)?,
        ],
    });
    assert!(matches!(
        dup_terminal,
        Err(ValidationError::DuplicateIdentifier {
            kind: "terminal",
            ..
        })
    ));

    let dup_pane = HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: two_working,
        agents: vec![
            sample_agent("term_1", "w1:p1", AgentStatus::Working)?,
            sample_agent("term_2", "w1:p1", AgentStatus::Working)?,
        ],
    });
    assert!(matches!(
        dup_pane,
        Err(ValidationError::DuplicateIdentifier { kind: "pane", .. })
    ));

    Ok(())
}

#[test]
fn replacing_stub_does_not_execute_an_inode_still_open_for_writing() -> Result<(), Box<dyn Error>> {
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
fn failed_stub_publication_preserves_destination_and_removes_staging() -> Result<(), Box<dyn Error>>
{
    let dir = TempDir::new("failed-stub")?;
    let destination = dir.path().join("existing-directory");
    fs::create_dir(&destination)?;
    let existing = destination.join("keep");
    fs::write(&existing, "unchanged")?;

    assert!(support::write_executable(&destination, "#!/bin/sh\nexit 0\n").is_err());
    assert_eq!(fs::read_to_string(existing)?, "unchanged");
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    assert_eq!(fs::read_dir(destination)?.count(), 1);
    Ok(())
}

#[test]
fn reader_invokes_only_api_snapshot_and_reads_recorded_output() -> Result<(), Box<dyn Error>> {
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

#[test]
fn reader_reports_explicit_errors_for_empty_truncated_error_and_nonzero_exit()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("failures")?;

    let empty_stub = write_executable(dir.path(), "empty", "#!/bin/sh\nexit 0\n")?;
    assert!(matches!(
        HerdrSnapshotReader::with_program(&empty_stub).read_snapshot(),
        Err(HerdrError::EmptySnapshot)
    ));

    let truncated_stub = write_executable(
        dir.path(),
        "truncated",
        "#!/bin/sh\nprintf '{\"id\":\"cli:api:snapshot\",\"result\":{'\nexit 0\n",
    )?;
    assert!(matches!(
        HerdrSnapshotReader::with_program(&truncated_stub).read_snapshot(),
        Err(HerdrError::InvalidJson(_))
    ));

    let error_file = dir.path().join("error.json");
    fs::write(&error_file, ERROR_FIXTURE)?;
    let api_err_stub = write_executable(
        dir.path(),
        "api-error",
        &format!("#!/bin/sh\ncat '{}'\nexit 0\n", error_file.display()),
    )?;
    assert!(matches!(
        HerdrSnapshotReader::with_program(&api_err_stub).read_snapshot(),
        Err(HerdrError::ApiError { ref code, .. }) if code == "server_unavailable"
    ));

    let api_err_nonzero = write_executable(
        dir.path(),
        "api-error-nonzero",
        &format!("#!/bin/sh\ncat '{}'\nexit 1\n", error_file.display()),
    )?;
    assert!(matches!(
        HerdrSnapshotReader::with_program(&api_err_nonzero).read_snapshot(),
        Err(HerdrError::ApiError { ref code, .. }) if code == "server_unavailable"
    ));

    let fail_stub = write_executable(
        dir.path(),
        "fail",
        "#!/bin/sh\necho 'socket not found' >&2\nexit 7\n",
    )?;
    assert!(matches!(
        HerdrSnapshotReader::with_program(&fail_stub).read_snapshot(),
        Err(HerdrError::CommandFailed {
            status_code: Some(7),
            ref stderr,
        }) if stderr.contains("socket not found")
    ));

    let missing = dir.path().join("does-not-exist");
    assert!(matches!(
        HerdrSnapshotReader::with_program(&missing).read_snapshot(),
        Err(HerdrError::SpawnFailed { .. })
    ));

    Ok(())
}

#[test]
fn reader_enforces_timeout_output_limit_and_config_validation() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("bounds")?;

    assert!(matches!(
        HerdrSnapshotReader::new().with_timeout(Duration::ZERO),
        Err(HerdrError::InvalidConfig {
            field: "timeout",
            ..
        })
    ));
    assert!(matches!(
        HerdrSnapshotReader::new().with_max_output_bytes(0),
        Err(HerdrError::InvalidConfig {
            field: "max_output_bytes",
            ..
        })
    ));

    let exact_file = dir.path().join("no_agents.json");
    fs::write(&exact_file, NO_AGENTS_FIXTURE)?;
    let exact_len = NO_AGENTS_FIXTURE.len();
    let exact_stub = write_executable(
        dir.path(),
        "exact",
        &format!("#!/bin/sh\ncat '{}'\n", exact_file.display()),
    )?;
    let exact_reader =
        HerdrSnapshotReader::with_program(&exact_stub).with_max_output_bytes(exact_len)?;
    assert_eq!(exact_reader.max_output_bytes(), exact_len);
    assert_eq!(exact_reader.read_snapshot()?.counters().agents(), 0);
    let one_short_reader =
        HerdrSnapshotReader::with_program(&exact_stub).with_max_output_bytes(exact_len - 1)?;
    assert!(matches!(
        one_short_reader.read_snapshot(),
        Err(HerdrError::OutputTooLarge { limit }) if limit == exact_len - 1
    ));

    let big_stub = write_executable(
        dir.path(),
        "oversized",
        "#!/bin/sh\ndd if=/dev/zero bs=1024 count=8 2>/dev/null | tr '\\0' 'a'\n",
    )?;
    let bounded_reader = HerdrSnapshotReader::with_program(&big_stub).with_max_output_bytes(512)?;
    assert!(matches!(
        bounded_reader.read_snapshot(),
        Err(HerdrError::OutputTooLarge { limit: 512 })
    ));

    let slow_stub = write_executable(dir.path(), "slow", "#!/bin/sh\nexec sleep 10\n")?;
    let timeout = Duration::from_millis(120);
    let fast_timeout_reader =
        HerdrSnapshotReader::with_program(&slow_stub).with_timeout(timeout)?;
    assert_eq!(fast_timeout_reader.timeout(), timeout);
    let started = Instant::now();
    let result = fast_timeout_reader.read_snapshot();
    let elapsed = started.elapsed();
    assert!(matches!(
        result,
        Err(HerdrError::TimedOut { timeout: actual }) if actual == timeout
    ));
    assert!(
        elapsed < Duration::from_secs(2),
        "timed-out child wait took too long: {elapsed:?}"
    );

    Ok(())
}

#[test]
fn recent_agent_output_reads_raw_text_for_the_bound_pane() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("pane-read")?;
    let agent = sample_agent("term_1", "w1:p1", AgentStatus::Idle)?;
    let output = "⏺ Which option should I use?\n";
    for (name, exit_status, expected) in [("ok", 0, Some(output)), ("read-failed", 1, None)] {
        let program = write_executable(
            dir.path(),
            name,
            &format!(
                "#!/bin/sh\n[ \"$*\" = 'pane read w1:p1 --source recent-unwrapped --lines 500 --format text' ] || exit 3\ncat <<'TEXT'\n{output}TEXT\nexit {exit_status}\n"
            ),
        )?;
        let reader = HerdrSnapshotReader::with_program(program);
        assert_eq!(
            reader.read_recent_agent_output(&agent).as_deref(),
            expected,
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn recent_agent_output_rejects_bad_utf8_oversize_and_timeouts() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("pane-read-bounds")?;
    let agent = sample_agent("term_1", "w1:p1", AgentStatus::Idle)?;
    for (name, script, timeout) in [
        (
            "non-utf8",
            "#!/bin/sh\nprintf '\\377'\n",
            Duration::from_secs(2),
        ),
        (
            "too-large",
            "#!/bin/sh\nhead -c 65537 /dev/zero\n",
            Duration::from_secs(2),
        ),
        ("slow", "#!/bin/sh\nsleep 1\n", Duration::from_millis(50)),
    ] {
        let program = write_executable(dir.path(), name, script)?;
        let reader = HerdrSnapshotReader::with_program(program).with_timeout(timeout)?;
        assert!(reader.read_recent_agent_output(&agent).is_none(), "{name}");
    }
    Ok(())
}
