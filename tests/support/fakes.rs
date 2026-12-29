use std::error::Error;

use agent_supervisor_domain::Timestamp;

#[path = "adapter.rs"]
pub mod adapter;
#[path = "codexbar.rs"]
pub mod codexbar;
#[path = "herdr.rs"]
pub mod herdr;

pub use adapter::{RecordingDispatcher, StaticAdapter as StubAdapter, empty_github_adapter};
pub use codexbar::{
    CODEX_GUARD_OK, CODEX_USAGE_OK, CURSOR_USAGE_OK, StubCodexbar, cursor_fixture_with_grok_bot,
};
pub use herdr::{HERDR_EMPTY_FIXTURE, StaticHerdr};

pub const GITHUB_COMPLETE_FIXTURE: &str = include_str!("../fixtures/github_graphql_complete.json");

pub fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

pub fn ephemeral_test_key(label: &str) -> String {
    format!("unit-test-key-{label}-{}", std::process::id())
}
