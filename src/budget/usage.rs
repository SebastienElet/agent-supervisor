use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::route::{CodexbarRunner, Provider};

pub const GROK_BOT_WINDOW_ID: &str = "cursor-grok-bot";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrokBotUsageReading {
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_minutes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum GrokBotUsageProbe {
    Available(GrokBotUsageReading),
    Unknown { reason: String },
}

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
    let extras = usage
        .get("extraRateWindows")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing required array `usage.extraRateWindows`".to_owned())?;

    let mut matched: Option<&Map<String, Value>> = None;
    for entry in extras {
        let Some(entry_obj) = entry.as_object() else {
            return Err("invalid non-object entry in `usage.extraRateWindows`".to_owned());
        };
        if entry_obj.get("id").and_then(Value::as_str) == Some(GROK_BOT_WINDOW_ID) {
            if matched.is_some() {
                return Err(format!(
                    "duplicate extra rate window `{GROK_BOT_WINDOW_ID}` in `usage.extraRateWindows`"
                ));
            }
            matched = Some(entry_obj);
        }
    }

    let entry = matched.ok_or_else(|| format!("missing required window `{GROK_BOT_WINDOW_ID}`"))?;
    let window = entry
        .get("window")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("window `{GROK_BOT_WINDOW_ID}` is missing object field `window`"))?;

    let used_percent = parse_non_negative_percent(window, "usedPercent", GROK_BOT_WINDOW_ID)?;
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

fn parse_non_negative_percent(
    obj: &Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<f64, String> {
    let value = obj
        .get(field)
        .ok_or_else(|| format!("missing required numeric field `{context}.{field}`"))?;
    let Some(number) = value.as_f64() else {
        return Err(format!(
            "field `{context}.{field}` must be a finite JSON number"
        ));
    };
    if !number.is_finite() || number < 0.0 {
        return Err(format!(
            "field `{context}.{field}` must be finite and >= 0, got {number}"
        ));
    }
    Ok(number)
}
