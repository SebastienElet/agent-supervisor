use std::{error::Error, fs};

use agent_supervisor_runtime::self_update::SelfUpdateStatus;
use serde_json::json;

use crate::temp::run_git;

use super::SelfUpdateCliEnv;

pub(super) fn verify_dirty_and_non_main_skips(
    env: &SelfUpdateCliEnv,
    after_v2: &str,
) -> Result<(), Box<dyn Error>> {
    let _after_v3 = env.push_main("3.0.0", "println!(\"agent-supervisor 3.0.0\");")?;
    let dirty_file = env.checkout.join("dirty.txt");
    fs::write(&dirty_file, "uncommitted\n")?;
    let dirty_summary = env.run_pass_human()?;
    assert!(
        dirty_summary.contains("self_update: skipped (dirty_checkout)"),
        "{dirty_summary}"
    );
    assert!(
        dirty_summary.contains("keeping current binary"),
        "{dirty_summary}"
    );
    assert_eq!(env.checkout_head()?, after_v2);
    assert_eq!(
        env.run_installed_binary()?,
        "agent-supervisor 2.0.0-rebuilt"
    );
    let dirty_status = env.status_json()?;
    assert_eq!(
        dirty_status.pointer("/self_update/status"),
        Some(&json!("skipped"))
    );
    assert_eq!(
        dirty_status.pointer("/self_update/reason"),
        Some(&json!("dirty_checkout"))
    );
    let dirty_top = env.top_snapshot("attention")?;
    assert!(dirty_top.contains("dirty_checkout"), "{dirty_top}");
    assert!(dirty_top.contains("Keeping current binary"), "{dirty_top}");
    fs::remove_file(&dirty_file)?;

    run_git(&env.checkout, &["checkout", "-b", "feature/branch"])?;
    let branch_report = env.run_pass_json()?;
    let update = branch_report
        .self_update
        .as_ref()
        .ok_or("expected self_update report")?;
    assert_eq!(update.status, SelfUpdateStatus::Skipped, "{update:?}");
    assert_eq!(update.reason.as_deref(), Some("not_on_main"));
    assert_eq!(update.branch.as_deref(), Some("feature/branch"));
    assert_eq!(
        env.run_installed_binary()?,
        "agent-supervisor 2.0.0-rebuilt"
    );
    let branch_status = env.status_json()?;
    assert_eq!(
        branch_status.pointer("/self_update/reason"),
        Some(&json!("not_on_main"))
    );
    let branch_top = env.top_snapshot("attention")?;
    assert!(branch_top.contains("not_on_main"), "{branch_top}");
    assert!(branch_top.contains("feature/branch"), "{branch_top}");
    run_git(&env.checkout, &["checkout", "main"])?;
    Ok(())
}

pub(super) fn verify_failed_rebuild_keeps_current_binary(
    env: &SelfUpdateCliEnv,
    after_v2: &str,
) -> Result<(), Box<dyn Error>> {
    let _broken = env.push_main("4.0.0", "compile_error!(\"intentional build failure\");")?;
    let failed_report = env.run_pass_json()?;
    let update = failed_report
        .self_update
        .as_ref()
        .ok_or("expected self_update report")?;
    assert_eq!(update.status, SelfUpdateStatus::Failed, "{update:?}");
    assert_eq!(update.reason.as_deref(), Some("rebuild_failed"));
    assert!(
        update
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("intentional build failure")),
        "{update:?}"
    );
    assert_eq!(env.checkout_head()?, after_v2);
    assert_eq!(
        env.run_installed_binary()?,
        "agent-supervisor 2.0.0-rebuilt"
    );
    let failed_status = env.status_json()?;
    assert_eq!(
        failed_status.pointer("/self_update/status"),
        Some(&json!("failed"))
    );
    assert_eq!(
        failed_status.pointer("/self_update/reason"),
        Some(&json!("rebuild_failed"))
    );
    let failed_top = env.top_snapshot("attention")?;
    assert!(failed_top.contains("rebuild_failed"), "{failed_top}");
    assert!(
        failed_top.contains("Keeping current binary"),
        "{failed_top}"
    );
    Ok(())
}
