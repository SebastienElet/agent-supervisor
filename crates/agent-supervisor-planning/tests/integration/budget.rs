use std::error::Error;

use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::budget::{GrokBotUsageProbe, GrokBotUsageReading};

pub(crate) type TestResult = Result<(), Box<dyn Error>>;

pub(crate) fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

pub(crate) const fn available_probe(used_percent: f64) -> GrokBotUsageProbe {
    GrokBotUsageProbe::Available(GrokBotUsageReading {
        used_percent,
        window_minutes: Some(10_080),
        resets_at: None,
    })
}

pub(crate) fn assert_approx(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "expected {expected}, got {actual}"
    );
}

mod caps;
mod reporting;
mod timezone;
