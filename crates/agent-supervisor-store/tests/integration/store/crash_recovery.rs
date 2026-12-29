use super::*;

#[test]
fn killed_process_mid_write_leaves_state_intact_and_releases_orphan_lock()
-> Result<(), Box<dyn Error>> {
    let temp_a = TempTestDir::new("kill-before-commit")?;
    let store_a = StateStore::new(temp_a.path(), RunMode::Live);
    let initial = sample_large_state(RunMode::Live, "2026-12-15T14:00:00Z", "initial", 10)?;
    save_state_with_lock(&store_a, &initial)?;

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
    let staged_db_str = wait_for_marker(&mut reader, "STAGED:")?;
    assert_eq!(
        PathBuf::from(&staged_db_str),
        store_a.paths().database_file()
    );
    assert!(!truncated_tmp.exists());

    let mut raw_child = staged_child.take()?;
    raw_child.kill()?;
    let kill_status = raw_child.wait()?;
    assert!(!kill_status.success(), "expected killed child status");

    assert_eq!(store_a.load_state()?, Some(initial));

    let recovered = sample_large_state(RunMode::Live, "2026-12-15T14:10:00Z", "recovered", 10)?;
    save_state_with_lock(&store_a, &recovered)?;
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

        acquire_lock(&store_b)?.release()?;
    }

    Ok(())
}
