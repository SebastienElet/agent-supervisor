use std::{
    error::Error,
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor::route::{Agent, CandidateStatus, RouteDecision};
use serde_json::{Value, json};

const USAGE_FIXTURES: [(&str, &str); 3] = [
    (
        "codex",
        include_str!("fixtures/codexbar/codex_usage_ok.json"),
    ),
    (
        "antigravity",
        include_str!("fixtures/codexbar/antigravity_usage_ok.json"),
    ),
    (
        "cursor",
        include_str!("fixtures/codexbar/cursor_usage_ok.json"),
    ),
];
const GUARD_FIXTURES: [(&str, &str); 4] = [
    (
        "codex-weekly",
        include_str!("fixtures/codexbar/codex_guard_ok.json"),
    ),
    (
        "antigravity-session",
        include_str!("fixtures/codexbar/antigravity_guard_ok.json"),
    ),
    (
        "cursor-session",
        include_str!("fixtures/codexbar/cursor_guard_session_ok.json"),
    ),
    (
        "cursor-weekly",
        include_str!("fixtures/codexbar/cursor_guard_weekly_ok.json"),
    ),
];
const CODEXBAR_RESPONSE: &str = r#"#!/bin/sh
set -eu
case "$1" in
  usage) /bin/cat "$QUOTA_FIXTURES/$3-usage.json"; exit "$USAGE_EXIT" ;;
  guard) /bin/cat "$QUOTA_FIXTURES/$3-$5.json"; exit "$GUARD_EXIT" ;;
  *) exit 99 ;;
esac
"#;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct QuotaFixture {
    path: PathBuf,
}

impl QuotaFixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-issue-018-{}-{id}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        let fixture = Self { path };
        for (provider, payload) in USAGE_FIXTURES {
            fixture.write(&format!("{provider}-usage.json"), payload)?;
        }
        for (window, payload) in GUARD_FIXTURES {
            fixture.write(&format!("{window}.json"), payload)?;
        }
        fixture.write("launches", "")?;
        for agent in ["codex", "agy", "cursor-agent"] {
            fixture.executable(
                agent,
                "#!/bin/sh\nprintf '%s\\n' \"$0\" >> \"$QUOTA_FIXTURES/launches\"\n",
            )?;
        }
        fixture.executable("codexbar", CODEXBAR_RESPONSE)?;
        Ok(fixture)
    }

    fn write(&self, name: &str, content: &str) -> Result<(), Box<dyn Error>> {
        fs::write(self.path.join(name), content)?;
        Ok(())
    }

    fn executable(&self, name: &str, script: &str) -> Result<(), Box<dyn Error>> {
        self.write(name, script)?;
        fs::set_permissions(self.path.join(name), fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    fn command(&self, usage_exit: i32, guard_exit: i32) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"));
        command
            .env_clear()
            .current_dir(&self.path)
            .env("PATH", &self.path)
            .env("QUOTA_FIXTURES", &self.path)
            .env("USAGE_EXIT", usage_exit.to_string())
            .env("GUARD_EXIT", guard_exit.to_string());
        command
    }

    fn route(&self, usage_exit: i32, guard_exit: i32) -> Result<RouteDecision, Box<dyn Error>> {
        let output = self
            .command(usage_exit, guard_exit)
            .args(["route", "--json"])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn assert_refused(&self, usage_exit: i32, guard_exit: i32) -> Result<(), Box<dyn Error>> {
        let decision = self.route(usage_exit, guard_exit)?;
        assert_eq!(decision.agent, Agent::None, "{decision:?}");
        assert_eq!(decision.provider, None);
        assert_eq!(decision.command, None);
        assert_eq!(decision.evaluations.len(), 3);
        for evaluation in decision.evaluations {
            assert_ne!(evaluation.status, CandidateStatus::Eligible);
            assert!(evaluation.reason.is_some());
        }
        let plain = self.command(usage_exit, guard_exit).arg("route").output()?;
        assert!(plain.status.success(), "{plain:?}");
        assert!(plain.stderr.is_empty(), "{plain:?}");
        assert_eq!(plain.stdout, b"none\n");
        assert!(fs::read_to_string(self.path.join("launches"))?.is_empty());
        Ok(())
    }
}

impl Drop for QuotaFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn known_quota_can_select_each_agent() -> Result<(), Box<dyn Error>> {
    for (available, expected) in [
        ("codex", Agent::Codex),
        ("antigravity", Agent::Agy),
        ("cursor", Agent::Grok),
    ] {
        let fixture = QuotaFixture::new()?;
        for (provider, _) in USAGE_FIXTURES {
            if provider != available {
                fixture.write(&format!("{provider}-usage.json"), "[]")?;
            }
        }
        let decision = fixture.route(0, 0)?;
        assert_eq!(decision.agent, expected);
        assert!(decision.command.is_some());
    }
    Ok(())
}

#[test]
fn usage_exit_1_or_69_rejects_valid_stdout_without_launching() -> Result<(), Box<dyn Error>> {
    for exit_code in [1, 69] {
        QuotaFixture::new()?.assert_refused(exit_code, 0)?;
    }
    Ok(())
}

#[test]
fn guard_exit_1_or_69_rejects_valid_stdout_without_launching() -> Result<(), Box<dyn Error>> {
    for exit_code in [1, 69] {
        QuotaFixture::new()?.assert_refused(0, exit_code)?;
    }
    Ok(())
}

#[test]
fn empty_or_invalid_json_refuses_without_launching() -> Result<(), Box<dyn Error>> {
    for payload in ["", " \n", "[]", "{}", "null", "{invalid"] {
        for usage in [true, false] {
            let fixture = QuotaFixture::new()?;
            if usage {
                for (provider, _) in USAGE_FIXTURES {
                    fixture.write(&format!("{provider}-usage.json"), payload)?;
                }
            } else {
                for (window, _) in GUARD_FIXTURES {
                    fixture.write(&format!("{window}.json"), payload)?;
                }
            }
            fixture.assert_refused(0, 0)?;
        }
    }
    Ok(())
}

#[test]
fn error_fields_reject_otherwise_valid_usage_without_launching() -> Result<(), Box<dyn Error>> {
    for location in ["/0", "/0/usage"] {
        for error in [Value::Null, json!({"message": "quota unavailable"})] {
            let fixture = QuotaFixture::new()?;
            for (provider, payload) in USAGE_FIXTURES {
                let mut value: Value = serde_json::from_str(payload)?;
                value
                    .pointer_mut(location)
                    .and_then(Value::as_object_mut)
                    .ok_or("missing usage fixture object")?
                    .insert("error".to_owned(), error.clone());
                fixture.write(&format!("{provider}-usage.json"), &value.to_string())?;
            }
            fixture.assert_refused(0, 0)?;
        }
    }
    Ok(())
}

#[test]
fn each_missing_usage_window_refuses_without_launching() -> Result<(), Box<dyn Error>> {
    for (provider, missing) in [
        ("codex", "secondary"),
        ("antigravity", "antigravity-quota-summary-gemini-5h"),
        ("antigravity", "antigravity-quota-summary-gemini-weekly"),
        ("cursor", "primary"),
        ("cursor", "secondary"),
        ("cursor", "tertiary"),
    ] {
        let fixture = QuotaFixture::new()?;
        for (candidate, payload) in USAGE_FIXTURES {
            if candidate != provider {
                fixture.write(&format!("{candidate}-usage.json"), "[]")?;
                continue;
            }
            let mut value: Value = serde_json::from_str(payload)?;
            let usage = value
                .pointer_mut("/0/usage")
                .and_then(Value::as_object_mut)
                .ok_or("missing usage fixture object")?;
            if provider == "antigravity" {
                usage
                    .get_mut("extraRateWindows")
                    .and_then(Value::as_array_mut)
                    .ok_or("missing extra windows in fixture")?
                    .retain(|window| window.get("id").and_then(Value::as_str) != Some(missing));
            } else {
                assert!(usage.remove(missing).is_some());
            }
            fixture.write(&format!("{provider}-usage.json"), &value.to_string())?;
        }
        fixture.assert_refused(0, 0)?;
    }
    Ok(())
}

#[test]
fn guard_error_or_missing_window_refuses_without_launching() -> Result<(), Box<dyn Error>> {
    for field in ["error", "window"] {
        let fixture = QuotaFixture::new()?;
        for (window, payload) in GUARD_FIXTURES {
            let mut value: Value = serde_json::from_str(payload)?;
            let guard = value
                .as_object_mut()
                .ok_or("invalid guard fixture object")?;
            if field == "error" {
                guard.insert(field.to_owned(), json!({"message": "quota unavailable"}));
            } else {
                assert!(guard.remove(field).is_some());
            }
            fixture.write(&format!("{window}.json"), &value.to_string())?;
        }
        fixture.assert_refused(0, 0)?;
    }
    Ok(())
}

#[test]
fn pipefail_preserves_quota_failure_through_a_pipeline() -> Result<(), Box<dyn Error>> {
    for exit_code in [1, 69] {
        let fixture = QuotaFixture::new()?;
        fixture.executable("codexbar-response", CODEXBAR_RESPONSE)?;
        fixture.executable(
            "codexbar",
            "#!/bin/bash\nset -euo pipefail\n\"$QUOTA_FIXTURES/codexbar-response\" \"$@\" | /bin/cat\n",
        )?;
        fixture.assert_refused(exit_code, 0)?;

        fixture.executable(
            "codexbar",
            "#!/bin/bash\nset -eu\n\"$QUOTA_FIXTURES/codexbar-response\" \"$@\" | /bin/cat\n",
        )?;
        let masked = fixture.route(exit_code, 0)?;
        assert_eq!(masked.agent, Agent::Codex);
        assert_eq!(masked.command, Some(vec!["codex".to_owned()]));
    }
    Ok(())
}
