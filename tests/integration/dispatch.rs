#[path = "../../crates/agent-supervisor-runtime/tests/integration/dispatch_support/mod.rs"]
#[expect(
    dead_code,
    reason = "CLI dispatch tests share only a subset of dispatch_support"
)]
mod dispatch_support;

use std::{error::Error, path::Path};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_process::route::RouteDecision;
use serde_json::Value;

use crate::{
    cli_support::{assert_success_json, assert_success_utf8, bin_command},
    fakes::StubCodexbar,
};

mod caps_and_resume;
mod fallback;
mod non_launching;
mod quota;

fn quota_route() -> RouteDecision {
    agent_supervisor_process::route::route_with_runner(&StubCodexbar::codex_eligible())
}

pub(crate) fn explain_text(state_dir: &Path, at: &Timestamp) -> Result<String, Box<dyn Error>> {
    let out = bin_command()
        .args(["explain", "--at", at.as_str(), "--state-dir"])
        .arg(state_dir)
        .output()?;
    assert_success_utf8(&out, "explain")
}

pub(crate) fn explain_json(state_dir: &Path, at: &Timestamp) -> Result<Value, Box<dyn Error>> {
    let out = bin_command()
        .args(["explain", "--json", "--at", at.as_str(), "--state-dir"])
        .arg(state_dir)
        .output()?;
    assert_success_json(&out, "explain --json")
}

pub(crate) fn top_view(
    state_dir: &Path,
    view: &str,
    at: &Timestamp,
) -> Result<String, Box<dyn Error>> {
    let out = bin_command()
        .args([
            "top",
            "--snapshot",
            "--view",
            view,
            "--at",
            at.as_str(),
            "--state-dir",
        ])
        .arg(state_dir)
        .output()?;
    assert_success_utf8(&out, &format!("top --view {view}"))
}
