use super::*;

struct RoutingCliEnv {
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

    fn new(label: &str, webhooks_toml: &str) -> Result<Self, Box<dyn Error>> {
        let tmp = TempDir::new(label)?;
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
        super::dispatch_routing::write_dispatch_stubs(root, &bin_dir, &service, &docs)?;
        let mut response: serde_json::Value = serde_json::from_str(GITHUB_COMPLETE_FIXTURE)?;
        for repository in response
            .get_mut("data")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("data")?
            .values_mut()
        {
            if let Some(repository) = repository.as_object_mut() {
                repository.remove("issues");
            }
        }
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
        let path_env = format!(
            "{}:{}",
            bin_dir.display(),
            env::var("PATH").unwrap_or_default()
        );
        Ok(Self {
            tmp,
            config_dir,
            state_root,
            gh_service_file,
            gh_docs_file,
            path_env,
        })
    }

    fn append_comment(&self, repo_alias: &str, comment_id: &str) -> Result<(), Box<dyn Error>> {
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

    fn run_cli(
        &self,
        extra_args: &[&str],
        envs: &[(&str, &str)],
    ) -> Result<std::process::Output, Box<dyn Error>> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"));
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

    fn inspect_cli(&self, args: &[&str]) -> Result<std::process::Output, Box<dyn Error>> {
        Ok(Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(args)
            .arg("--state-dir")
            .arg(&self.state_root)
            .env_clear()
            .env("HOME", self.tmp.path())
            .env("PATH", &self.path_env)
            .output()?)
    }

    fn assert_no_leaks(
        &self,
        extra_outputs: &[&str],
        forbidden: &[&str],
    ) -> Result<(), Box<dyn Error>> {
        let store = StateStore::new(&self.state_root, RunMode::Live);
        let state_disk = serde_json::to_string(&store.load_state()?.ok_or("state")?)?;
        let obs_disk = serde_json::to_string(
            &store
                .load_observations::<serde_json::Value>()?
                .ok_or("observations")?,
        )?;
        let journal_disk = serde_json::to_string(&store.load_pass_journal(None)?)?;
        let raw_db =
            String::from_utf8_lossy(&fs::read(store.paths().database_file())?).into_owned();
        for surface in extra_outputs.iter().copied().chain([
            state_disk.as_str(),
            obs_disk.as_str(),
            journal_disk.as_str(),
            raw_db.as_str(),
        ]) {
            for secret in forbidden {
                assert!(!surface.contains(secret), "leaked sensitive value");
            }
        }
        Ok(())
    }
}

fn assert_two_context_requests(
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

const TWO_CONTEXT_WEBHOOKS_TOML: &str = r#"
[webhooks.work_bot]
url_env = "AGENT_SUPERVISOR_WEBHOOK_URL_WORK"
secret_env = "AGENT_SUPERVISOR_WEBHOOK_SECRET_WORK"

[webhooks.personal_bot]
url_env = "AGENT_SUPERVISOR_WEBHOOK_URL_PERSONAL"
secret_env = "AGENT_SUPERVISOR_WEBHOOK_SECRET_PERSONAL"
"#;

#[test]
fn cli_routes_two_contexts_to_two_destinations_and_surfaces_them_without_leaking_secrets()
-> Result<(), Box<dyn Error>> {
    let env = RoutingCliEnv::new("two-contexts-cli", TWO_CONTEXT_WEBHOOKS_TOML)?;
    let work_secret = ephemeral_test_key("work-ctx");
    let personal_secret = ephemeral_test_key("personal-ctx");
    let work_server =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let personal_server =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(202, "Accepted", "{}")])?;
    let work_url = work_server.url("/work/hook");
    let personal_url = personal_server.url("/personal/hook");
    let envs = [
        ("AGENT_SUPERVISOR_WEBHOOK_URL_WORK", work_url.as_str()),
        ("AGENT_SUPERVISOR_WEBHOOK_SECRET_WORK", work_secret.as_str()),
        (
            "AGENT_SUPERVISOR_WEBHOOK_URL_PERSONAL",
            personal_url.as_str(),
        ),
        (
            "AGENT_SUPERVISOR_WEBHOOK_SECRET_PERSONAL",
            personal_secret.as_str(),
        ),
    ];

    let baseline = env.run_cli(&["--json"], &envs)?;
    assert!(
        baseline.status.success(),
        "{}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    env.append_comment("r0", "IC_WORK_CTX_1")?;
    env.append_comment("r1", "IC_PERSONAL_CTX_1")?;

    let pass = env.run_cli(&["--json"], &envs)?;
    assert!(
        pass.status.success(),
        "{}",
        String::from_utf8_lossy(&pass.stderr)
    );
    let pass_stdout = String::from_utf8(pass.stdout)?;
    let pass_stderr = String::from_utf8(pass.stderr)?;
    let report: RunReport = serde_json::from_str(&pass_stdout)?;
    assert_eq!(report.counters.wakeups, 2);
    assert_eq!(report.sent_decisions.len(), 2);
    assert_eq!(report.webhook_deliveries.len(), 2);
    assert_two_context_requests(
        &work_server,
        &personal_server,
        &work_secret,
        &personal_secret,
    )?;

    assert_two_context_inspect_surfaces(
        &env,
        &[&pass_stdout, &pass_stderr],
        &[&work_secret, &personal_secret, &work_url, &personal_url],
    )
}

fn assert_two_context_inspect_surfaces(
    env: &RoutingCliEnv,
    extra_outputs: &[&str],
    forbidden: &[&str],
) -> Result<(), Box<dyn Error>> {
    let explain_json_text = String::from_utf8(env.inspect_cli(&["explain", "--json"])?.stdout)?;
    let explain_val: serde_json::Value = serde_json::from_str(&explain_json_text)?;
    assert_eq!(
        explain_val
            .get("deliveries")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(2)
    );
    let explain_human = String::from_utf8(env.inspect_cli(&["explain"])?.stdout)?;
    assert!(
        explain_human.contains("destination=work_bot"),
        "{explain_human}"
    );
    assert!(
        explain_human.contains("destination=personal_bot"),
        "{explain_human}"
    );
    let top_webhooks = String::from_utf8(
        env.inspect_cli(&["top", "--snapshot", "--view", "webhooks"])?
            .stdout,
    )?;
    assert!(
        top_webhooks.contains("work_bot · HTTP 200"),
        "{top_webhooks}"
    );
    assert!(
        top_webhooks.contains("personal_bot · HTTP 202"),
        "{top_webhooks}"
    );
    let top_attention = String::from_utf8(
        env.inspect_cli(&["top", "--snapshot", "--view", "attention"])?
            .stdout,
    )?;
    let status_text = String::from_utf8(env.inspect_cli(&["status", "--json"])?.stdout)?;
    let status_val: serde_json::Value = serde_json::from_str(&status_text)?;
    assert_eq!(
        status_val
            .get("deliveries")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(2),
        "{status_text}"
    );
    let status_human = String::from_utf8(env.inspect_cli(&["status"])?.stdout)?;
    assert!(
        status_human.contains("work_bot"),
        "expected work_bot in status:\n{status_human}"
    );
    assert!(
        status_human.contains("personal_bot"),
        "expected personal_bot in status:\n{status_human}"
    );

    let mut surfaces: Vec<&str> = extra_outputs.to_vec();
    surfaces.extend([
        explain_json_text.as_str(),
        explain_human.as_str(),
        top_webhooks.as_str(),
        top_attention.as_str(),
        status_text.as_str(),
        status_human.as_str(),
    ]);
    env.assert_no_leaks(&surfaces, forbidden)
}

#[test]
fn cli_preserves_single_webhook_when_no_per_context_destination_is_configured()
-> Result<(), Box<dyn Error>> {
    let env = RoutingCliEnv::new("legacy-single-cli", "")?;
    let legacy_secret = ephemeral_test_key("legacy-only");
    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let legacy_url = server.url("/legacy/hook");
    let envs = [
        (WEBHOOK_URL_ENV, legacy_url.as_str()),
        (WEBHOOK_SECRET_ENV, legacy_secret.as_str()),
    ];

    let baseline = env.run_cli(&["--json"], &envs)?;
    assert!(
        baseline.status.success(),
        "{}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    env.append_comment("r0", "IC_LEGACY_1")?;
    env.append_comment("r1", "IC_LEGACY_2")?;

    let pass = env.run_cli(&[], &envs)?;
    assert!(
        pass.status.success(),
        "{}",
        String::from_utf8_lossy(&pass.stderr)
    );
    let pass_human = String::from_utf8(pass.stdout)?;
    assert!(
        pass_human.contains("destination=default (AGENT_SUPERVISOR_WEBHOOK_URL)"),
        "{pass_human}"
    );
    assert!(!pass_human.contains(&legacy_secret));
    assert!(!pass_human.contains(&legacy_url));

    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    let req = reqs.first().ok_or("legacy request")?;
    let payload: WebhookPayload = serde_json::from_slice(&req.body)?;
    assert_eq!(payload.decision_count, 2);
    assert_eq!(
        req.headers.get("authorization"),
        Some(&format!("Bearer {legacy_secret}"))
    );

    let explain_out = env.inspect_cli(&["explain"])?;
    assert!(explain_out.status.success());
    let explain_human = String::from_utf8(explain_out.stdout)?;
    assert!(
        explain_human.contains("destination=default (AGENT_SUPERVISOR_WEBHOOK_URL)"),
        "{explain_human}"
    );

    let top_out = env.inspect_cli(&["top", "--snapshot", "--view", "webhooks"])?;
    assert!(top_out.status.success());
    let top_text = String::from_utf8(top_out.stdout)?;
    assert!(top_text.contains("Grok Bot · HTTP 200"), "{top_text}");
    assert!(!top_text.contains(&legacy_secret));
    assert!(!top_text.contains(&legacy_url));
    Ok(())
}
