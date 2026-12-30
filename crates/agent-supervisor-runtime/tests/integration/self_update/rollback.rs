use std::{error::Error, fs};

use agent_supervisor_runtime::self_update::SelfUpdateStatus;

use super::checkout::TempCheckout;

#[test]
fn failed_install_rolls_back_rebuild_and_preserves_installed_binary() -> Result<(), Box<dyn Error>>
{
    let repo = TempCheckout::new("failed-install")?;
    let before_head = repo.checkout_head()?;
    let remote_head = repo.push_main_commit("2.0.0", "println!(\"agent-supervisor 2.0.0\");")?;
    let installed = repo.root_path().join("supervisor");
    fs::copy(repo.binary_path(), &installed)?;
    let previous = fs::read(&installed)?;
    let backup = installed.with_added_extension("self-update-backup");
    fs::create_dir(&backup)?;

    let report = repo.run_update_from(Some(installed.clone()));
    assert_eq!(report.status, SelfUpdateStatus::Failed, "{report:?}");
    assert_eq!(report.reason.as_deref(), Some("binary_install_failed"));
    assert_eq!(report.to_commit.as_deref(), Some(remote_head.as_str()));
    assert_eq!(repo.checkout_head()?, before_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    assert_eq!(fs::read(&installed)?, previous);
    assert!(
        !installed
            .with_added_extension(format!("self-update-{}", std::process::id()))
            .exists()
    );

    fs::remove_dir(&backup)?;
    let retry = repo.run_update_from(Some(installed.clone()));
    assert_eq!(retry.status, SelfUpdateStatus::Updated, "{retry:?}");
    assert_eq!(repo.checkout_head()?, remote_head);
    assert_eq!(fs::read(&installed)?, fs::read(repo.binary_path())?);
    assert_eq!(fs::read(backup)?, previous);
    Ok(())
}

#[test]
fn failed_rebuild_rolls_back_checkout_and_keeps_current_binary() -> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("failed-build")?;
    let before_head = repo.checkout_head()?;
    let broken_head = repo.push_main_commit("2.0.0", "compile_error!(\"broken build\");")?;

    let report = repo.run_update();
    assert_eq!(report.status, SelfUpdateStatus::Failed, "{report:?}");
    assert_eq!(report.reason.as_deref(), Some("rebuild_failed"));
    assert_eq!(report.from_commit.as_deref(), Some(before_head.as_str()));
    assert_eq!(report.to_commit.as_deref(), Some(broken_head.as_str()));
    assert!(
        report
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("broken build")),
        "{report:?}"
    );
    assert_eq!(repo.checkout_head()?, before_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    Ok(())
}

#[test]
fn failed_binary_verification_restores_previous_binary_and_rolls_back() -> Result<(), Box<dyn Error>>
{
    let repo = TempCheckout::new("failed-verify")?;
    let before_head = repo.checkout_head()?;
    let bad_head = repo.push_main_commit("2.0.0", "std::process::exit(1);")?;

    let report = repo.run_update();
    assert_eq!(report.status, SelfUpdateStatus::Failed, "{report:?}");
    assert_eq!(report.reason.as_deref(), Some("binary_verification_failed"));
    assert_eq!(report.from_commit.as_deref(), Some(before_head.as_str()));
    assert_eq!(report.to_commit.as_deref(), Some(bad_head.as_str()));
    assert_eq!(repo.checkout_head()?, before_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    Ok(())
}

#[test]
fn failed_config_validation_restores_previous_binary_and_allows_retry_after_fix()
-> Result<(), Box<dyn Error>> {
    let repo = TempCheckout::new("failed-config-validate")?;
    let before_head = repo.checkout_head()?;
    let candidate_body = r#"
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--version") {
        println!("agent-supervisor 2.0.0");
        return;
    }
    if args.get(1).map(String::as_str) == Some("validate")
        && args.get(2).map(String::as_str) == Some("--config-dir")
    {
        let dir = args.get(3).map(String::as_str).unwrap_or_default();
        let body = std::fs::read_to_string(std::path::Path::new(dir).join("config.toml"))
            .unwrap_or_default();
        if body.contains("new_starts_per_pass") {
            eprintln!("validate: config.toml: unknown field `new_starts_per_pass`");
            std::process::exit(1);
        }
        println!("Configuration is valid");
        return;
    }
    std::process::exit(2);
    "#;
    let remote_head = repo.push_main_commit("2.0.0", candidate_body)?;

    let config_dir = repo.root_path().join("config");
    fs::create_dir_all(&config_dir)?;
    let config_file = config_dir.join("config.toml");
    fs::write(&config_file, "[caps]\nnew_starts_per_pass = 6\n")?;

    let in_place = repo.run_update_with_config(None, Some(config_dir.clone()));
    assert_eq!(in_place.status, SelfUpdateStatus::Failed, "{in_place:?}");
    assert_eq!(in_place.reason.as_deref(), Some("config_validation_failed"));
    assert!(
        in_place
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("new_starts_per_pass")),
        "{in_place:?}"
    );
    assert_eq!(repo.checkout_head()?, before_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");

    let installed = repo.root_path().join("supervisor");
    fs::copy(repo.binary_path(), &installed)?;
    let previous = fs::read(&installed)?;
    let separate = repo.run_update_with_config(Some(installed.clone()), Some(config_dir.clone()));
    assert_eq!(separate.status, SelfUpdateStatus::Failed, "{separate:?}");
    assert_eq!(separate.reason.as_deref(), Some("config_validation_failed"));
    assert_eq!(repo.checkout_head()?, before_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 1.0.0");
    assert_eq!(fs::read(&installed)?, previous);

    fs::write(&config_file, "[caps]\nactive_agents = 3\n")?;
    let retry = repo.run_update_with_config(Some(installed.clone()), Some(config_dir));
    assert_eq!(retry.status, SelfUpdateStatus::Updated, "{retry:?}");
    assert_eq!(repo.checkout_head()?, remote_head);
    assert_eq!(repo.run_binary_version()?, "agent-supervisor 2.0.0");
    assert_eq!(fs::read(&installed)?, fs::read(repo.binary_path())?);
    Ok(())
}
