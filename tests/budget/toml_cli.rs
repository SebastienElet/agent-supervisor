use super::*;

struct CliBudgetEnv {
    tmp: TempDir,
    config_dir: PathBuf,
    state_dir: PathBuf,
    gh_file: PathBuf,
    cursor_usage_file: PathBuf,
    path_env: String,
}

impl CliBudgetEnv {
    fn write_config(config_dir: &Path, budget_toml: &str) -> Result<(), Box<dyn Error>> {
        fs::create_dir_all(config_dir.join("prompts"))?;
        fs::write(
            config_dir.join("sources.json"),
            serde_json::to_vec(&json!({
                "github_repos": ["acme/service"],
                "planning": {
                    "repositories": {
                        "acme/service": { "policy": "trusted", "user": "work-bot" }
                    }
                },
                "contexts": {
                    "work": {
                        "github": {
                            "repos": ["acme/service"],
                            "bots": ["work-bot"]
                        }
                    }
                }
            }))?,
        )?;
        fs::write(config_dir.join("prompts/start.md"), "Work on {{repo}}.")?;
        fs::write(
            config_dir.join("workflows.toml"),
            format!(
                r#"version = 1
skills = ["implement"]

[global]
prohibited = ["merge"]
{budget_toml}
[global.defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo"]
"#
            ),
        )?;
        Ok(())
    }

    fn new(label: &str, budget_toml: &str) -> Result<Self, Box<dyn Error>> {
        let tmp = TempDir::new(label)?;
        let root = tmp.path();
        let bin_dir = root.join("bin");
        let state_dir = root.join("state");
        let config_dir = root.join("config");
        fs::create_dir_all(&bin_dir)?;
        Self::write_config(&config_dir, budget_toml)?;

        let herdr_file = root.join("herdr.json");
        let gh_file = root.join("gh.json");
        let codex_usage_file = root.join("codex_usage.json");
        let codex_guard_file = root.join("codex_guard.json");
        let cursor_usage_file = root.join("cursor_usage.json");

        fs::write(&herdr_file, HERDR_EMPTY_FIXTURE)?;
        let mut gh: Value =
            serde_json::from_str(include_str!("../fixtures/github_graphql_complete.json"))?;
        for repository in gh
            .get_mut("data")
            .and_then(Value::as_object_mut)
            .ok_or("data")?
            .values_mut()
        {
            if let Some(repository) = repository.as_object_mut() {
                repository.remove("issues");
            }
        }
        fs::write(&gh_file, serde_json::to_vec(&gh)?)?;
        fs::write(&codex_usage_file, CODEX_USAGE_OK)?;
        fs::write(&codex_guard_file, CODEX_GUARD_OK)?;
        fs::write(
            &cursor_usage_file,
            cursor_fixture_with_grok_bot(&json!(94.7))?,
        )?;

        write_executable(
            &bin_dir.join("herdr"),
            &format!("#!/bin/sh\ncat '{}'\n", herdr_file.display()),
        )?;
        write_executable(
            &bin_dir.join("gh"),
            &format!(
                "#!/bin/sh\ncat > /dev/null\nprintf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\ncat '{}'\n",
                gh_file.display()
            ),
        )?;
        write_executable(
            &bin_dir.join("codexbar"),
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"usage\" ] && [ \"$3\" = \"cursor\" ]; then\n  if [ ! -f '{0}' ]; then exit 1; fi\n  cat '{0}'\n  exit 0\nfi\nif [ \"$1\" = \"usage\" ]; then cat '{1}'; exit 0; fi\nif [ \"$1\" = \"guard\" ]; then cat '{2}'; exit 0; fi\nexit 1\n",
                cursor_usage_file.display(),
                codex_usage_file.display(),
                codex_guard_file.display()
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
            state_dir,
            gh_file,
            cursor_usage_file,
            path_env,
        })
    }

    fn set_grok_usage(&self, used_percent: Option<f64>) -> Result<(), Box<dyn Error>> {
        if let Some(percent) = used_percent {
            fs::write(
                &self.cursor_usage_file,
                cursor_fixture_with_grok_bot(&json!(percent))?,
            )?;
        } else if self.cursor_usage_file.exists() {
            fs::remove_file(&self.cursor_usage_file)?;
        }
        Ok(())
    }

    fn append_comment(&self, comment_id: &str) -> Result<(), Box<dyn Error>> {
        let mut gh: Value = serde_json::from_slice(&fs::read(&self.gh_file)?)?;
        let comments = gh
            .pointer_mut("/data/r0/pullRequests/nodes/0/comments/nodes")
            .and_then(Value::as_array_mut)
            .ok_or("expected comments array")?;
        comments.push(json!({
            "id": comment_id,
            "author": { "login": "reviewer" },
            "createdAt": "2026-12-15T14:05:00Z",
            "updatedAt": "2026-12-15T14:05:00Z"
        }));
        fs::write(&self.gh_file, serde_json::to_vec(&gh)?)?;
        Ok(())
    }

    fn run_command(&self, extra_args: &[&str]) -> Result<std::process::Output, Box<dyn Error>> {
        Ok(Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(extra_args)
            .args(["--no-issues", "--json", "--config"])
            .arg(self.config_dir.join("sources.json"))
            .arg("--state-dir")
            .arg(&self.state_dir)
            .env_clear()
            .env("HOME", self.tmp.path())
            .env("PATH", &self.path_env)
            .output()?)
    }

    fn run_report(&self, extra_args: &[&str]) -> Result<RunReport, Box<dyn Error>> {
        let output = self.run_command(extra_args)?;
        assert!(
            output.status.success(),
            "{extra_args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn top_snapshot(&self, view: &str) -> Result<String, Box<dyn Error>> {
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([
                "top",
                "--snapshot",
                "--dry-run",
                "--view",
                view,
                "--state-dir",
            ])
            .arg(&self.state_dir)
            .env_clear()
            .env("HOME", self.tmp.path())
            .env("PATH", &self.path_env)
            .output()?;
        assert!(
            output.status.success(),
            "top failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }
    fn status_json(&self) -> Result<Value, Box<dyn Error>> {
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["status", "--json", "--dry-run", "--state-dir"])
            .arg(&self.state_dir)
            .env_clear()
            .env("HOME", self.tmp.path())
            .env("PATH", &self.path_env)
            .output()?;
        assert!(
            output.status.success(),
            "status failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }
}

#[test]
fn cli_run_allows_high_and_unknown_grok_bot_usage_when_toml_limit_is_absent()
-> Result<(), Box<dyn Error>> {
    for (label, usage) in [("absent-high", Some(94.7)), ("absent-unknown", None)] {
        let env = CliBudgetEnv::new(label, "")?;
        env.set_grok_usage(usage)?;
        let baseline = env.run_report(&["run", "--dry-run"])?;
        assert_eq!(baseline.counters.wakeups, 0);

        env.append_comment("IC_ABSENT_1")?;
        let report = env.run_report(&["run", "--dry-run"])?;
        assert!(report.budget_deferral.is_none(), "{label}: {report:?}");
        assert_eq!(report.counters.wakeups, 1, "{label}: {report:?}");
    }
    Ok(())
}

#[test]
fn cli_run_tick_and_top_enforce_and_surface_configured_above_85_toml_limit()
-> Result<(), Box<dyn Error>> {
    let env = CliBudgetEnv::new(
        "configured-95",
        "[global.budget]\nmax_grok_bot_usage_percent = 95\n",
    )?;
    let _ = env.run_report(&["run", "--dry-run"])?;
    let _ = env.run_report(&["run", "--observation-only"])?;
    env.append_comment("IC_CONFIGURED_1")?;

    env.set_grok_usage(Some(95.0))?;
    let preview = env.run_report(&["tick", "--dry-run"])?;
    assert_eq!(
        preview.budget_deferral.as_ref().map(|d| d.reason),
        Some(BudgetBlockReason::GrokBotUsageExceeded)
    );
    assert_approx(
        preview
            .budget_deferral
            .as_ref()
            .ok_or("expected preview budget_deferral")?
            .grok_bot_limit_percent,
        95.0,
    );

    let deferred = env.run_report(&["run", "--dry-run"])?;
    assert_eq!(deferred.counters.wakeups, 0);
    assert_eq!(
        deferred.budget_deferral.as_ref().map(|d| d.reason),
        Some(BudgetBlockReason::GrokBotUsageExceeded)
    );
    let top_all = env.top_snapshot("all")?;
    assert!(
        top_all.contains("Supervisor pass") && top_all.contains("DEFERRED"),
        "expected top all view to surface DEFERRED pass:\n{top_all}"
    );
    assert_eq!(
        env.status_json()?.pointer("/last_attempt/deferred_by"),
        Some(&json!("grok_bot_usage_exceeded"))
    );

    env.set_grok_usage(None)?;
    let unknown = env.run_report(&["run", "--dry-run"])?;
    assert_eq!(unknown.counters.wakeups, 0);
    assert_eq!(
        unknown.budget_deferral.as_ref().map(|d| d.reason),
        Some(BudgetBlockReason::GrokBotUsageUnknown)
    );
    assert_eq!(
        env.status_json()?.pointer("/last_attempt/deferred_by"),
        Some(&json!("grok_bot_usage_unknown"))
    );

    env.set_grok_usage(Some(94.7))?;
    let delivered = env.run_report(&["run", "--dry-run"])?;
    assert!(delivered.budget_deferral.is_none(), "{delivered:?}");
    assert_eq!(delivered.counters.wakeups, 1, "{delivered:?}");
    Ok(())
}

#[test]
fn cli_run_accepts_limit_100_and_rejects_invalid_toml_limit() -> Result<(), Box<dyn Error>> {
    let env_100 = CliBudgetEnv::new(
        "configured-100",
        "[global.budget]\nmax_grok_bot_usage_percent = 100\n",
    )?;
    let _ = env_100.run_report(&["run", "--dry-run"])?;
    env_100.append_comment("IC_LIMIT_100")?;

    env_100.set_grok_usage(Some(100.0))?;
    let blocked = env_100.run_report(&["run", "--dry-run"])?;
    assert_eq!(
        blocked.budget_deferral.as_ref().map(|d| d.reason),
        Some(BudgetBlockReason::GrokBotUsageExceeded)
    );

    env_100.set_grok_usage(Some(99.9))?;
    let allowed = env_100.run_report(&["run", "--dry-run"])?;
    assert!(allowed.budget_deferral.is_none());
    assert_eq!(allowed.counters.wakeups, 1);

    let invalid = CliBudgetEnv::new(
        "invalid-105",
        "[global.budget]\nmax_grok_bot_usage_percent = 105\n",
    )?;
    let output = invalid.run_command(&["run", "--dry-run"])?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("max_grok_bot_usage_percent"));
    Ok(())
}
