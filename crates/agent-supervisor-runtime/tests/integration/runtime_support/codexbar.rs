use std::collections::HashMap;

use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
};

pub(crate) const CODEX_USAGE_OK: &str =
    include_str!("../../../../../tests/fixtures/codexbar/codex_usage_ok.json");
pub(crate) const CODEX_GUARD_OK: &str =
    include_str!("../../../../../tests/fixtures/codexbar/codex_guard_ok.json");
pub(crate) const CURSOR_USAGE_OK: &str =
    include_str!("../../../../../tests/fixtures/codexbar/cursor_usage_ok.json");
pub(crate) const CURSOR_GUARD_SESSION_OK: &str =
    include_str!("../../../../../tests/fixtures/codexbar/cursor_guard_session_ok.json");
pub(crate) const CURSOR_GUARD_WEEKLY_OK: &str =
    include_str!("../../../../../tests/fixtures/codexbar/cursor_guard_weekly_ok.json");
pub(crate) const ANTIGRAVITY_USAGE_OK: &str =
    include_str!("../../../../../tests/fixtures/codexbar/antigravity_usage_ok.json");
pub(crate) const ANTIGRAVITY_GUARD_OK: &str =
    include_str!("../../../../../tests/fixtures/codexbar/antigravity_guard_ok.json");

pub(crate) fn ok_output(stdout: impl Into<String>) -> CommandOutput {
    CommandOutput {
        exit_code: Some(0),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

pub(crate) struct StubCodexbar {
    usage: HashMap<Provider, Result<CommandOutput, RunnerError>>,
    guard: HashMap<(Provider, GuardWindow), Result<CommandOutput, RunnerError>>,
}

impl StubCodexbar {
    pub(crate) fn codex_eligible() -> Self {
        let mut usage = HashMap::new();
        usage.insert(Provider::Codex, Ok(ok_output(CODEX_USAGE_OK)));
        let mut guard = HashMap::new();
        guard.insert(
            (Provider::Codex, GuardWindow::Weekly),
            Ok(ok_output(CODEX_GUARD_OK)),
        );
        Self { usage, guard }
    }

    pub(crate) fn codex_and_cursor() -> Self {
        let mut stub = Self::codex_eligible();
        stub.usage
            .insert(Provider::Cursor, Ok(ok_output(CURSOR_USAGE_OK)));
        stub.guard.insert(
            (Provider::Codex, GuardWindow::Session),
            Ok(ok_output(CODEX_GUARD_OK)),
        );
        stub.guard.insert(
            (Provider::Cursor, GuardWindow::Session),
            Ok(ok_output(CODEX_GUARD_OK)),
        );
        stub.guard.insert(
            (Provider::Cursor, GuardWindow::Weekly),
            Ok(ok_output(CODEX_GUARD_OK)),
        );
        stub
    }

    pub(crate) fn all_providers() -> Self {
        let mut usage = HashMap::new();
        usage.insert(Provider::Codex, Ok(ok_output(CODEX_USAGE_OK)));
        usage.insert(Provider::Cursor, Ok(ok_output(CURSOR_USAGE_OK)));
        usage.insert(Provider::Antigravity, Ok(ok_output(ANTIGRAVITY_USAGE_OK)));
        let mut guard = HashMap::new();
        guard.insert(
            (Provider::Codex, GuardWindow::Session),
            Ok(ok_output(CODEX_GUARD_OK)),
        );
        guard.insert(
            (Provider::Codex, GuardWindow::Weekly),
            Ok(ok_output(CODEX_GUARD_OK)),
        );
        guard.insert(
            (Provider::Antigravity, GuardWindow::Session),
            Ok(ok_output(ANTIGRAVITY_GUARD_OK)),
        );
        guard.insert(
            (Provider::Antigravity, GuardWindow::Weekly),
            Ok(ok_output(ANTIGRAVITY_GUARD_OK)),
        );
        guard.insert(
            (Provider::Cursor, GuardWindow::Session),
            Ok(ok_output(CURSOR_GUARD_SESSION_OK)),
        );
        guard.insert(
            (Provider::Cursor, GuardWindow::Weekly),
            Ok(ok_output(CURSOR_GUARD_WEEKLY_OK)),
        );
        Self { usage, guard }
    }

    pub(crate) fn codex_eligible_with_cursor_usage(
        cursor_usage: Result<CommandOutput, RunnerError>,
    ) -> Self {
        let mut stub = Self::codex_eligible();
        stub.usage.insert(Provider::Cursor, cursor_usage);
        stub
    }

    pub(crate) fn with_cursor_only(cursor_usage: Result<CommandOutput, RunnerError>) -> Self {
        let mut usage = HashMap::new();
        usage.insert(Provider::Cursor, cursor_usage);
        Self {
            usage,
            guard: HashMap::new(),
        }
    }

    pub(crate) fn all_unavailable() -> Self {
        Self {
            usage: HashMap::new(),
            guard: HashMap::new(),
        }
    }
}

impl CodexbarRunner for StubCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        self.usage
            .get(&provider)
            .cloned()
            .unwrap_or_else(|| Err(RunnerError::SpawnFailed("codexbar unavailable".to_owned())))
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        self.guard
            .get(&(provider, window))
            .cloned()
            .unwrap_or_else(|| Err(RunnerError::SpawnFailed("codexbar unavailable".to_owned())))
    }
}
