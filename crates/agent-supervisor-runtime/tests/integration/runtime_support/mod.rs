pub mod adapter;
pub mod codexbar;
pub mod fixtures;
pub mod herdr;
pub mod temp_root;
pub mod webhook_server;
pub mod webhook_transport;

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
