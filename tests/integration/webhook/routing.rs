use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Output,
};

use agent_supervisor_webhook::WebhookPayload;

use crate::{
    cli_support::bin_command,
    fakes::GITHUB_COMPLETE_FIXTURE,
    support::write_executable,
    temp::TempDir,
    tools::{prepended_path, strip_github_issues},
    webhook_server::LocalWebhookServer,
};

use super::{assert_no_secret_leaks, dispatch_stubs::write_dispatch_stubs};

pub(super) struct RoutingCliEnv {
    tmp: TempDir,
    config_dir: PathBuf,
    state_root: PathBuf,
    gh_service_file: PathBuf,
    gh_docs_file: PathBuf,
    path_env: String,
}

impl RoutingCliEnv {
    fn write_config(config_dir: &Path, webhooks_toml: &str) -> Result<(), Box<dyn Error>> {
        fs::create_dir_all(config_dir.join("prompts"))?;
        fs::write(config_dir.join("prompts/start.md"), "Work on {{repo}}.")?;
        let work_webhook = if webhooks_toml.contains("[webhooks.work_bot]") {
            "webhook = \"work_bot\"\n"
        } else {
            ""
        };
        let personal_webhook = if webhooks_toml.contains("[webhooks.personal_bot]") {
            "webhook = \"personal_bot\"\n"
        } else {
            ""
        };
        fs::write(
            config_dir.join("config.toml"),
            format!(
                r#"version = 1
skills = ["implement"]
prohibited = ["merge"]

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

{webhooks_toml}

[contexts.work]
{work_webhook}bots = ["work-bot"]

[contexts.work.repositories."acme/service"]
forge = "github"
policy = "trusted"
user = "work-bot"

[contexts.personal]
{personal_webhook}
[contexts.personal.repositories."acme/docs"]
forge = "github"
policy = "trusted"
user = "work-bot"
"#
            ),
        )?;
        Ok(())
    }

    pub(super) fn new(label: &str, webhooks_toml: &str) -> Result<Self, Box<dyn Error>> {
        let tmp = TempDir::new(&format!("webhook-{label}"))?;
        let root = tmp.path();
        let bin_dir = root.join("bin");
        let state_root = root.join("state");
        let config_dir = root.join("config");
        fs::create_dir_all(&bin_dir)?;
        Self::write_config(&config_dir, webhooks_toml)?;

        let gh_service_file = root.join("gh_service.json");
        let gh_docs_file = root.join("gh_docs.json");
        let service = root.join("checkouts/service");
        let docs = root.join("checkouts/docs");
        fs::create_dir_all(&service)?;
        fs::create_dir_all(&docs)?;
        write_dispatch_stubs(root, &bin_dir, &service, &docs)?;

        let response: serde_json::Value =
            serde_json::from_str(&strip_github_issues(GITHUB_COMPLETE_FIXTURE)?)?;
        let rate_limit = response
            .pointer("/data/rateLimit")
            .cloned()
            .ok_or("rateLimit")?;
        let service_repo = response.pointer("/data/r0").cloned().ok_or("r0")?;
        let docs_repo = response.pointer("/data/r1").cloned().ok_or("r1")?;
        fs::write(
            &gh_service_file,
            serde_json::to_vec(&serde_json::json!({
                "data": { "rateLimit": rate_limit, "r0": service_repo }
            }))?,
        )?;
        fs::write(
            &gh_docs_file,
            serde_json::to_vec(&serde_json::json!({
                "data": { "rateLimit": rate_limit, "r0": docs_repo }
            }))?,
        )?;
        write_executable(
            &bin_dir.join("gh"),
            &format!(
                "#!/bin/sh\nbody=$(cat)\nprintf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\ncase \"$body\" in\n  *docs*) cat '{}' ;;\n  *) cat '{}' ;;\nesac\n",
                gh_docs_file.display(),
                gh_service_file.display()
            ),
        )?;
        Ok(Self {
            tmp,
            config_dir,
            state_root,
            gh_service_file,
            gh_docs_file,
            path_env: prepended_path(&bin_dir),
        })
    }

    pub(super) fn append_comment(
        &self,
        repo_alias: &str,
        comment_id: &str,
    ) -> Result<(), Box<dyn Error>> {
        let file = if repo_alias == "r1" {
            &self.gh_docs_file
        } else {
            &self.gh_service_file
        };
        let mut gh: serde_json::Value = serde_json::from_slice(&fs::read(file)?)?;
        let comments = gh
            .pointer_mut("/data/r0/pullRequests/nodes/0/comments/nodes")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or("expected comments array")?;
        comments.push(serde_json::json!({
            "id": comment_id,
            "author": { "login": "reviewer" },
            "createdAt": "2026-12-15T14:05:00Z",
            "updatedAt": "2026-12-15T14:05:00Z"
        }));
        fs::write(file, serde_json::to_vec(&gh)?)?;
        Ok(())
    }

    pub(super) fn run_cli(
        &self,
        extra_args: &[&str],
        envs: &[(&str, &str)],
    ) -> Result<Output, Box<dyn Error>> {
        let mut cmd = bin_command();
        cmd.arg("run")
            .args(extra_args)
            .args(["--no-issues", "--config"])
            .arg(self.config_dir.join("config.toml"))
            .arg("--state-dir")
            .arg(&self.state_root)
            .env_clear()
            .env("HOME", self.tmp.path())
            .env("PATH", &self.path_env);
        for (key, value) in envs {
            cmd.env(key, value);
        }
        Ok(cmd.output()?)
    }

    pub(super) fn inspect_cli(&self, args: &[&str]) -> Result<Output, Box<dyn Error>> {
        Ok(bin_command()
            .args(args)
            .arg("--state-dir")
            .arg(&self.state_root)
            .env_clear()
            .env("HOME", self.tmp.path())
            .env("PATH", &self.path_env)
            .output()?)
    }

    pub(super) fn assert_no_leaks(
        &self,
        extra_outputs: &[&str],
        forbidden: &[&str],
    ) -> Result<(), Box<dyn Error>> {
        assert_no_secret_leaks(&self.state_root, extra_outputs, forbidden)
    }
}

pub(super) fn assert_two_context_requests(
    work_server: &LocalWebhookServer,
    personal_server: &LocalWebhookServer,
    work_secret: &str,
    personal_secret: &str,
) -> Result<(), Box<dyn Error>> {
    let work_reqs = work_server.requests();
    let personal_reqs = personal_server.requests();
    assert_eq!(work_reqs.len(), 1);
    assert_eq!(personal_reqs.len(), 1);
    let work_req = work_reqs.first().ok_or("work request")?;
    let personal_req = personal_reqs.first().ok_or("personal request")?;
    assert_eq!(work_req.target, "/work/hook");
    assert_eq!(personal_req.target, "/personal/hook");
    assert_eq!(
        work_req.headers.get("authorization"),
        Some(&format!("Bearer {work_secret}"))
    );
    assert_eq!(
        personal_req.headers.get("authorization"),
        Some(&format!("Bearer {personal_secret}"))
    );
    let work_payload: WebhookPayload = serde_json::from_slice(&work_req.body)?;
    let personal_payload: WebhookPayload = serde_json::from_slice(&personal_req.body)?;
    assert_eq!(work_payload.decision_count, 1);
    assert_eq!(personal_payload.decision_count, 1);
    let work = work_payload.decisions.first().ok_or("work decision")?;
    let personal = personal_payload
        .decisions
        .first()
        .ok_or("personal decision")?;
    assert_eq!(
        work.question.as_deref(),
        Some("The first check needs a decision. [redacted] Which option should I use?")
    );
    assert_eq!(
        personal.question.as_deref(),
        Some("The second check needs a decision. Where should I continue?")
    );
    assert_ne!(work.work_id, personal.work_id);
    assert_ne!(
        work_payload.decisions.first().map(|d| &d.id),
        personal_payload.decisions.first().map(|d| &d.id)
    );
    Ok(())
}
