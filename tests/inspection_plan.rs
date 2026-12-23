use std::{error::Error, fs, process::Command};

#[test]
fn inspection_plans_empty_state_without_creating_files() -> Result<(), Box<dyn Error>> {
    let root = std::env::temp_dir().join(format!("supervisor-plan-view-{}", std::process::id()));
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--json", "--state-dir"])
        .arg(&root)
        .env_clear()
        .output()?;
    assert!(output.status.success());
    let status: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(status.pointer("/plan/items"), Some(&serde_json::json!([])));
    assert_eq!(
        status.pointer("/capacity/active/used"),
        Some(&serde_json::json!(0))
    );
    assert_eq!(
        status.pointer("/capacity/active/limit"),
        Some(&serde_json::json!(3))
    );
    assert!(!root.exists());
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["explain", "--state-dir"])
        .arg(&root)
        .env_clear()
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!root.exists());
    let _ = fs::remove_dir(&root);
    Ok(())
}
