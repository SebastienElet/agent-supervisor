use std::error::Error;

use crate::workflow_support::{BASE, Harness};

#[test]
fn rejects_unknown_webhook_destination_invalid_env_vars_and_inline_secrets()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let catalog = r#"
[webhooks.personal_bot]
url_env = "PERSONAL_WEBHOOK_URL"
secret_env = "PERSONAL_WEBHOOK_SECRET"
"#;

    harness.write(&format!(
        "{}{catalog}",
        BASE.replace(
            "[contexts.work]\nbots = [\"work-bot\"]",
            "[contexts.work]\nwebhook = \"missing_bot\"\nbots = [\"work-bot\"]"
        )
    ))?;
    harness.rejects("unknown webhook destination")?;

    for (webhook_toml, diagnostic) in [
        (
            "[webhooks.\"bad name\"]\nurl_env = \"A_URL\"\nsecret_env = \"A_SECRET\"\n",
            "invalid webhook destination identity",
        ),
        (
            "[webhooks.work_bot]\nurl_env = \"\"\nsecret_env = \"A_SECRET\"\n",
            "invalid environment variable",
        ),
        (
            "[webhooks.work_bot]\nurl_env = \"1BAD\"\nsecret_env = \"A_SECRET\"\n",
            "invalid environment variable",
        ),
        (
            "[webhooks.work_bot]\nurl_env = \"A_URL\"\nsecret_env = \"BAD-NAME\"\n",
            "invalid environment variable",
        ),
        (
            "[webhooks.work_bot]\nurl_env = \"SAME_VAR\"\nsecret_env = \"SAME_VAR\"\n",
            "must be distinct",
        ),
        (
            "[webhooks.work_bot]\nurl_env = \"A_URL\"\nsecret_env = \"A_SECRET\"\nsecret = \"inline\"\n",
            "unknown field",
        ),
        (
            "[webhooks.work_bot]\nurl = \"http://example.invalid/hook\"\nsecret_env = \"A_SECRET\"\n",
            "cleartext",
        ),
        (
            "[webhooks.work_bot]\nurl = \"https://example.invalid/hook\"\nurl_env = \"A_URL\"\nsecret_env = \"A_SECRET\"\n",
            "cannot set both url and url_env",
        ),
        (
            "[webhooks.work_bot]\nurl = \"https://example.invalid/hook\"\nsecret_file = \"webhook-secret\"\nsecret_env = \"A_SECRET\"\n",
            "cannot set both secret_file and secret_env",
        ),
        (
            "[webhooks.work_bot]\nurl = \"https://example.invalid/hook\"\nsecret_env = \"A_SECRET\"\ntimeout_secs = 0\n",
            "timeout_secs must be >= 1",
        ),
    ] {
        harness.write(&format!("{BASE}\n{webhook_toml}"))?;
        harness.rejects(diagnostic)?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let secret_path = harness.0.join("webhook-secret");
        std::fs::write(&secret_path, "top-secret-token\n")?;
        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o644))?;
        harness.write(&format!(
            "{BASE}\n[webhooks.work_bot]\nurl = \"https://hooks.example.com/work\"\nsecret_file = \"webhook-secret\"\ntimeout_secs = 20\n"
        ))?;
        harness.rejects("0600")?;

        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o600))?;
        harness.load()?;

        let link_path = harness.0.join("webhook-secret-link");
        symlink(&secret_path, &link_path)?;
        harness.write(&format!(
            "{BASE}\n[webhooks.work_bot]\nurl = \"https://hooks.example.com/work\"\nsecret_file = \"webhook-secret-link\"\n"
        ))?;
        harness.rejects("symlink")?;
    }
    Ok(())
}

#[test]
fn rejects_invalid_provider_pool_policies_and_measured_quota_bypass() -> Result<(), Box<dyn Error>>
{
    let harness = Harness::new()?;
    for (pool_toml, diagnostic) in [
        (
            "[provider_pools.\"bad pool\"]\nactive_agents = 1\n",
            "invalid pool identity",
        ),
        (
            "[provider_pools.local]\nactive_agents = 0\n",
            "active_agents must be positive",
        ),
        (
            "[provider_pools.local]\nactive_agents = 10\n",
            "cannot exceed global hard cap",
        ),
        (
            "[provider_pools.local]\nfailure_threshold = 3\n",
            "configured together",
        ),
        (
            "[provider_pools.local]\ncooldown_secs = 300\n",
            "configured together",
        ),
        (
            "[provider_pools.local]\nfailure_threshold = 0\ncooldown_secs = 300\n",
            "failure_threshold must be positive",
        ),
        (
            "[provider_pools.local]\nfailure_threshold = 3\ncooldown_secs = 0\n",
            "cooldown_secs must be between",
        ),
        (
            "[provider_pools.codex]\nquota = \"none\"\n",
            "cannot disable quota guards",
        ),
        (
            "[provider_pools.antigravity]\nquota = \"none\"\n",
            "cannot disable quota guards",
        ),
        (
            "[provider_pools.cursor]\nquota = \"none\"\n",
            "cannot disable quota guards",
        ),
        ("[provider_pools.local]\nunknown_key = 1\n", "unknown field"),
    ] {
        harness.write(&format!("{BASE}\n{pool_toml}"))?;
        harness.rejects(diagnostic)?;
    }
    Ok(())
}

#[test]
fn validates_linear_post_merge_validation_labels() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    harness.write(&format!(
        "{BASE}\n[linear]\nteam = \"ACME\"\nexclude_labels = [\"blocked\"]\npost_merge_validation_labels = [\"verify-merged\", \"post-merge-check\"]\n"
    ))?;
    let loaded = harness.load()?;
    assert_eq!(
        loaded
            .document()
            .linear
            .as_ref()
            .map(|linear| linear.post_merge_validation_labels.as_slice()),
        Some(&["verify-merged".to_owned(), "post-merge-check".to_owned()][..])
    );

    for (linear_toml, diagnostic) in [
        (
            "[linear]\nteam = \"ACME\"\npost_merge_validation_labels = [\"\"]\n",
            "invalid label",
        ),
        (
            "[linear]\nteam = \"ACME\"\npost_merge_validation_labels = [\" verify \"]\n",
            "invalid label",
        ),
        (
            "[linear]\nteam = \"ACME\"\npost_merge_validation_labels = [\"Verify\", \"verify\"]\n",
            "duplicate label",
        ),
        (
            "[linear]\nteam = \"ACME\"\npost_merge_validation_labels = [\"no-agent\"]\n",
            "reserved label",
        ),
        (
            "[linear]\nteam = \"ACME\"\npost_merge_validation_labels = [\"needs-design\"]\n",
            "reserved label",
        ),
        (
            "[linear]\nteam = \"ACME\"\npost_merge_validation_labels = [\"coord:qa\"]\n",
            "reserved label",
        ),
        (
            "[linear]\nteam = \"ACME\"\nexclude_labels = [\"qa-hold\"]\npost_merge_validation_labels = [\"QA-Hold\"]\n",
            "conflicts with linear.exclude_labels",
        ),
    ] {
        harness.write(&format!("{BASE}\n{linear_toml}"))?;
        harness.rejects(diagnostic)?;
    }
    Ok(())
}
