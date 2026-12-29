use std::fs;

use agent_supervisor_webhook::read_secret_file;

use crate::webhook_support::{TempDir, TestResult};

#[cfg(unix)]
fn set_mode(path: &std::path::Path, mode: u32) -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn accepts_owner_only_0600_and_0400_and_trims_single_trailing_newline() -> TestResult {
    let tmp = TempDir::new("ok")?;
    let secret_path = tmp.path().join("webhook-secret");
    fs::write(&secret_path, "super-secret-value-0600\n")?;
    set_mode(&secret_path, 0o600)?;

    let secret = read_secret_file(&secret_path)?;
    assert_eq!(secret.as_bytes(), b"super-secret-value-0600");

    let ro_path = tmp.path().join("webhook-secret-ro");
    fs::write(&ro_path, "super-secret-value-0400\r\n")?;
    set_mode(&ro_path, 0o400)?;
    let ro_secret = read_secret_file(&ro_path)?;
    assert_eq!(ro_secret.as_bytes(), b"super-secret-value-0400");
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_non_owner_only_permissions_without_leaking_secret() -> TestResult {
    let tmp = TempDir::new("perms")?;
    let secret_value = "never-print-this-secret-token";
    let secret_path = tmp.path().join("webhook-secret");
    fs::write(&secret_path, secret_value)?;

    for bad_mode in [0o644, 0o640, 0o604, 0o660, 0o666, 0o700, 0o755] {
        set_mode(&secret_path, bad_mode)?;
        let Err(error) = read_secret_file(&secret_path) else {
            return Err(format!("expected mode {bad_mode:04o} to be rejected").into());
        };
        let rendered = error.to_string();
        assert!(
            rendered.contains("0600"),
            "expected 0600 guidance for {bad_mode:04o}: {rendered}"
        );
        assert!(
            !rendered.contains(secret_value),
            "secret leaked in error: {rendered}"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_symlinks_directories_missing_empty_and_control_bytes() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("kinds")?;
    let real_secret = tmp.path().join("real-secret");
    fs::write(&real_secret, "real-secret-token")?;
    set_mode(&real_secret, 0o600)?;

    let link = tmp.path().join("link-secret");
    symlink(&real_secret, &link)?;
    let Err(sym_err) = read_secret_file(&link) else {
        return Err("expected symlink to be rejected".into());
    };
    assert!(sym_err.to_string().contains("symlink"), "{sym_err}");
    assert!(!sym_err.to_string().contains("real-secret-token"));

    let dir = tmp.path().join("secret-dir");
    fs::create_dir(&dir)?;
    set_mode(&dir, 0o600)?;
    assert!(read_secret_file(&dir).is_err());

    assert!(read_secret_file(&tmp.path().join("missing")).is_err());

    let empty = tmp.path().join("empty");
    fs::write(&empty, "   \n")?;
    set_mode(&empty, 0o600)?;
    assert!(read_secret_file(&empty).is_err());

    let multiline = tmp.path().join("multiline");
    fs::write(&multiline, "line1-secret\nline2-secret\n")?;
    set_mode(&multiline, 0o600)?;
    let Err(ctrl_err) = read_secret_file(&multiline) else {
        return Err("expected multiline secret to be rejected".into());
    };
    assert!(!ctrl_err.to_string().contains("line1-secret"));
    assert!(!ctrl_err.to_string().contains("line2-secret"));
    Ok(())
}
