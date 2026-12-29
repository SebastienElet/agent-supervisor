use super::*;

#[test]
fn two_concurrent_processes_second_exits_without_mutating_state() -> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("concurrent-lock")?;
    let store = StateStore::new(temp.path(), RunMode::Live);

    let local_lock = acquire_lock(&store)?;
    assert!(matches!(
        store.try_acquire_run_lock()?,
        RunLockAcquisition::Busy
    ));
    local_lock.release()?;

    let mut child1 = spawn_helper(
        "store::helper_hold_lock_and_save",
        "hold_lock",
        temp.path(),
        RunMode::Live,
    )?;
    let child1_stdout = child1
        .as_mut()?
        .stdout
        .take()
        .ok_or("missing child1 stdout")?;
    let mut reader1 = BufReader::new(child1_stdout);
    let child1_pid_str = wait_for_marker(&mut reader1, "LOCKED:")?;
    let saved_by_child1 = store
        .load_state()?
        .ok_or("expected child1 to have written state.json")?;
    assert_eq!(saved_by_child1.decisions().len(), 1);

    let mut child2 = spawn_helper(
        "store::helper_try_concurrent_run",
        "try_run",
        temp.path(),
        RunMode::Live,
    )?;
    let output2 = child2.take()?.wait_with_output()?;
    assert!(
        output2.status.success(),
        "child2 failed: {}",
        String::from_utf8_lossy(&output2.stderr)
    );
    let stdout2 = String::from_utf8(output2.stdout)?;
    assert!(
        stdout2.contains("MARKER:BUSY"),
        "expected child2 to observe BUSY lock, got stdout:\n{stdout2}"
    );
    assert_eq!(store.load_state()?, Some(saved_by_child1));
    let lock_metadata = fs::read_to_string(store.paths().lock_file())?;
    assert_eq!(lock_metadata.trim(), format!("pid={child1_pid_str}"));

    drop(child1.as_mut()?.stdin.take());
    let status1 = child1.take()?.wait()?;
    assert!(status1.success(), "child1 exited with {status1}");

    let mut child3 = spawn_helper(
        "store::helper_try_concurrent_run",
        "try_run",
        temp.path(),
        RunMode::Live,
    )?;
    let output3 = child3.take()?.wait_with_output()?;
    assert!(
        output3.status.success(),
        "child3 failed: {}",
        String::from_utf8_lossy(&output3.stderr)
    );
    let stdout3 = String::from_utf8(output3.stdout)?;
    assert!(
        stdout3.contains("MARKER:ACQUIRED"),
        "expected child3 to acquire lock after release, got stdout:\n{stdout3}"
    );
    let updated = store
        .load_state()?
        .ok_or("expected child3 to persist updated state")?;
    assert!(
        updated
            .active_decision(&DecisionId::parse("concurrent-runner")?)
            .is_some()
    );

    Ok(())
}
