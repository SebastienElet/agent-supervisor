use super::*;

#[test]
fn staged_write_leaves_previous_state_intact_until_commit_and_cleans_up_on_abort()
-> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("staged-write")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock acquisition".into());
    };

    let state_v1 = sample_large_state(RunMode::Live, "2026-12-15T14:00:00Z", "v1", 5)?;
    let state_v2 = sample_large_state(RunMode::Live, "2026-12-15T14:05:00Z", "v2", 5)?;
    lock.save_state(&state_v1)?;

    let staged = lock.stage_state(&state_v2)?;
    let temp_path = staged.temp_path().to_path_buf();
    assert_eq!(temp_path.parent(), store.paths().state_file().parent());
    assert!(temp_path.exists());
    assert_eq!(store.load_state()?, Some(state_v1.clone()));

    staged.abort()?;
    assert!(!temp_path.exists());
    assert_eq!(store.load_state()?, Some(state_v1));

    let staged_commit = lock.stage_state(&state_v2)?;
    let commit_temp_path = staged_commit.temp_path().to_path_buf();
    staged_commit.commit()?;
    assert!(!commit_temp_path.exists());
    assert_eq!(store.load_state()?, Some(state_v2));

    lock.release()?;
    Ok(())
}

#[test]
fn two_concurrent_processes_second_exits_without_mutating_state() -> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("concurrent-lock")?;
    let store = StateStore::new(temp.path(), RunMode::Live);

    let RunLockAcquisition::Acquired(local_lock) = store.try_acquire_run_lock()? else {
        return Err("expected initial local lock".into());
    };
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

#[test]
fn killed_process_mid_write_leaves_state_intact_and_releases_orphan_lock()
-> Result<(), Box<dyn Error>> {
    let temp_a = TempTestDir::new("kill-before-commit")?;
    let store_a = StateStore::new(temp_a.path(), RunMode::Live);
    let initial = sample_large_state(RunMode::Live, "2026-12-15T14:00:00Z", "initial", 10)?;
    {
        let RunLockAcquisition::Acquired(lock) = store_a.try_acquire_run_lock()? else {
            return Err("expected initial lock".into());
        };
        lock.save_state(&initial)?;
        lock.release()?;
    }

    let truncated_tmp = temp_a.path().join(".state.json.tmp.999999.0");
    fs::write(&truncated_tmp, b"{\"schema_version\": 1, \"mode\":")?;

    let mut staged_child = spawn_helper(
        "store::helper_stage_and_wait_for_kill",
        "stage_then_wait",
        temp_a.path(),
        RunMode::Live,
    )?;
    let stdout = staged_child
        .as_mut()?
        .stdout
        .take()
        .ok_or("missing staged_child stdout")?;
    let mut reader = BufReader::new(stdout);
    let staged_temp_str = wait_for_marker(&mut reader, "STAGED:")?;
    let staged_temp_path = PathBuf::from(&staged_temp_str);
    assert!(
        staged_temp_path.exists(),
        "expected staged temp file `{staged_temp_str}` to exist before kill"
    );
    assert!(!truncated_tmp.exists());

    let mut raw_child = staged_child.take()?;
    raw_child.kill()?;
    let kill_status = raw_child.wait()?;
    assert!(!kill_status.success(), "expected killed child status");

    assert_eq!(store_a.load_state()?, Some(initial));

    let RunLockAcquisition::Acquired(recovery_lock) = store_a.try_acquire_run_lock()? else {
        return Err("expected immediate recovery of orphan lock after SIGKILL".into());
    };
    assert!(
        !staged_temp_path.exists(),
        "expected stale temp file `{staged_temp_str}` to be cleaned up on lock recovery"
    );
    let recovered = sample_large_state(RunMode::Live, "2026-12-15T14:10:00Z", "recovered", 10)?;
    recovery_lock.save_state(&recovered)?;
    recovery_lock.release()?;
    assert_eq!(store_a.load_state()?, Some(recovered));

    let state_a = sample_large_state(RunMode::Live, "2026-12-15T14:20:00Z", "loop-a", 120)?;
    let state_b = sample_large_state(RunMode::Live, "2026-12-15T14:21:00Z", "loop-b", 120)?;
    for round in 0..4_u8 {
        let temp_b = TempTestDir::new(&format!("kill-loop-{round}"))?;
        let store_b = StateStore::new(temp_b.path(), RunMode::Live);

        let mut writer = spawn_helper(
            "store::helper_continuous_atomic_writer",
            "write_loop",
            temp_b.path(),
            RunMode::Live,
        )?;
        let writer_stdout = writer
            .as_mut()?
            .stdout
            .take()
            .ok_or("missing writer stdout")?;
        let mut writer_reader = BufReader::new(writer_stdout);
        let _ = wait_for_marker(&mut writer_reader, "WRITING")?;

        thread::sleep(Duration::from_millis(8));
        let mut raw_writer = writer.take()?;
        raw_writer.kill()?;
        let _ = raw_writer.wait()?;

        let loaded = store_b
            .load_state()?
            .ok_or("expected valid state.json after SIGKILL during write loop")?;
        assert!(
            loaded == state_a || loaded == state_b,
            "state.json after SIGKILL must equal complete state_a or state_b"
        );

        let RunLockAcquisition::Acquired(lock_after_kill) = store_b.try_acquire_run_lock()? else {
            return Err("expected orphan lock recovery after write-loop SIGKILL".into());
        };
        lock_after_kill.release()?;
    }

    Ok(())
}

#[test]
fn provider_circuits_round_trip_atomically_and_reject_corrupt_persisted_state()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::{CircuitStatus, ProviderCircuit, SafeErrorClass};

    let dir = TempTestDir::new("provider-circuits")?;
    let store = StateStore::new(dir.path(), RunMode::Live);
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let mut circuit = ProviderCircuit::default();
    circuit.record_infrastructure_failure(&t0, SafeErrorClass::ProviderOutage, 1, 300)?;
    state
        .planning_mut()
        .provider_circuits
        .insert("local".to_owned(), circuit.clone());

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock".into());
    };
    lock.save_state(&state)?;
    lock.release()?;

    let reloaded = store.load_state()?.ok_or("expected persisted state")?;
    assert_eq!(
        reloaded.planning().provider_circuits.get("local"),
        Some(&circuit)
    );

    let mut corrupt = serde_json::to_value(&reloaded)?;
    corrupt
        .pointer_mut("/planning/provider_circuits/local")
        .ok_or("circuit")?
        .as_object_mut()
        .ok_or("object")?
        .remove("cooldown_until");
    assert!(serde_json::from_value::<MachineState>(corrupt).is_err());

    let mut bad_half_open = serde_json::to_value(&reloaded)?;
    let entry = bad_half_open
        .pointer_mut("/planning/provider_circuits/local")
        .ok_or("circuit")?
        .as_object_mut()
        .ok_or("object")?;
    entry.insert(
        "status".to_owned(),
        serde_json::json!(CircuitStatus::HalfOpen),
    );
    assert!(serde_json::from_value::<MachineState>(bad_half_open).is_err());
    Ok(())
}
