pub use agent_supervisor_domain::{GrokBotUsageProbe, GrokBotUsageReading};
use serde_json::{Map, Value};

use crate::route::{CodexbarRunner, Provider, find_extra_rate_window, parse_percent_field};

pub const GROK_BOT_WINDOW_ID: &str = "cursor-grok-bot";

/// Strictly parses `codexbar usage --provider cursor --json` stdout and extracts the
/// `cursor-grok-bot` window usage.
///
/// # Errors
/// Returns an explanatory error string when output is empty, malformed, contains an `error` field,
/// mismatches the `cursor` provider, omits `cursor-grok-bot`, duplicates it, or carries an invalid
/// `usedPercent`.
pub fn parse_grok_bot_usage(stdout: &str) -> Result<GrokBotUsageReading, String> {
    if stdout.trim().is_empty() {
        return Err("empty codexbar cursor usage output".to_owned());
    }
    let root: Value = serde_json::from_str(stdout)
        .map_err(|err| format!("invalid JSON in codexbar cursor usage output: {err}"))?;
    let Some(entries) = root.as_array() else {
        return Err("codexbar cursor usage output must be a JSON array".to_owned());
    };
    let [first] = entries.as_slice() else {
        return Err(format!(
            "codexbar cursor usage output must contain exactly 1 entry, found {}",
            entries.len()
        ));
    };
    let Some(entry) = first.as_object() else {
        return Err("codexbar cursor usage entry must be a JSON object".to_owned());
    };
    if entry.contains_key("error") {
        return Err("codexbar cursor usage payload contains an `error` field".to_owned());
    }
    let found_provider = entry
        .get("provider")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            "codexbar cursor usage entry is missing string field `provider`".to_owned()
        })?;
    if found_provider != Provider::Cursor.as_str() {
        return Err(format!(
            "codexbar cursor usage provider mismatch: expected `cursor`, got `{found_provider}`"
        ));
    }
    let usage = entry
        .get("usage")
        .and_then(Value::as_object)
        .ok_or_else(|| "codexbar cursor usage entry is missing object field `usage`".to_owned())?;
    if usage.contains_key("error") {
        return Err("codexbar cursor usage object contains an `error` field".to_owned());
    }

    extract_grok_bot_window(usage)
}

/// Reads total Grok Bot usage via `codexbar usage --provider cursor --json` in fail-closed mode.
#[must_use]
pub fn read_grok_bot_usage(runner: &dyn CodexbarRunner) -> GrokBotUsageProbe {
    let output = match runner.run_usage(Provider::Cursor) {
        Ok(output) => output,
        Err(err) => {
            return GrokBotUsageProbe::Unknown {
                reason: err.to_string(),
            };
        }
    };

    if output.exit_code != Some(0) {
        let reason = output.exit_code.map_or_else(
            || "codexbar cursor usage terminated by signal".to_owned(),
            |code| format!("codexbar cursor usage exited with code {code}"),
        );
        return GrokBotUsageProbe::Unknown { reason };
    }

    match parse_grok_bot_usage(&output.stdout) {
        Ok(reading) => GrokBotUsageProbe::Available(reading),
        Err(reason) => GrokBotUsageProbe::Unknown { reason },
    }
}

fn extract_grok_bot_window(usage: &Map<String, Value>) -> Result<GrokBotUsageReading, String> {
    let window = find_extra_rate_window(usage, GROK_BOT_WINDOW_ID)?;
    let used_percent = parse_percent_field(window, "usedPercent", GROK_BOT_WINDOW_ID)?;
    let window_minutes = window.get("windowMinutes").and_then(Value::as_u64);
    let resets_at = window
        .get("resetsAt")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    Ok(GrokBotUsageReading {
        used_percent,
        window_minutes,
        resets_at,
    })
}
