use std::{error::Error, fs};

use agent_supervisor_runtime::self_update::{SelfUpdateReport, SelfUpdateStatus};

use super::checkout::{TempCheckout, git};

fn assert_skipped_without_changes(
    repo: &TempCheckout,
    report: &SelfUpdateReport,
    reason: &str,
    before_head: &str,
    remote_head: &str,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(report.status, SelfUpdateStatus::Skipped, "{report:?}");
    assert_eq!(report.reason.as_deref(), Some(reason));
    assert_eq!(report.from_commit.as_deref(), Some(before_head));
    assert_eq!(report.to_commit.as_deref(), Some(remote_head));
    assert_eq!(repo.checkout_head()?, before_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    Ok(())
}

#[test]
fn dirty_checkout_skips_update_and_keeps_current_binary() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("dirty")?;
    let before_head = repo.checkout_head()?;
    let remote_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
    fs::write(repo.checkout.join("untracked.txt"), "local edits\n")?;

    let report = repo.run_update();
    assert_skipped_without_changes(&repo, &report, "dirty_checkout", &before_head, &remote_head)
}

#[test]
fn modified_tracked_file_is_treated_as_dirty() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("dirty-tracked")?;
    let before_head = repo.checkout_head()?;
    let remote_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
    fs::write(
        repo.checkout.join("src/main.rs"),
        "fn main() { println!(\"local\"); }\n",
    )?;

    let report = repo.run_update();
    assert_skipped_without_changes(&repo, &report, "dirty_checkout", &before_head, &remote_head)
}

#[test]
fn non_main_branch_skips_update_and_keeps_current_binary() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("branch")?;
    let before_head = repo.checkout_head()?;
    let remote_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
    git(&repo.checkout, &["checkout", "-b", "feature/work"])?;

    let report = repo.run_update();
    assert_eq!(report.branch.as_deref(), Some("feature/work"));
    assert_skipped_without_changes(&repo, &report, "not_on_main", &before_head, &remote_head)
}

#[test]
fn detached_head_and_diverged_main_skip_update() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("detached-diverged")?;
    let before_head = repo.checkout_head()?;
    let _remote_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;

    git(&repo.checkout, &["checkout", "--detach", &before_head])?;
    let detached = repo.run_update();
    assert_eq!(detached.status, SelfUpdateStatus::Skipped, "{detached:?}");
    assert_eq!(detached.reason.as_deref(), Some("not_on_main"));
    assert_eq!(detached.branch, None);

    git(&repo.checkout, &["checkout", "main"])?;
    fs::write(repo.checkout.join("local.txt"), "local commit\n")?;
    git(&repo.checkout, &["add", "local.txt"])?;
    git(&repo.checkout, &["commit", "-m", "chore: local commit"])?;
    let diverged = repo.run_update();
    assert_eq!(diverged.status, SelfUpdateStatus::Skipped, "{diverged:?}");
    assert_eq!(diverged.reason.as_deref(), Some("cannot_fast_forward"));
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    Ok(())
}
