pub(crate) mod builders;
pub(crate) mod commands;
mod commands_api;
pub(crate) mod harness;
pub(crate) mod multi_agent;
mod multi_agent_herdr;
pub(crate) mod scenario_fixtures;

use std::error::Error;

use agent_supervisor_domain::Timestamp;

pub(crate) use commands::Commands;
pub(crate) use harness::Harness;

pub(crate) type TestResult = Result<(), Box<dyn Error>>;
pub(crate) const REPO: &str = "acme-corp/service";
pub(crate) const WORK: &str = "acme-corp/service#1";
pub(crate) const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

pub(crate) fn now() -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse("2026-12-15T14:00:00Z")?)
}

pub(crate) fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

pub(crate) fn minute_ts(hour: u8, minute: u8) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(format!(
        "2026-12-15T{hour:02}:{minute:02}:00Z"
    ))?)
}
