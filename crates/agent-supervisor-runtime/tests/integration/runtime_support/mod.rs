pub mod fixtures;
pub mod temp_root;
#[path = "../../../../../tests/support/webhook_server.rs"]
#[expect(
    dead_code,
    reason = "shared webhook server helpers are used selectively across workspace crates"
)]
pub mod webhook_server;
pub mod webhook_transport;

pub use crate::fakes::{adapter, codexbar, herdr};

use std::error::Error;

use agent_supervisor_domain::{CommitSha, Timestamp};

pub type TestResult = Result<(), Box<dyn Error>>;

pub fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

pub fn sha(ch: char) -> Result<CommitSha, Box<dyn Error>> {
    Ok(CommitSha::parse(
        std::iter::repeat_n(ch, 40).collect::<String>(),
    )?)
}
