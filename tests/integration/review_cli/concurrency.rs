use std::{
    fs,
    process::Stdio,
    time::{Duration, Instant},
};

use agent_supervisor_store::store::{RunLockAcquisition, RunMode, StateStore};

use super::{
    harness::{Harness, TestResult, assert_review_status},
    harness_tools::script,
};

#[test]
fn review_cli_releases_run_lock_during_codex_and_deduplicates_concurrent_review() -> TestResult {
    let harness = Harness::new(false)?;
    script(
        &harness.root.join("bin/codex"),
        r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$HOME/prompts"
: > "$HOME/codex-started"
i=0
while [ ! -e "$HOME/codex-release" ] && [ "$i" -lt 200 ]; do
  sleep 0.05
  i=$((i + 1))
done
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"{\"needs_fix\":false,\"changes\":\"Reviewed service\",\"caveats\":\"None\"}"}}'
printf '{"type":"turn.completed"}\n'
"#,
    )?;
    let child = harness
        .review_command("--config-dir", "trusted")?
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let started_flag = harness.root.join("agent/codex-started");
    let release_flag = harness.root.join("agent/codex-release");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !started_flag.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    if !started_flag.exists() {
        let _ = fs::write(&release_flag, "1");
        let output = child.wait_with_output()?;
        return Err(format!(
            "codex did not start in time: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    let store = StateStore::new(harness.root.join("state"), RunMode::Live);
    let lock_acquired = match store.try_acquire_run_lock()? {
        RunLockAcquisition::Acquired(lock) => {
            lock.release()?;
            true
        }
        RunLockAcquisition::Busy => false,
    };
    let concurrent = harness.run()?;
    fs::write(&release_flag, "1")?;
    let first = child.wait_with_output()?;

    assert!(lock_acquired, "RunLock must be free while CodexAgent runs");
    assert_review_status(&concurrent, "in_progress")?;
    assert_review_status(&first, "done")?;
    assert_eq!(
        fs::read_to_string(harness.root.join("agent/prompts"))?
            .matches("--sandbox read-only")
            .count(),
        1
    );
    Ok(())
}
