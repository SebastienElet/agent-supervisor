use std::{
    fs,
    time::{Duration, Instant},
};

use agent_supervisor_process::herdr::{AgentStatus, HerdrError, HerdrSnapshotReader};

use super::support::{
    ERROR_FIXTURE, NO_AGENTS_FIXTURE, TempDir, TestResult, sample_agent, write_executable,
};

#[test]
fn reader_reports_explicit_errors_for_empty_truncated_error_and_nonzero_exit() -> TestResult {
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
fn reader_enforces_timeout_output_limit_and_config_validation() -> TestResult {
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
fn recent_agent_output_reads_raw_text_for_the_bound_pane() -> TestResult {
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
fn recent_agent_output_rejects_bad_utf8_oversize_and_timeouts() -> TestResult {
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
