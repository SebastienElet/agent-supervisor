use std::{
    error::Error,
    path::Path,
    process::{Command, Output},
};

use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};
use serde::de::DeserializeOwned;
use serde_json::Value;

pub(crate) fn bin_command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
}

pub(crate) fn run_clean(
    args: &[&str],
    home: &Path,
    path_env: Option<&str>,
) -> Result<Output, Box<dyn Error>> {
    let mut cmd = bin_command();
    cmd.args(args).env_clear().env("HOME", home);
    if let Some(path) = path_env {
        cmd.env("PATH", path);
    }
    Ok(cmd.output()?)
}

pub(crate) fn assert_success_utf8(output: &Output, label: &str) -> Result<String, Box<dyn Error>> {
    assert!(
        output.status.success(),
        "{label} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout.clone())?)
}

pub(crate) fn assert_success_json<T: DeserializeOwned>(
    output: &Output,
    label: &str,
) -> Result<T, Box<dyn Error>> {
    assert!(
        output.status.success(),
        "{label} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

pub(crate) fn make_adapters_due(
    state_dir: &Path,
    reset_next_poll_at: bool,
) -> Result<(), Box<dyn Error>> {
    let store = StateStore::new(state_dir, RunMode::DryRun);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    let mut state: Value = serde_json::to_value(lock.load_state()?.ok_or("dry-run state")?)?;
    for adapter in state
        .get_mut("adapter_memory")
        .and_then(Value::as_object_mut)
        .ok_or("adapter_memory")?
        .values_mut()
    {
        adapter["collected_at"] = "2000-01-01T00:00:00Z".into();
        if reset_next_poll_at
            && let Some(consumption) = adapter
                .get_mut("api_consumption")
                .and_then(Value::as_object_mut)
            && consumption.contains_key("next_poll_at")
        {
            consumption.insert("next_poll_at".to_owned(), "2000-01-01T00:00:00Z".into());
        }
    }
    let updated: MachineState = serde_json::from_value(state)?;
    lock.save_state(&updated)?;
    lock.release()?;
    Ok(())
}
