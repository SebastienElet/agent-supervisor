use std::{error::Error, path::Path, process::Output};

use crate::cli_support::run_clean;

mod multi_context;
mod webhook_secrets;

pub(crate) type TestResult = Result<(), Box<dyn Error>>;

pub(crate) fn run_validate(cfg: &Path, home: &Path) -> Result<Output, Box<dyn Error>> {
    run_clean(
        &["validate", "--config-dir", cfg.to_str().ok_or("path")?],
        home,
        None,
    )
}

#[cfg(unix)]
pub(crate) fn assert_validate_rejects(
    cfg: &Path,
    home: &Path,
    expected: &[&str],
    forbidden: &[&str],
) -> TestResult {
    let out = run_validate(cfg, home)?;
    assert!(!out.status.success(), "expected validate failure");
    let stderr = String::from_utf8(out.stderr)?;
    for needle in expected {
        assert!(stderr.contains(needle), "missing {needle:?} in: {stderr}");
    }
    for secret in forbidden {
        assert!(!stderr.contains(secret), "leaked secret in stderr");
    }
    assert!(out.stdout.is_empty());
    Ok(())
}
