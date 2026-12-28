use super::*;

#[test]
fn default_root_resolution_uses_xdg_or_home_local_state_and_rejects_relative()
-> Result<(), Box<dyn Error>> {
    assert_eq!(
        resolve_state_root(None, Some(OsStr::new("/Users/sebastien")))?,
        PathBuf::from("/Users/sebastien/.local/state/agent-supervisor")
    );
    assert_eq!(
        resolve_state_root(
            Some(OsStr::new("/var/lib/custom-state")),
            Some(OsStr::new("/Users/sebastien"))
        )?,
        PathBuf::from("/var/lib/custom-state/agent-supervisor")
    );
    assert_eq!(
        resolve_state_root(
            Some(OsStr::new("relative/state")),
            Some(OsStr::new("/Users/sebastien"))
        )?,
        PathBuf::from("/Users/sebastien/.local/state/agent-supervisor")
    );
    assert!(matches!(
        resolve_state_root(None, None),
        Err(StoreError::MissingHomeDirectory)
    ));
    assert!(matches!(
        resolve_state_root(Some(OsStr::new("")), Some(OsStr::new("relative/home"))),
        Err(StoreError::MissingHomeDirectory)
    ));

    let temp = TempTestDir::new("default-root-env")?;
    let exe = env::current_exe()?;
    let output = Command::new(exe)
        .arg("--exact")
        .arg("store::helper_print_default_root")
        .arg("--nocapture")
        .env(HELPER_ROLE_ENV, "print_default_root")
        .env("HOME", temp.path())
        .env_remove("XDG_STATE_HOME")
        .output()?;
    assert!(
        output.status.success(),
        "helper_print_default_root failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    let expected = temp
        .path()
        .join(".local")
        .join("state")
        .join("agent-supervisor");
    assert!(
        stdout.contains(&format!("MARKER:ROOT:{}", expected.display())),
        "expected default root `{}` in stdout:\n{stdout}",
        expected.display()
    );
    Ok(())
}

#[test]
fn dry_run_and_live_stores_remain_strictly_isolated_in_paths_locks_and_payloads()
-> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("dry-run-isolation")?;
    let live = StateStore::new(temp.path(), RunMode::Live);
    let dry = StateStore::new(temp.path(), RunMode::DryRun);

    assert_eq!(live.paths().state_file(), temp.path().join("state.json"));
    assert_eq!(live.paths().claims_dir(), temp.path().join("claims"));
    assert_eq!(live.paths().handled_dir(), temp.path().join("handled"));
    assert_eq!(
        dry.paths().state_file(),
        temp.path().join("dry-run").join("state.json")
    );
    assert_eq!(
        dry.paths().claims_dir(),
        temp.path().join("dry-run").join("claims")
    );
    assert_eq!(
        dry.paths().handled_dir(),
        temp.path().join("dry-run").join("handled")
    );

    let RunLockAcquisition::Acquired(dry_lock) = dry.try_acquire_run_lock()? else {
        return Err("expected dry-run lock acquisition".into());
    };
    let mut dry_state = MachineState::empty(RunMode::DryRun, ts("2026-12-15T14:00:00Z")?);
    dry_state.insert_pending_decision(sample_decision("dry-dec-1", "2026-12-15T14:00:00Z")?)?;
    dry_lock.save_state(&dry_state)?;

    assert!(dry.paths().state_file().exists());
    assert!(!live.paths().state_file().exists());
    assert!(!live.paths().lock_file().exists());
    assert!(!live.paths().claims_dir().exists());
    assert!(!live.paths().handled_dir().exists());
    assert_eq!(live.load_state()?, None);

    let RunLockAcquisition::Acquired(live_lock) = live.try_acquire_run_lock()? else {
        return Err("expected live lock acquisition while dry-run holds its own lock".into());
    };
    live_lock.ensure_layout()?;
    assert!(live.paths().claims_dir().is_dir());
    assert!(live.paths().handled_dir().is_dir());

    assert!(matches!(
        live_lock.save_state(&dry_state),
        Err(StoreError::ModeMismatch {
            expected: RunMode::Live,
            found: RunMode::DryRun
        })
    ));
    assert!(!live.paths().state_file().exists());

    let mut live_state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:05:00Z")?);
    live_state.insert_pending_decision(sample_decision("live-dec-1", "2026-12-15T14:05:00Z")?)?;
    assert!(matches!(
        dry_lock.save_state(&live_state),
        Err(StoreError::ModeMismatch {
            expected: RunMode::DryRun,
            found: RunMode::Live
        })
    ));

    live_lock.save_state(&live_state)?;
    assert_eq!(live.load_state()?, Some(live_state));
    assert_eq!(dry.load_state()?, Some(dry_state));

    fs::copy(dry.paths().state_file(), live.paths().state_file())?;
    assert!(matches!(
        live.load_state(),
        Err(StoreError::ModeMismatch {
            expected: RunMode::Live,
            found: RunMode::DryRun
        })
    ));

    dry_lock.release()?;
    live_lock.release()?;
    Ok(())
}

#[test]
fn handled_records_are_atomic_idempotent_and_reject_conflicts() -> Result<(), Box<dyn Error>> {
    let temp = TempTestDir::new("handled-records")?;
    let store = StateStore::new(temp.path(), RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock acquisition".into());
    };

    let d1 = DecisionId::parse("dec-1")?;
    let d2 = DecisionId::parse("dec-2")?;
    let d3 = DecisionId::parse("dec-3")?;
    let rec1 = HandledRecord::new(
        d1.clone(),
        ts("2026-12-15T14:10:00Z")?,
        Some(nz(1)?),
        Some(text("Relaunched worker")?),
    );
    let rec2 = HandledRecord::new(d2.clone(), ts("2026-12-15T14:12:00Z")?, None, None);

    let path1 = lock.write_handled_record(&rec1)?;
    assert_eq!(path1, store.paths().handled_path(&d1));
    assert_eq!(store.read_handled_record(&d1)?, Some(rec1.clone()));

    assert_eq!(lock.write_handled_record(&rec1)?, path1);

    let conflicting = HandledRecord::new(
        d1.clone(),
        ts("2026-12-15T14:15:00Z")?,
        Some(nz(2)?),
        Some(text("Different completion")?),
    );
    assert!(matches!(
        lock.write_handled_record(&conflicting),
        Err(StoreError::HandledRecordConflict { .. })
    ));
    assert_eq!(store.read_handled_record(&d1)?, Some(rec1));

    lock.write_handled_record(&rec2)?;
    assert_eq!(store.list_handled_ids()?, vec![d1.clone(), d2]);

    fs::copy(
        store.paths().handled_path(&d1),
        store.paths().handled_path(&d3),
    )?;
    assert!(matches!(
        store.read_handled_record(&d3),
        Err(StoreError::InvalidCombination { .. })
    ));

    fs::write(store.paths().state_file(), b"")?;
    assert!(matches!(
        store.load_state(),
        Err(StoreError::InvalidJson { .. })
    ));

    lock.release()?;
    Ok(())
}
