use std::{error::Error, fs};

use super::Harness;

#[test]
fn missing_default_retains_explicit_sources_and_invalid_configs_fail_before_collection()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    assert!(
        harness
            .report(&["--linear-team", "ENG"])?
            .partial_errors
            .is_empty()
    );
    let path = harness.0.join("invalid.toml");
    for body in [
        "[",
        "version = 1\nbitbucket_repo = [\"acme-corp/service\"]",
        "version = 1\n[bitbucket]\ndiscover = \"bad\"",
        "version = 1\n[contexts.work.repositories.\"bad\"]\nforge = \"bitbucket\"",
        "version = 1\n[linear]\nworkspace = \"work\"",
        "version = 1\n[caps]\nactive_agents = 0\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"github\"\n",
        "version = 1\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"github\"\npolicy = \"trusted\"\n",
        "version = 1\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"github\"\npolicy = \"assigned\"\nuser = \"acme-user\"\n[contexts.work.repositories.\"acme-corp/service\".caps]\nactive_per_repo = 0\n",
        "version = 1\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"github\"\npolicy = \"invalid\"\n",
        "version = 1\n",
    ] {
        fs::write(&path, body)?;
        let output = harness.run(&["--config", path.to_str().ok_or("path")?])?;
        assert!(!output.status.success(), "{body}");
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
        assert!(!harness.0.join("calls").exists());
    }
    fs::remove_file(&path)?;
    let missing = harness.run(&[
        "--config",
        path.to_str().ok_or("path")?,
        "--bitbucket-discover",
    ])?;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("cannot read"));
    fs::create_dir(&path)?;
    let unreadable = harness.run(&[
        "--config",
        path.to_str().ok_or("path")?,
        "--bitbucket-discover",
    ])?;
    assert!(!unreadable.status.success());
    assert!(String::from_utf8_lossy(&unreadable.stderr).contains("cannot read"));
    let default = harness.0.join(".config/agent-supervisor/config.toml");
    fs::create_dir_all(default.parent().ok_or("parent")?)?;
    fs::write(&default, "invalid = [")?;
    assert!(!harness.run(&["--bitbucket-discover"])?.status.success());
    fs::remove_file(&default)?;
    fs::create_dir(default)?;
    assert!(!harness.run(&["--bitbucket-discover"])?.status.success());
    assert!(!harness.0.join("calls").exists());
    Ok(())
}
