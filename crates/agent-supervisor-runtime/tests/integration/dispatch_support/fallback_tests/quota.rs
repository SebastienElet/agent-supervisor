use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
};
use serde_json::{Value, json};

#[derive(Clone, Copy)]
pub(super) enum PoolQuota {
    Ok,
    ExceededUsage,
}

pub(super) struct ConfigurableQuota {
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
            Provider::Codex => {
                include_str!("../../../../../../tests/fixtures/codexbar/codex_usage_ok.json")
            }
            Provider::Antigravity => {
                include_str!("../../../../../../tests/fixtures/codexbar/antigravity_usage_ok.json")
            }
            Provider::Cursor => {
                include_str!("../../../../../../tests/fixtures/codexbar/cursor_usage_ok.json")
            }
        };
        let stdout = match self.state(provider) {
            PoolQuota::Ok => base.to_owned(),
            PoolQuota::ExceededUsage => with_used_percent(base, 95.0),
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout,
            stderr: String::new(),
        })
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        let base = match (provider, window) {
            (Provider::Codex, _) => {
                include_str!("../../../../../../tests/fixtures/codexbar/codex_guard_ok.json")
            }
            (Provider::Antigravity, _) => {
                include_str!("../../../../../../tests/fixtures/codexbar/antigravity_guard_ok.json")
            }
            (Provider::Cursor, GuardWindow::Session) => {
                include_str!(
                    "../../../../../../tests/fixtures/codexbar/cursor_guard_session_ok.json"
                )
            }
            (Provider::Cursor, GuardWindow::Weekly) => {
                include_str!(
                    "../../../../../../tests/fixtures/codexbar/cursor_guard_weekly_ok.json"
                )
            }
        };
        match self.state(provider) {
            PoolQuota::Ok => Ok(CommandOutput {
                exit_code: Some(0),
                stdout: base.to_owned(),
                stderr: String::new(),
            }),
            PoolQuota::ExceededUsage => Ok(CommandOutput {
                exit_code: Some(1),
                stdout: String::new(),
                stderr: "usage exceeded".to_owned(),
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
