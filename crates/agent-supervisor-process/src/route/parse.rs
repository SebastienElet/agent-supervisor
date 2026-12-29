use serde_json::{Map, Value};

use super::{GuardWindow, Provider, WindowUsage};

const ANTIGRAVITY_GEMINI_5H_ID: &str = "antigravity-quota-summary-gemini-5h";
const ANTIGRAVITY_GEMINI_WEEKLY_ID: &str = "antigravity-quota-summary-gemini-weekly";

enum WindowSource {
    Named(&'static str),
    Extra(&'static str),
}

const CODEX_WINDOWS: &[(&str, WindowSource)] = &[("weekly", WindowSource::Named("secondary"))];
const ANTIGRAVITY_WINDOWS: &[(&str, WindowSource)] = &[
    ("gemini_5h", WindowSource::Extra(ANTIGRAVITY_GEMINI_5H_ID)),
    (
        "gemini_weekly",
        WindowSource::Extra(ANTIGRAVITY_GEMINI_WEEKLY_ID),
    ),
];
const CURSOR_WINDOWS: &[(&str, WindowSource)] = &[
    ("total", WindowSource::Named("primary")),
    ("cursor", WindowSource::Named("secondary")),
    ("third_party", WindowSource::Named("tertiary")),
];

pub(super) fn parse_usage(provider: Provider, stdout: &str) -> Result<Vec<WindowUsage>, String> {
    let root = parse_json_stdout(stdout, "usage")?;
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
    expect_str_field(
        entry,
        "provider",
        provider.as_str(),
        "codexbar usage entry",
        "codexbar usage",
    )?;
    let Some(usage) = entry.get("usage").and_then(Value::as_object) else {
        return Err("codexbar usage entry is missing object field `usage`".to_owned());
    };
    if usage.contains_key("error") {
        return Err("codexbar usage object contains an `error` field".to_owned());
    }

    let specs = match provider {
        Provider::Codex => CODEX_WINDOWS,
        Provider::Antigravity => ANTIGRAVITY_WINDOWS,
        Provider::Cursor => CURSOR_WINDOWS,
    };
    specs
        .iter()
        .map(|(name, source)| {
            let used_percent = extract_window(usage, source)?;
            Ok(WindowUsage {
                name: (*name).to_owned(),
                used_percent,
            })
        })
        .collect()
}

pub(super) fn parse_guard_ok(
    provider: Provider,
    window: GuardWindow,
    stdout: &str,
) -> Result<f64, String> {
    let root = parse_json_stdout(stdout, "guard")?;
    let Some(obj) = root.as_object() else {
        return Err("codexbar guard output must be a JSON object".to_owned());
    };
    if obj.contains_key("error") {
        return Err("codexbar guard payload contains an `error` field".to_owned());
    }
    expect_str_field(
        obj,
        "provider",
        provider.as_str(),
        "codexbar guard payload",
        "codexbar guard",
    )?;
    expect_str_field(
        obj,
        "window",
        window.as_str(),
        "codexbar guard payload",
        "codexbar guard",
    )?;
    let decision = required_str(obj, "decision", "codexbar guard payload")?;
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

fn parse_json_stdout(stdout: &str, kind: &str) -> Result<Value, String> {
    if stdout.trim().is_empty() {
        return Err(format!("empty codexbar {kind} output"));
    }
    serde_json::from_str(stdout)
        .map_err(|err| format!("invalid JSON in codexbar {kind} output: {err}"))
}

fn required_str<'a>(
    obj: &'a Map<String, Value>,
    field: &str,
    subject: &str,
) -> Result<&'a str, String> {
    let Some(value) = obj.get(field).and_then(Value::as_str) else {
        return Err(format!("{subject} is missing string field `{field}`"));
    };
    Ok(value)
}

fn expect_str_field(
    obj: &Map<String, Value>,
    field: &str,
    expected: &str,
    subject: &str,
    prefix: &str,
) -> Result<(), String> {
    let found = required_str(obj, field, subject)?;
    if found != expected {
        return Err(format!(
            "{prefix} {field} mismatch: expected `{expected}`, got `{found}`"
        ));
    }
    Ok(())
}

fn extract_window(usage: &Map<String, Value>, source: &WindowSource) -> Result<f64, String> {
    match source {
        WindowSource::Named(key) => {
            let Some(window) = usage.get(*key).and_then(Value::as_object) else {
                return Err(format!("missing required window `usage.{key}`"));
            };
            parse_percent_field(window, "usedPercent", &format!("usage.{key}"))
        }
        WindowSource::Extra(target_id) => {
            let window = find_extra_rate_window(usage, target_id)?;
            parse_percent_field(window, "usedPercent", target_id)
        }
    }
}

pub(crate) fn find_extra_rate_window<'a>(
    usage: &'a Map<String, Value>,
    target_id: &str,
) -> Result<&'a Map<String, Value>, String> {
    let Some(extras) = usage.get("extraRateWindows").and_then(Value::as_array) else {
        return Err("missing required array `usage.extraRateWindows`".to_owned());
    };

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

    let Some(entry) = matched else {
        return Err(format!("missing required window `{target_id}`"));
    };
    let Some(window) = entry.get("window").and_then(Value::as_object) else {
        return Err(format!(
            "window `{target_id}` is missing object field `window`"
        ));
    };
    Ok(window)
}

pub(crate) fn parse_percent_field(
    obj: &Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<f64, String> {
    let Some(value) = obj.get(field) else {
        return Err(format!(
            "missing required numeric field `{context}.{field}`"
        ));
    };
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
