#![cfg(unix)]

use std::{error::Error, fs, path::Path, process::Output, thread, time::Duration};

use crate::{
    cli_support::{assert_success_utf8, bin_command},
    fakes::ephemeral_test_key,
    temp::{TempDir, set_mode},
    tools::prepended_path,
    webhook_server::{LocalWebhookServer, PlannedHttpResponse},
};

use super::{assert_no_secret_leaks, dispatch_stubs::write_dispatch_stubs};

fn write_dispatch_config(
    config_dir: &Path,
    work_checkout: &Path,
    personal_checkout: &Path,
    work_url: &str,
    personal_url: &str,
    work_secret: &str,
    personal_secret: &str,
) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(config_dir.join("prompts"))?;
    fs::write(config_dir.join("prompts/start.md"), "Work on {{repo}}.")?;
    let work_secret_path = config_dir.join("work-webhook-secret");
    let personal_secret_path = config_dir.join("personal-webhook-secret");
    fs::write(&work_secret_path, format!("{work_secret}\n"))?;
    fs::write(&personal_secret_path, format!("{personal_secret}\n"))?;
    set_mode(&work_secret_path, 0o600)?;
    set_mode(&personal_secret_path, 0o400)?;
    fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"version = 1
skills = ["implement"]
prohibited = ["merge"]

[dispatch]
completion_confirm_secs = 60

[caps]
active_agents = 3
open_tasks = 6
active_per_repo = 1
new_starts_per_pass = 2

[defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo"]

[webhooks.work_bot]
url = "{work_url}"
secret_file = "work-webhook-secret"
timeout_secs = 15

[webhooks.personal_bot]
url = "{personal_url}"
secret_file = "personal-webhook-secret"
timeout_secs = 15

[contexts.work]
webhook = "work_bot"
bots = ["work-bot"]

[contexts.work.repositories."acme/service"]
forge = "github"
checkout = "{}"
policy = "trusted"
user = "work-bot"

[contexts.personal]
webhook = "personal_bot"

[contexts.personal.repositories."acme/docs"]
forge = "github"
checkout = "{}"
policy = "trusted"
user = "work-bot"
"#,
            work_checkout.display(),
            personal_checkout.display(),
        ),
    )?;
    Ok(())
}

fn assert_dispatch_inspect_surfaces(
    root: &Path,
    state_root: &Path,
    path_env: &str,
    pass_outputs: &[&str],
    forbidden: &[&str],
) -> Result<(), Box<dyn Error>> {
    let inspect = |args: &[&str]| -> Result<String, Box<dyn Error>> {
        let out = bin_command()
            .args(args)
            .arg("--state-dir")
            .arg(state_root)
            .env_clear()
            .env("HOME", root)
            .env("PATH", path_env)
            .output()?;
        assert_success_utf8(&out, &format!("{args:?}"))
    };

    let explain_human = inspect(&["explain"])?;
    assert!(
        explain_human.contains("destination=work_bot context=work"),
        "{explain_human}"
    );
    assert!(
        explain_human.contains("destination=personal_bot context=personal"),
        "{explain_human}"
    );

    let top_webhooks = inspect(&["top", "--snapshot", "--view", "webhooks"])?;
    assert!(
        top_webhooks.contains("work_bot · HTTP 200"),
        "{top_webhooks}"
    );
    assert!(
        top_webhooks.contains("personal_bot · HTTP 202"),
        "{top_webhooks}"
    );

    let status_human = inspect(&["status"])?;
    assert!(
        status_human.contains("work_bot [work] HTTP 200"),
        "{status_human}"
    );
    assert!(
        status_human.contains("personal_bot [personal] HTTP 202"),
        "{status_human}"
    );

    let status_json = inspect(&["status", "--json"])?;
    let status_val: serde_json::Value = serde_json::from_str(&status_json)?;
    assert_eq!(
        status_val
            .get("deliveries")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(2),
        "{status_json}"
    );

    let mut surfaces: Vec<&str> = pass_outputs.to_vec();
    surfaces.extend([
        explain_human.as_str(),
        top_webhooks.as_str(),
        status_human.as_str(),
        status_json.as_str(),
    ]);
    assert_no_secret_leaks(state_root, &surfaces, forbidden)
}

#[test]
fn cli_dispatch_enabled_routes_two_contexts_with_secret_files_and_surfaces_status()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("dispatch-two-contexts-cli")?;
    let root = tmp.path();
    let bin_dir = root.join("bin");
    let state_root = root.join("state");
    let config_dir = root.join("config");
    let checkout_work = root.join("checkouts/service");
    let checkout_personal = root.join("checkouts/docs");
    fs::create_dir_all(&bin_dir)?;
    fs::create_dir_all(&checkout_work)?;
    fs::create_dir_all(&checkout_personal)?;

    let work_secret = ephemeral_test_key("dispatch-work-secret-file");
    let personal_secret = ephemeral_test_key("dispatch-personal-secret-file");
    let work_server =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let personal_server =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(202, "Accepted", "{}")])?;
    let work_url = work_server.url("/dispatch/work");
    let personal_url = personal_server.url("/dispatch/personal");

    write_dispatch_config(
        &config_dir,
        &checkout_work,
        &checkout_personal,
        &work_url,
        &personal_url,
        &work_secret,
        &personal_secret,
    )?;
    write_dispatch_stubs(root, &bin_dir, &checkout_work, &checkout_personal)?;

    let path_env = prepended_path(&bin_dir);
    let run_once = |extra: &[&str]| -> Result<Output, Box<dyn Error>> {
        Ok(bin_command()
            .arg("run")
            .args(extra)
            .args(["--no-issues", "--blocked-after-secs", "1", "--config"])
            .arg(config_dir.join("config.toml"))
            .arg("--state-dir")
            .arg(&state_root)
            .env_clear()
            .env("HOME", root)
            .env("PATH", &path_env)
            .output()?)
    };

    let baseline = run_once(&["--json"])?;
    assert_success_utf8(&baseline, "baseline")?;
    thread::sleep(Duration::from_millis(1100));

    let pass = run_once(&[])?;
    let pass_human = assert_success_utf8(&pass, "pass")?;
    let pass_stderr = String::from_utf8(pass.stderr)?;
    assert!(
        pass_human.contains("destination=work_bot context=work status=200"),
        "{pass_human}"
    );
    assert!(
        pass_human.contains("destination=personal_bot context=personal status=202"),
        "{pass_human}"
    );

    let work_reqs = work_server.requests();
    let personal_reqs = personal_server.requests();
    assert_eq!(work_reqs.len(), 1);
    assert_eq!(personal_reqs.len(), 1);
    assert_eq!(
        work_reqs
            .first()
            .and_then(|req| req.headers.get("authorization")),
        Some(&format!("Bearer {work_secret}"))
    );
    assert_eq!(
        personal_reqs
            .first()
            .and_then(|req| req.headers.get("authorization")),
        Some(&format!("Bearer {personal_secret}"))
    );

    assert_dispatch_inspect_surfaces(
        root,
        &state_root,
        &path_env,
        &[&pass_human, &pass_stderr],
        &[&work_secret, &personal_secret, &work_url, &personal_url],
    )
}
