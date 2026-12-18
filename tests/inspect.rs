use std::{error::Error, fs, path::PathBuf, process::Command};

#[test]
fn views_read_missing_state_without_creating_it() -> Result<(), Box<dyn Error>> {
    let root =
        std::env::temp_dir().join(format!("supervisor-inspect-missing-{}", std::process::id()));
    for (view, flag) in [("status", "--json"), ("top", "--snapshot")] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"));
        command.args([view, "--state-dir"]).arg(&root).env_clear();
        command.arg(flag);
        let output = command.output()?;
        assert!(
            output.status.success(),
            "{view}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if view == "status" {
            let _: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        } else {
            assert!(!output.stdout.is_empty());
        }
        assert!(!root.exists());
    }
    Ok(())
}

fn temporary_root(name: &str) -> Result<PathBuf, Box<dyn Error>> {
    let root =
        std::env::temp_dir().join(format!("supervisor-inspect-{name}-{}", std::process::id()));
    fs::create_dir_all(&root)?;
    Ok(root)
}

#[test]
fn status_and_top_do_not_take_the_run_lock_or_change_existing_state() -> Result<(), Box<dyn Error>>
{
    use agent_supervisor::{
        state::Timestamp,
        store::{MachineState, RunLockAcquisition, RunMode, StateStore},
    };
    let root = temporary_root("locked")?;
    let store = StateStore::new(&root, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("test lock busy".into());
    };
    lock.save_state(&MachineState::empty(
        RunMode::Live,
        Timestamp::parse("2026-12-01T10:00:00Z")?,
    ))?;
    let before = fs::read(store.paths().state_file())?;
    let metadata = fs::metadata(store.paths().state_file())?.modified()?;
    for (view, flag) in [("status", "--json"), ("top", "--snapshot")] {
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([view, flag, "--state-dir"])
            .arg(&root)
            .env_clear()
            .output()?;
        assert!(output.status.success());
        if view == "top" {
            let text = String::from_utf8(output.stdout)?;
            for panel in [
                "Live event stream",
                "Decision history",
                "Queue by priority",
                "p pause/resume",
            ] {
                assert!(text.contains(panel), "missing {panel}: {text}");
            }
        }
        assert_eq!(fs::read(store.paths().state_file())?, before);
        assert_eq!(
            fs::metadata(store.paths().state_file())?.modified()?,
            metadata
        );
    }
    assert!(!root.join("observations.json").exists());
    lock.release()?;
    fs::remove_dir_all(root)?;
    Ok(())
}
