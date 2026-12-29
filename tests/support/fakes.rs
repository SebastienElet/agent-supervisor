use std::error::Error;

use agent_supervisor_domain::Timestamp;

#[path = "adapter.rs"]
pub(crate) mod adapter;
#[path = "codexbar.rs"]
pub(crate) mod codexbar;
#[path = "herdr.rs"]
pub(crate) mod herdr;

pub(crate) use adapter::{RecordingDispatcher, StaticAdapter as StubAdapter, empty_github_adapter};
pub(crate) use codexbar::{
    CODEX_GUARD_OK, CODEX_USAGE_OK, CURSOR_USAGE_OK, StubCodexbar, cursor_fixture_with_grok_bot,
};
pub(crate) use herdr::{HERDR_EMPTY_FIXTURE, StaticHerdr};

pub(crate) const GITHUB_COMPLETE_FIXTURE: &str =
    include_str!("../fixtures/github_graphql_complete.json");

pub(crate) fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

pub(crate) fn ephemeral_test_key(label: &str) -> String {
    format!("unit-test-key-{label}-{}", std::process::id())
}
