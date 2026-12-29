pub mod builders;
pub mod commands;
mod commands_api;
pub mod harness;
pub mod multi_agent;
mod multi_agent_herdr;
pub mod scenario_fixtures;

use std::error::Error;

use agent_supervisor_domain::Timestamp;

pub use commands::Commands;
pub use harness::Harness;

pub type TestResult = Result<(), Box<dyn Error>>;
pub const REPO: &str = "acme-corp/service";
pub const WORK: &str = "acme-corp/service#1";
pub const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

pub fn now() -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse("2026-12-15T14:00:00Z")?)
}

pub fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

pub fn minute_ts(hour: u8, minute: u8) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(format!(
        "2026-12-15T{hour:02}:{minute:02}:00Z"
    ))?)
}
