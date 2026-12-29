pub(crate) mod adapter;
pub(crate) mod codexbar;
pub(crate) mod fixtures;
pub(crate) mod herdr;
pub(crate) mod temp_root;
pub(crate) mod webhook_server;
pub(crate) mod webhook_transport;

use std::error::Error;

use agent_supervisor_domain::{CommitSha, Timestamp};

pub(crate) type TestResult = Result<(), Box<dyn Error>>;

pub(crate) fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

pub(crate) fn sha(ch: char) -> Result<CommitSha, Box<dyn Error>> {
    Ok(CommitSha::parse(
        std::iter::repeat_n(ch, 40).collect::<String>(),
    )?)
}
