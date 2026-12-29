use std::{error::Error, fs};

use agent_supervisor_runtime::self_update::{SelfUpdateStatus, discover_checkout};

use super::checkout::TempCheckout;

#[test]
fn up_to_date_checkout_does_not_rebuild() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("up-to-date")?;
    let initial_head = repo.checkout_head()?;
    let mtime_before = fs::metadata(repo.binary_path())?.modified()?;

    let report = repo.run_update();
    assert_eq!(report.status, SelfUpdateStatus::UpToDate);
    assert_eq!(report.branch.as_deref(), Some("main"));
    assert_eq!(report.from_commit.as_deref(), Some(initial_head.as_str()));
    assert_eq!(report.to_commit.as_deref(), Some(initial_head.as_str()));
    assert_eq!(report.reason, None);
    assert_eq!(fs::metadata(repo.binary_path())?.modified()?, mtime_before);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    Ok(())
}

#[test]
fn clean_main_fast_forwards_and_rebuilds_release_binary() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("success")?;
    let before_head = repo.checkout_head()?;
    let after_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;

    let binary_path = repo.binary_path().canonicalize()?;
    let report = repo.run_update_from(Some(binary_path.clone()));
    assert_eq!(report.status, SelfUpdateStatus::Updated, "{report:?}");
    assert_eq!(report.branch.as_deref(), Some("main"));
    assert_eq!(report.from_commit.as_deref(), Some(before_head.as_str()));
    assert_eq!(report.to_commit.as_deref(), Some(after_head.as_str()));
    assert_eq!(report.binary_path.as_deref(), binary_path.to_str());
    assert_eq!(repo.checkout_head()?, after_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 2.0.0");
    Ok(())
}

#[cfg(unix)]
#[test]
fn discover_checkout_follows_binary_symlink_to_source_checkout() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::symlink;

    let repo = TempCheckout::new("symlink")?;
    let link_dir = repo.root_path().join("bin");
    fs::create_dir_all(&link_dir)?;
    let link = link_dir.join("agent-supervisor");
    symlink(repo.binary_path(), &link)?;

    let discovered = discover_checkout(&link).ok_or("expected discovered checkout")?;
    assert_eq!(discovered, repo.checkout.canonicalize()?);
    Ok(())
}
