use serde_json::{Map, Value};

use super::{GuardWindow, Provider, WindowUsage};

const ANTIGRAVITY_GEMINI_5H_ID: &str = "antigravity-quota-summary-gemini-5h";
const ANTIGRAVITY_GEMINI_WEEKLY_ID: &str = "antigravity-quota-summary-gemini-weekly";

pub fn parse_usage(provider: Provider, stdout: &str) -> Result<Vec<WindowUsage>, String> {
    if stdout.trim().is_empty() {
        return Err("empty codexbar usage output".to_owned());
    }
    let root: Value = serde_json::from_str(stdout)
        .map_err(|err| format!("invalid JSON in codexbar usage output: {err}"))?;
    let Some(entries) = root.as_array() else {
        return Err("codexbar usage output must be a JSON array".to_owned());
    };
    let [first] = entries.as_slice() else {
        return Err(format!(
            "codexbar usage output must contain exactly 1 entry, found {}",
            entries.len()
        ));
    };
    let Some(entry) = first.as_object() else {
        return Err("codexbar usage entry must be a JSON object".to_owned());
    };
    if entry.contains_key("error") {
        return Err("codexbar usage payload contains an `error` field".to_owned());
    }
    let found_provider = entry
        .get("provider")
        .and_then(Value::as_str)
        .ok_or_else(|| "codexbar usage entry is missing string field `provider`".to_owned())?;
    if found_provider != provider.as_str() {
        return Err(format!(
            "codexbar usage provider mismatch: expected `{}`, got `{found_provider}`",
            provider.as_str()
        ));
    }
    let usage = entry
        .get("usage")
        .and_then(Value::as_object)
        .ok_or_else(|| "codexbar usage entry is missing object field `usage`".to_owned())?;
    if usage.contains_key("error") {
        return Err("codexbar usage object contains an `error` field".to_owned());
    }

    match provider {
        Provider::Codex => {
            let weekly = extract_named_window(usage, "secondary")?;
            Ok(vec![WindowUsage {
                name: "weekly".to_owned(),
                used_percent: weekly,
            }])
        }
        Provider::Antigravity => {
            let gemini_5h = extract_extra_window(usage, ANTIGRAVITY_GEMINI_5H_ID)?;
            let gemini_weekly = extract_extra_window(usage, ANTIGRAVITY_GEMINI_WEEKLY_ID)?;
            Ok(vec![
                WindowUsage {
                    name: "gemini_5h".to_owned(),
                    used_percent: gemini_5h,
                },
                WindowUsage {
                    name: "gemini_weekly".to_owned(),
                    used_percent: gemini_weekly,
                },
            ])
        }
        Provider::Cursor => {
            let total = extract_named_window(usage, "primary")?;
            let cursor = extract_named_window(usage, "secondary")?;
            let third_party = extract_named_window(usage, "tertiary")?;
            Ok(vec![
                WindowUsage {
                    name: "total".to_owned(),
                    used_percent: total,
                },
                WindowUsage {
                    name: "cursor".to_owned(),
                    used_percent: cursor,
                },
                WindowUsage {
                    name: "third_party".to_owned(),
                    used_percent: third_party,
                },
            ])
        }
    }
}

pub fn parse_guard_ok(
    provider: Provider,
    window: GuardWindow,
    stdout: &str,
) -> Result<f64, String> {
    if stdout.trim().is_empty() {
        return Err("empty codexbar guard output".to_owned());
    }
    let root: Value = serde_json::from_str(stdout)
        .map_err(|err| format!("invalid JSON in codexbar guard output: {err}"))?;
    let Some(obj) = root.as_object() else {
        return Err("codexbar guard output must be a JSON object".to_owned());
    };
    if obj.contains_key("error") {
        return Err("codexbar guard payload contains an `error` field".to_owned());
    }
    let found_provider = obj
        .get("provider")
        .and_then(Value::as_str)
        .ok_or_else(|| "codexbar guard payload is missing string field `provider`".to_owned())?;
    if found_provider != provider.as_str() {
        return Err(format!(
            "codexbar guard provider mismatch: expected `{}`, got `{found_provider}`",
            provider.as_str()
        ));
    }
    let found_window = obj
        .get("window")
        .and_then(Value::as_str)
        .ok_or_else(|| "codexbar guard payload is missing string field `window`".to_owned())?;
    if found_window != window.as_str() {
        return Err(format!(
            "codexbar guard window mismatch: expected `{}`, got `{found_window}`",
            window.as_str()
        ));
    }
    let decision = obj
        .get("decision")
        .and_then(Value::as_str)
        .ok_or_else(|| "codexbar guard payload is missing string field `decision`".to_owned())?;
    if decision != "ok" {
        return Err(format!(
            "codexbar guard returned non-ok decision `{decision}`"
        ));
    }
    if let Some(exit_code) = obj.get("exitCode")
        && exit_code.as_i64() != Some(0)
    {
        return Err(format!(
            "codexbar guard payload reported exitCode `{exit_code}`"
        ));
    }
    if let Some(unavailable_reason) = obj.get("unavailableReason")
        && !unavailable_reason.is_null()
    {
        return Err(format!(
            "codexbar guard payload reported unavailableReason `{unavailable_reason}`"
        ));
    }
    let remaining = parse_percent_field(obj, "remainingPercent", "guard")?;
    if remaining > 100.0 {
        return Err(format!(
            "codexbar guard `remainingPercent` out of range: {remaining}"
        ));
    }
    Ok(remaining)
}

fn extract_named_window(usage: &Map<String, Value>, key: &str) -> Result<f64, String> {
    let window = usage
        .get(key)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("missing required window `usage.{key}`"))?;
    parse_percent_field(window, "usedPercent", &format!("usage.{key}"))
}

fn extract_extra_window(usage: &Map<String, Value>, target_id: &str) -> Result<f64, String> {
    let window = find_extra_rate_window(usage, target_id)?;
    parse_percent_field(window, "usedPercent", target_id)
}

pub fn find_extra_rate_window<'a>(
    usage: &'a Map<String, Value>,
    target_id: &str,
) -> Result<&'a Map<String, Value>, String> {
    let extras = usage
        .get("extraRateWindows")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing required array `usage.extraRateWindows`".to_owned())?;

    let mut matched: Option<&Map<String, Value>> = None;
    for entry in extras {
        let Some(entry_obj) = entry.as_object() else {
            return Err("invalid non-object entry in `usage.extraRateWindows`".to_owned());
        };
        if entry_obj.get("id").and_then(Value::as_str) == Some(target_id) {
            if matched.is_some() {
                return Err(format!(
                    "duplicate extra rate window `{target_id}` in `usage.extraRateWindows`"
                ));
            }
            matched = Some(entry_obj);
        }
    }

    let entry = matched.ok_or_else(|| format!("missing required window `{target_id}`"))?;
    entry
        .get("window")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("window `{target_id}` is missing object field `window`"))
}

pub fn parse_percent_field(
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
