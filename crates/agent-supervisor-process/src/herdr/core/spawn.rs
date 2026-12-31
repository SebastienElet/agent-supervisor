use std::path::{Path, PathBuf};

use agent_supervisor_domain::{AgentStatus, HerdrId};
use serde_json::{Value, json};

use super::{
    super::{
        AgentStartRequest, AgentStartResult, HerdrControlError, HerdrControlPort, StartedAgent,
    },
    control::{HerdrCoreControlAdapter, PendingCoreWorkspace},
    model::{
        CoreWaitResult, LABEL_CHECKOUT, LABEL_HARNESS, LABEL_MANAGED, LABEL_NAME, LABEL_REPO_ROOT,
        index_app_terminals, is_active_session_terminal, is_managed_terminal, map_terminal_status,
        terminal_checkout_path,
    },
};

const STARTUP_WAIT_TIMEOUT_SECS: &str = "8";

enum StartupReadiness {
    Ready(StartedAgent),
    NotReadyLive {
        started: StartedAgent,
        code: String,
        message: Option<String>,
    },
    PromptIdleTimeout(StartedAgent),
}

impl HerdrCoreControlAdapter<'_> {
    pub(super) fn label_terminal(
        &self,
        terminal_addr: &str,
        request: &AgentStartRequest<'_>,
        checkout: &Path,
        repo_root: Option<&Path>,
    ) {
        let mut labels = vec![
            format!("{LABEL_MANAGED}=1"),
            format!("{LABEL_HARNESS}={}", request.kind),
            format!("{LABEL_CHECKOUT}={}", checkout.to_string_lossy()),
        ];
        if !request.name.is_empty() {
            labels.push(format!("{LABEL_NAME}={}", request.name));
        }
        if let Some(root) = repo_root {
            labels.push(format!("{LABEL_REPO_ROOT}={}", root.to_string_lossy()));
        }
        let mut args = vec!["label", "--json", terminal_addr];
        args.extend(labels.iter().map(String::as_str));
        let _ = self.run_hc_json(&args);
    }

    pub(super) fn resolve_pane_after_spawn(
        &self,
        terminal_addr: &str,
    ) -> Result<HerdrId, HerdrControlError> {
        let raw_pane = self
            .read_app_world_best_effort()
            .and_then(|world| {
                index_app_terminals(&world)
                    .get(terminal_addr)
                    .map(|loc| loc.pane_id.clone())
            })
            .unwrap_or_else(|| terminal_addr.to_owned());
        HerdrId::core_pane(&raw_pane, terminal_addr).map_err(invalid_response)
    }

    fn terminal_shows_idle_agent_prompt(&self, terminal_addr: &str, kind: &str) -> bool {
        let args = [
            "read".to_owned(),
            "--lines".to_owned(),
            "20".to_owned(),
            terminal_addr.to_owned(),
        ];
        let Ok(output) = self.commands.run_text("hc", &args) else {
            return false;
        };
        screen_shows_idle_agent_prompt(kind, &output)
    }

    fn close_spawned_terminal(
        &self,
        pane_id: &HerdrId,
        terminal_addr: &str,
    ) -> Result<(), HerdrControlError> {
        if let Some(app_pane) = pane_id.core_pane_id()
            && app_pane != terminal_addr
        {
            let payload = json!({ "pane": app_pane }).to_string();
            let _ = self.run_app_json(&["do", "pane.close", &payload])?;
            return Ok(());
        }
        let _ = self.run_hc_json(&["kill", "--json", terminal_addr])?;
        let _ = self.run_hc_json(&["rm", "--json", terminal_addr])?;
        Ok(())
    }

    fn wait_for_startup_readiness(
        &self,
        started: StartedAgent,
        terminal_addr: &str,
        kind: &str,
    ) -> Result<StartupReadiness, HerdrControlError> {
        let raw = self.run_hc_json(&[
            "wait",
            "--json",
            "--timeout",
            STARTUP_WAIT_TIMEOUT_SECS,
            terminal_addr,
        ]);
        match raw {
            Ok(value) => {
                let wait: CoreWaitResult = serde_json::from_value(value).map_err(|err| {
                    HerdrControlError::InvalidResponse {
                        detail: format!("invalid hc wait response: {err}"),
                    }
                })?;
                if wait.ended
                    && wait.reason == "status"
                    && matches!(wait.status.as_deref(), Some("idle" | "done"))
                {
                    return Ok(StartupReadiness::Ready(started));
                }
                if wait.reason == "exit" {
                    return Err(HerdrControlError::CommandFailed {
                        detail: format!(
                            "herdr-core terminal {terminal_addr} exited during startup before reaching a ready prompt"
                        ),
                    });
                }
                if wait.reason == "timeout"
                    && wait.status.is_none()
                    && self.terminal_shows_idle_agent_prompt(terminal_addr, kind)
                {
                    return Ok(StartupReadiness::PromptIdleTimeout(started));
                }
                let code = match wait.status.as_deref() {
                    Some("blocked" | "error") => "agent_blocked".to_owned(),
                    _ if wait.reason == "timeout" => "timeout".to_owned(),
                    _ => "agent_not_ready".to_owned(),
                };
                let message = Some(format!(
                    "terminal {} ({}) status={}",
                    started.terminal_id,
                    wait.reason,
                    wait.status.as_deref().unwrap_or("none")
                ));
                Ok(StartupReadiness::NotReadyLive {
                    started,
                    code,
                    message,
                })
            }
            Err(err) => Ok(StartupReadiness::NotReadyLive {
                started,
                code: "timeout".to_owned(),
                message: Some(err.to_string()),
            }),
        }
    }

    pub(super) fn spawn_in_new_space(
        &self,
        pending: PendingCoreWorkspace,
        request: &AgentStartRequest<'_>,
        argv: &[String],
    ) -> Result<AgentStartResult, HerdrControlError> {
        let payload = json!({
            "name": pending.label,
            "folder": pending.checkout_path.to_string_lossy(),
            "argv": argv,
            "machine": "",
            "focus": false,
        })
        .to_string();
        let created = match self.run_app_json(&["do", "space.new", &payload]) {
            Ok(created) => created,
            Err(err) => {
                if pending.created_checkout {
                    self.restore_pending(pending);
                }
                return Err(err);
            }
        };
        let space_raw = created
            .get("space")
            .and_then(Value::as_str)
            .ok_or_else(|| HerdrControlError::InvalidResponse {
                detail: "herdr-app space.new response missing space ID".to_owned(),
            })?;
        let terminal_addr = created
            .get("terminal")
            .and_then(Value::as_str)
            .filter(|addr| !addr.contains('/'))
            .ok_or_else(|| HerdrControlError::InvalidResponse {
                detail: "herdr-app space.new response missing local terminal address".to_owned(),
            })?;
        let workspace_id = HerdrId::core_space(space_raw).map_err(invalid_response)?;
        let terminal_id = HerdrId::core_terminal(terminal_addr).map_err(invalid_response)?;
        self.label_terminal(
            terminal_addr,
            request,
            &pending.checkout_path,
            Some(&pending.repo_root),
        );
        let pane_id = self.resolve_pane_after_spawn(terminal_addr)?;
        let started = StartedAgent {
            workspace_id,
            terminal_id,
            pane_id,
            checkout_path: Some(pending.checkout_path.clone()),
        };
        match self.wait_for_startup_readiness(started, terminal_addr, request.kind)? {
            StartupReadiness::Ready(started) => Ok(AgentStartResult::Spawned(started)),
            StartupReadiness::NotReadyLive {
                started,
                code,
                message,
            } => Ok(AgentStartResult::NotReadyLive {
                started,
                code,
                message,
            }),
            StartupReadiness::PromptIdleTimeout(started) => {
                match self.close_workspace(&started.workspace_id) {
                    Ok(()) => {
                        if pending.created_checkout {
                            self.restore_pending(pending);
                        }
                        Err(HerdrControlError::CommandFailed {
                            detail: format!(
                                "herdr-core terminal {} timed out waiting for status while showing an idle agent prompt; closed orphaned terminal",
                                started.terminal_id
                            ),
                        })
                    }
                    Err(close_err) => Err(HerdrControlError::CommandFailed {
                        detail: format!(
                            "herdr-core terminal {} timed out waiting for status while showing an idle agent prompt (closing {} failed: {close_err})",
                            started.terminal_id, started.workspace_id
                        ),
                    }),
                }
            }
        }
    }

    pub(super) fn spawn_in_existing_space(
        &self,
        request: &AgentStartRequest<'_>,
        argv: &[String],
    ) -> Result<AgentStartResult, HerdrControlError> {
        let old_pane = HerdrId::parse(request.pane_id).map_err(invalid_response)?;
        let old_app_pane =
            old_pane
                .core_pane_id()
                .ok_or_else(|| HerdrControlError::InvalidResponse {
                    detail: format!("invalid Herdr Core pane identifier '{}'", request.pane_id),
                })?;
        let old_term =
            old_pane
                .core_terminal_address()
                .ok_or_else(|| HerdrControlError::InvalidResponse {
                    detail: format!("invalid Herdr Core pane identifier '{}'", request.pane_id),
                })?;
        let old_terminal = self.get_local_terminal(old_term)?;
        if let Some(terminal) = old_terminal.as_ref()
            && is_active_session_terminal(terminal)
        {
            return Err(HerdrControlError::Api {
                code: "agent_busy".to_owned(),
                message: Some(format!(
                    "refusing to replace active Herdr Core session on terminal '{old_term}'"
                )),
                raw: format!("terminal '{old_term}' is active"),
            });
        }
        let world = self.read_app_world_best_effort();
        let app_index = world.as_ref().map(index_app_terminals).unwrap_or_default();
        let loc = app_index
            .get(old_term)
            .ok_or_else(|| HerdrControlError::CommandFailed {
                detail: format!("Herdr App space not found for terminal {old_term}"),
            })?;
        let checkout = old_terminal
            .as_ref()
            .and_then(|terminal| terminal_checkout_path(terminal, Some(loc)))
            .unwrap_or_else(|| PathBuf::from(&loc.space_folder));
        let payload = json!({
            "space": loc.space_id,
            "folder": checkout.to_string_lossy(),
            "argv": argv,
            "focus": false,
        })
        .to_string();
        let created = self.run_app_json(&["do", "tab.new", &payload])?;
        let terminal_addr = created
            .get("terminal")
            .and_then(Value::as_str)
            .filter(|addr| !addr.contains('/'))
            .ok_or_else(|| HerdrControlError::InvalidResponse {
                detail: "herdr-app tab.new response missing local terminal address".to_owned(),
            })?;
        self.label_terminal(terminal_addr, request, &checkout, None);
        let can_close_old_pane = old_terminal.as_ref().is_some_and(|terminal| {
            is_managed_terminal(terminal)
                && matches!(
                    map_terminal_status(terminal),
                    AgentStatus::Idle | AgentStatus::Done
                )
        });
        if can_close_old_pane {
            let close_payload = json!({ "pane": old_app_pane }).to_string();
            let _ = self.run_app_json(&["do", "pane.close", &close_payload]);
        }
        let workspace_id = HerdrId::core_space(&loc.space_id).map_err(invalid_response)?;
        let terminal_id = HerdrId::core_terminal(terminal_addr).map_err(invalid_response)?;
        let pane_id = self.resolve_pane_after_spawn(terminal_addr)?;
        let started = StartedAgent {
            workspace_id,
            terminal_id,
            pane_id,
            checkout_path: Some(checkout),
        };
        match self.wait_for_startup_readiness(started, terminal_addr, request.kind)? {
            StartupReadiness::Ready(started) => Ok(AgentStartResult::Spawned(started)),
            StartupReadiness::NotReadyLive {
                started,
                code,
                message,
            } => Ok(AgentStartResult::NotReadyLive {
                started,
                code,
                message,
            }),
            StartupReadiness::PromptIdleTimeout(started) => {
                match self.close_spawned_terminal(&started.pane_id, terminal_addr) {
                    Ok(()) => Err(HerdrControlError::CommandFailed {
                        detail: format!(
                            "herdr-core terminal {} timed out waiting for status while showing an idle agent prompt; closed orphaned terminal",
                            started.terminal_id
                        ),
                    }),
                    Err(close_err) => Err(HerdrControlError::CommandFailed {
                        detail: format!(
                            "herdr-core terminal {} timed out waiting for status while showing an idle agent prompt (closing {} failed: {close_err})",
                            started.terminal_id, started.pane_id
                        ),
                    }),
                }
            }
        }
    }
}

fn screen_shows_idle_agent_prompt(kind: &str, output: &str) -> bool {
    const DIALOG_CUES: &[&str] = &[
        "enter to confirm",
        "enter to continue",
        "enter to select",
        "esc to cancel",
        "↑/↓ to navigate",
        "do you trust",
        "do you want to",
        "choose the text style",
    ];
    let lower = output.to_ascii_lowercase();
    if DIALOG_CUES.iter().any(|cue| lower.contains(cue)) {
        return false;
    }
    output.lines().any(|line| {
        let line = line.trim_end_matches('\r');
        let rest = match kind {
            "claude" => line.strip_prefix('❯'),
            "codex" => line.strip_prefix('›'),
            _ => line.strip_prefix('❯').or_else(|| line.strip_prefix('›')),
        };
        let Some(rest) = rest else {
            return false;
        };
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return false;
        }
        !is_numbered_menu_choice(rest.trim_start())
    })
}

fn is_numbered_menu_choice(text: &str) -> bool {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && text[digits..].starts_with('.')
}

pub(super) fn invalid_response(err: impl std::fmt::Display) -> HerdrControlError {
    HerdrControlError::InvalidResponse {
        detail: err.to_string(),
    }
}

pub(super) fn extract_terminal_addr(pane_or_terminal: &str) -> Result<&str, HerdrControlError> {
    let _ = HerdrId::parse(pane_or_terminal).map_err(invalid_response)?;
    if let Some(rest) = pane_or_terminal.strip_prefix("hc:pane:")
        && let Some((_, addr)) = rest.split_once(':')
        && !addr.is_empty()
        && !addr.contains('/')
    {
        return Ok(addr);
    }
    if let Some(addr) = pane_or_terminal
        .strip_prefix("hc:detached:")
        .or_else(|| pane_or_terminal.strip_prefix("hc:"))
        && !addr.is_empty()
        && !addr.contains(':')
        && !addr.contains('/')
    {
        return Ok(addr);
    }
    Err(HerdrControlError::InvalidResponse {
        detail: format!("invalid Herdr Core terminal target '{pane_or_terminal}'"),
    })
}

pub(super) fn map_core_cli_error(raw: String) -> HerdrControlError {
    let trimmed = raw.trim();
    let payload = trimmed
        .strip_prefix("hc rejected operation:")
        .or_else(|| trimmed.strip_prefix("herdr-app rejected operation:"))
        .map_or(trimmed, str::trim);
    if let Ok(parsed) = serde_json::from_str::<Value>(payload)
        && let Some(kind) = parsed
            .pointer("/error/kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        let code = match kind {
            "blocked" => "agent_blocked",
            other => other,
        };
        let message = parsed
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        return HerdrControlError::Api {
            code: code.to_owned(),
            message,
            raw,
        };
    }
    HerdrControlError::CommandFailed { detail: raw }
}

pub(super) fn paths_match(left: &Path, right: &Path) -> bool {
    left == right
        || matches!(
            (left.canonicalize(), right.canonicalize()),
            (Ok(l), Ok(r)) if l == r
        )
}
