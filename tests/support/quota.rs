use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
};
use serde_json::{Value, json};

const CODEX_USAGE_OK: &str = include_str!("../fixtures/codexbar/codex_usage_ok.json");
const CODEX_GUARD_OK: &str = include_str!("../fixtures/codexbar/codex_guard_ok.json");
const CURSOR_USAGE_OK: &str = include_str!("../fixtures/codexbar/cursor_usage_ok.json");
const CURSOR_GUARD_SESSION_OK: &str =
    include_str!("../fixtures/codexbar/cursor_guard_session_ok.json");
const CURSOR_GUARD_WEEKLY_OK: &str =
    include_str!("../fixtures/codexbar/cursor_guard_weekly_ok.json");
const ANTIGRAVITY_USAGE_OK: &str = include_str!("../fixtures/codexbar/antigravity_usage_ok.json");
const ANTIGRAVITY_GUARD_OK: &str = include_str!("../fixtures/codexbar/antigravity_guard_ok.json");

#[derive(Clone, Copy)]
pub(crate) enum PoolQuota {
    Ok,
    ExceededUsage,
    ExceededPlanningCeiling,
    ExceededGuard,
    Unavailable,
}

pub(crate) struct ConfigurableQuota {
    pub codex: PoolQuota,
    pub antigravity: PoolQuota,
    pub cursor: PoolQuota,
}

impl ConfigurableQuota {
    const fn state(&self, provider: Provider) -> PoolQuota {
        match provider {
            Provider::Codex => self.codex,
            Provider::Antigravity => self.antigravity,
            Provider::Cursor => self.cursor,
        }
    }
}

impl CodexbarRunner for ConfigurableQuota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        let base = match provider {
            Provider::Codex => CODEX_USAGE_OK,
            Provider::Antigravity => ANTIGRAVITY_USAGE_OK,
            Provider::Cursor => CURSOR_USAGE_OK,
        };
        match self.state(provider) {
            PoolQuota::Ok | PoolQuota::ExceededGuard => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: base.to_owned(),
                stderr: String::new(),
            }),
            PoolQuota::ExceededUsage => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: with_used_percent(base, 95.0),
                stderr: String::new(),
            }),
            PoolQuota::ExceededPlanningCeiling => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: with_used_percent(base, 87.0),
                stderr: String::new(),
            }),
            PoolQuota::Unavailable => Err(RunnerError::SpawnFailed(format!(
                "{provider} codexbar unavailable"
            ))),
        }
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        let base = match (provider, window) {
            (Provider::Codex, _) => CODEX_GUARD_OK,
            (Provider::Antigravity, _) => ANTIGRAVITY_GUARD_OK,
            (Provider::Cursor, GuardWindow::Session) => CURSOR_GUARD_SESSION_OK,
            (Provider::Cursor, GuardWindow::Weekly) => CURSOR_GUARD_WEEKLY_OK,
        };
        match self.state(provider) {
            PoolQuota::Ok => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: base.to_owned(),
                stderr: String::new(),
            }),
            PoolQuota::ExceededPlanningCeiling => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: with_remaining_percent(base, 13.0),
                stderr: String::new(),
            }),
            PoolQuota::ExceededGuard => Ok(CommandOutput {
                exit_code: Some(1),
                stdout: String::new(),
                stderr: "insufficient quota".to_owned(),
            }),
            PoolQuota::ExceededUsage => Ok(CommandOutput {
                exit_code: Some(1),
                stdout: String::new(),
                stderr: "usage exceeded".to_owned(),
            }),
            PoolQuota::Unavailable => Ok(CommandOutput {
                exit_code: Some(69),
                stdout: String::new(),
                stderr: "unavailable".to_owned(),
            }),
        }
    }
}

fn with_used_percent(raw: &str, percent: f64) -> String {
    let mut value: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    if let Some(usage) = value.pointer_mut("/0/usage") {
        for field in ["primary", "secondary"] {
            if let Some(window) = usage.get_mut(field).and_then(Value::as_object_mut) {
                window.insert("usedPercent".to_owned(), json!(percent));
            }
        }
        if let Some(extras) = usage
            .get_mut("extraRateWindows")
            .and_then(Value::as_array_mut)
        {
            for extra in extras {
                if let Some(window) = extra.get_mut("window").and_then(Value::as_object_mut) {
                    window.insert("usedPercent".to_owned(), json!(percent));
                }
            }
        }
    }
    value.to_string()
}

fn with_remaining_percent(raw: &str, remaining: f64) -> String {
    let mut value: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert("remainingPercent".to_owned(), json!(remaining));
    }
    value.to_string()
}
