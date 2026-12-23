use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::{Value, json};

const SOURCES: &str = r#"{
  "github_repos": ["acme-corp/api", "acme-corp/web"],
  "contexts": {
    "work": {
      "github": {"repos": ["acme-corp/api", "acme-corp/web"], "bots": ["work-bot"]},
      "bitbucket": {"repos": ["acme-corp/api"], "bots": ["work-bot"]}
    },
    "personal": {"github": {"repos": ["acme-corp/api"], "bots": ["work-bot"]}}
  }
}"#;

const BASE: &str = r#"
version = 1
skills = ["implement", "review"]

[global]
prohibited = ["merge"]
[global.caps]
active_agents = 3
open_tasks = 6
active_per_repo = 1
new_starts_per_pass = 1
[global.defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
when = ["assigned"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id"]
required_variables = ["repo"]
next = { pr_opened = "wait_ci", blocked = "human" }

[workflows.ticket.steps.wait_ci]
on = ["pr_opened"]
priority = 80
action = "wait"
next = { ci_failed = "start", blocked = "human" }
max_visits = 3

[workflows.ticket.steps.human]
on = ["blocked"]
priority = 0
action = "human"
"#;

const CONTEXT: &str = r#"
[[rules]]
context = "work"
forge = "github"
repo = "*"
[rules.config.caps]
active_agents = 2
[rules.config.steps.ticket.start]
on = ["issue_assigned"]
when = ["ready", "available"]
priority = 70
skills = ["review", "implement"]
"#;

const OWNER: &str = r#"
[[rules]]
context = "work"
forge = "github"
repo = "acme-corp/*"
[rules.config.steps.ticket.start]
priority = 90
skills = ["review"]
"#;

const EXACT: &str = r#"
[[rules]]
context = "work"
forge = "github"
repo = "acme-corp/api"
bot = "work-bot"
[rules.config]
permissions = ["publish", "approve"]
[rules.config.steps.ticket.start]
priority = 100
prompt = "prompts/api.md"
when = []
skills = []
next = { pr_opened = "human" }
"#;

struct CliHarness(PathBuf);

impl CliHarness {
    fn new() -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "supervisor-workflow-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("prompts"))?;
        let harness = Self(root);
        fs::write(harness.0.join("sources.json"), SOURCES)?;
        harness.write(BASE)?;
        fs::write(
            harness.0.join("prompts/start.md"),
            "Implement {{ticket.id}} in {{repo}}.",
        )?;
        fs::write(harness.0.join("prompts/api.md"), "Review {{repo}}.")?;
        Ok(harness)
    }

    fn write(&self, body: &str) -> Result<(), Box<dyn Error>> {
        fs::write(self.0.join("workflows.toml"), body)?;
        Ok(())
    }

    fn validate(&self) -> Result<Output, Box<dyn Error>> {
        Ok(Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["validate", "--config-dir"])
            .arg(&self.0)
            .output()?)
    }

    fn assert_validate_rejects(&self, diagnostic: &str) -> Result<(), Box<dyn Error>> {
        let output = self.validate()?;
        assert!(
            !output.status.success(),
            "validate accepted invalid configuration"
        );
        let message = String::from_utf8(output.stderr)?;
        assert!(
            message.contains(diagnostic),
            "expected {diagnostic:?}: {message}"
        );
        assert!(output.stdout.is_empty());
        Ok(())
    }
}

impl Drop for CliHarness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn validate_explains_missing_configuration() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["validate", "--config-dir", "/nonexistent-workflow-config"])
        .output()?;
    assert!(!output.status.success());
    let message = String::from_utf8(output.stderr)?;
    assert!(message.contains("cannot read"), "{message}");
    Ok(())
}

#[test]
fn validate_explains_missing_home_without_an_explicit_directory() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .arg("validate")
        .env_remove("HOME")
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("supply --config-dir PATH"));
    Ok(())
}

#[test]
fn valid_cli_and_default_home_directory() -> Result<(), Box<dyn Error>> {
    let harness = CliHarness::new()?;
    let output = harness.validate()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8(output.stdout)?.contains("valid"));
    let home = harness.0.join("home");
    let config = home.join(".config/agent-supervisor");
    fs::create_dir_all(config.join("prompts"))?;
    for path in ["sources.json", "workflows.toml", "prompts/start.md"] {
        fs::copy(harness.0.join(path), config.join(path))?;
    }
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .arg("validate")
        .env("HOME", home)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn validate_cli_reports_diagnostics_for_untrusted_paths_rules_and_budget()
-> Result<(), Box<dyn Error>> {
    let harness = CliHarness::new()?;
    harness.write(&BASE.replace("prompts/start.md", "../start.md"))?;
    harness.assert_validate_rejects("invalid trusted relative path")?;

    harness.write(&format!(
        "{BASE}\n[global.budget]\nmax_grok_bot_usage_percent = 0\n"
    ))?;
    harness.assert_validate_rejects("max_grok_bot_usage_percent")?;

    harness.write(&format!(
        "{BASE}\n[[rules]]\ncontext='work'\nforge='github'\nrepo='acme-corp/api'\n[rules.config]\npermissions=['approve']"
    ))?;
    harness.assert_validate_rejects("exact declared bot identity")?;

    harness.write(BASE)?;
    fs::write(harness.0.join("sources.json"), "{")?;
    harness.assert_validate_rejects("sources.json")?;
    fs::write(harness.0.join("sources.json"), SOURCES)?;

    fs::create_dir(harness.0.join(".git"))?;
    harness.assert_validate_rejects("outside worktrees")?;
    Ok(())
}

#[test]
fn validate_rejects_unknown_context_webhook_and_explain_reports_bound_destination()
-> Result<(), Box<dyn Error>> {
    let harness = CliHarness::new()?;
    harness.write(&format!(
        r#"{BASE}
[webhooks.work_bot]
url_env = "AGENT_SUPERVISOR_WEBHOOK_URL_WORK"
secret_env = "AGENT_SUPERVISOR_WEBHOOK_SECRET_WORK"

[contexts.work]
webhook = "unknown_bot"
"#
    ))?;
    harness.assert_validate_rejects("unknown webhook destination")?;

    harness.write(&format!(
        r#"{BASE}
[webhooks.work_bot]
url_env = "AGENT_SUPERVISOR_WEBHOOK_URL_WORK"
secret_env = "AGENT_SUPERVISOR_WEBHOOK_SECRET_WORK"

[contexts.work]
webhook = "work_bot"
"#
    ))?;
    let valid = harness.validate()?;
    assert!(
        valid.status.success(),
        "{}",
        String::from_utf8_lossy(&valid.stderr)
    );

    let explain = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["explain", "--json", "--config-dir"])
        .arg(&harness.0)
        .args([
            "--context",
            "work",
            "--repo",
            "acme-corp/api",
            "--state-dir",
        ])
        .arg(harness.0.join("state"))
        .output()?;
    assert!(
        explain.status.success(),
        "{}",
        String::from_utf8_lossy(&explain.stderr)
    );
    let result: Value = serde_json::from_slice(&explain.stdout)?;
    assert_eq!(
        result.pointer("/resolution/resolved/webhook"),
        Some(&json!("work_bot"))
    );
    assert_eq!(
        result.pointer("/resolution/fields/webhook/value"),
        Some(&json!("work_bot"))
    );
    assert_eq!(
        result.pointer("/resolution/fields/webhook/winner"),
        Some(&json!("contexts.work"))
    );
    Ok(())
}

#[test]
fn explain_reports_winning_fields_and_inherited_transitions() -> Result<(), Box<dyn Error>> {
    let harness = CliHarness::new()?;
    for rules in [[CONTEXT, OWNER, EXACT], [EXACT, CONTEXT, OWNER]] {
        harness.write(&format!("{BASE}{}", rules.concat()))?;
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["explain", "--json", "--config-dir"])
            .arg(&harness.0)
            .args([
                "--context",
                "work",
                "--repo",
                "acme-corp/api",
                "--bot",
                "work-bot",
                "--state-dir",
            ])
            .arg(harness.0.join("state"))
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let result: Value = serde_json::from_slice(&output.stdout)?;
        for (field, value, winner) in [
            ("caps.active_agents", json!(2), "work / Github / *"),
            ("caps.open_tasks", json!(6), "global.caps"),
            (
                "steps.ticket.start.priority",
                json!(100),
                "work / Github / acme-corp/api / work-bot",
            ),
            (
                "steps.ticket.start.on",
                json!(["issue_assigned"]),
                "work / Github / *",
            ),
            (
                "steps.ticket.start.skills",
                json!([]),
                "work / Github / acme-corp/api / work-bot",
            ),
            (
                "steps.ticket.start.action",
                json!("agent"),
                "global.workflow",
            ),
            (
                "steps.ticket.start.next.pr_opened",
                json!("human"),
                "work / Github / acme-corp/api / work-bot",
            ),
            (
                "steps.ticket.start.next.blocked",
                json!("human"),
                "global.workflow",
            ),
            ("prohibited", json!(["merge"]), "global.prohibited"),
        ] {
            let resolved = result
                .get("resolution")
                .and_then(|resolution| resolution.get("fields"))
                .and_then(|fields| fields.get(field))
                .ok_or("field")?;
            assert_eq!(resolved.get("value"), Some(&value), "{field}");
            assert_eq!(resolved.get("winner"), Some(&json!(winner)), "{field}");
        }
        assert!(!harness.0.join("state").exists());
    }
    Ok(())
}

#[test]
fn explain_reports_resolved_profile_and_origin() -> Result<(), Box<dyn Error>> {
    let harness = CliHarness::new()?;
    let base = BASE.replace(
        "[workflows.ticket.steps.start]",
        "[workflows.ticket.steps.start]\nprofile = \"qwen\"",
    );
    harness.write(&format!(
        r#"{base}
[profiles.qwen]
harness = "claude"
model = "qwen3-coder"
provider_pool = "local"
[profiles.oss]
harness = "claude"
model = "gpt-oss-120b"
provider_pool = "local"
[[rules]]
context = "work"
forge = "github"
repo = "acme-corp/api"
[rules.config.steps.ticket.start]
profile = "oss"
"#
    ))?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["explain", "--json", "--config-dir"])
        .arg(&harness.0)
        .args([
            "--context",
            "work",
            "--repo",
            "acme-corp/api",
            "--state-dir",
        ])
        .arg(harness.0.join("state"))
        .output()?;
    assert!(output.status.success());
    let explained: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        explained.pointer("/resolution/fields/steps.ticket.start.profile/value"),
        Some(&json!("oss"))
    );
    assert_eq!(
        explained.pointer("/resolution/fields/steps.ticket.start.profile/winner"),
        Some(&json!("work / Github / acme-corp/api"))
    );
    assert_eq!(
        explained.pointer("/resolution/resolved/profiles/oss/model"),
        Some(&json!("gpt-oss-120b"))
    );
    Ok(())
}

#[test]
fn explain_reports_ordered_profile_list_and_origin() -> Result<(), Box<dyn Error>> {
    let harness = CliHarness::new()?;
    let base = BASE.replace(
        "[workflows.ticket.steps.start]",
        "[workflows.ticket.steps.start]\nprofiles = [\"agy\", \"codex\"]",
    );
    harness.write(&format!(
        r#"{base}
[profiles.agy]
harness = "agy"
model = "gemini-4-neon-high"
provider_pool = "antigravity"
[profiles.codex]
harness = "codex"
model = "gpt-5"
provider_pool = "codex"
[profiles.cursor]
harness = "cursor"
model = "grok-4.7"
provider_pool = "cursor"
[[rules]]
context = "work"
forge = "github"
repo = "acme-corp/api"
[rules.config.steps.ticket.start]
profiles = ["cursor", "codex"]
"#
    ))?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["explain", "--json", "--config-dir"])
        .arg(&harness.0)
        .args([
            "--context",
            "work",
            "--repo",
            "acme-corp/api",
            "--state-dir",
        ])
        .arg(harness.0.join("state"))
        .output()?;
    assert!(output.status.success());
    let explained: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        explained.pointer("/resolution/fields/steps.ticket.start.profiles/value"),
        Some(&json!(["cursor", "codex"]))
    );
    assert_eq!(
        explained.pointer("/resolution/fields/steps.ticket.start.profiles/winner"),
        Some(&json!("work / Github / acme-corp/api"))
    );
    Ok(())
}

#[test]
fn pr_review_cli_help_lists_supported_forges_and_rejects_unknown_forge()
-> Result<(), Box<dyn Error>> {
    let help = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["pr-review", "--help"])
        .output()?;
    assert!(help.status.success());
    let stdout = String::from_utf8(help.stdout)?;
    assert!(stdout.contains("github"), "{stdout}");
    assert!(stdout.contains("bitbucket"), "{stdout}");

    let rejected = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "pr-review",
            "--config-dir",
            "/tmp",
            "--context",
            "work",
            "--forge",
            "gitlab",
            "--repo",
            "acme-corp/api",
            "--bot",
            "1001",
            "--pr",
            "1",
        ])
        .output()?;
    assert!(!rejected.status.success());
    let stderr = String::from_utf8(rejected.stderr)?;
    assert!(stderr.contains("gitlab"), "{stderr}");
    Ok(())
}
