use std::error::Error;

use serde_json::{Value, json};

use super::{GUARD_FIXTURES, QuotaFixture, USAGE_FIXTURES};

#[test]
fn error_fields_reject_otherwise_valid_usage_without_launching() -> Result<(), Box<dyn Error>> {
    for location in ["/0", "/0/usage"] {
        for error in [Value::Null, json!({"message": "quota unavailable"})] {
            let fixture = QuotaFixture::new()?;
            for (provider, payload) in USAGE_FIXTURES {
                let mut value: Value = serde_json::from_str(payload)?;
                value
                    .pointer_mut(location)
                    .and_then(Value::as_object_mut)
                    .ok_or("missing usage fixture object")?
                    .insert("error".to_owned(), error.clone());
                fixture.write(&format!("{provider}-usage.json"), &value.to_string())?;
            }
            fixture.assert_refused(0, 0)?;
        }
    }
    Ok(())
}

#[test]
fn each_missing_usage_window_refuses_without_launching() -> Result<(), Box<dyn Error>> {
    for (provider, missing) in [
        ("codex", "secondary"),
        ("antigravity", "antigravity-quota-summary-gemini-5h"),
        ("antigravity", "antigravity-quota-summary-gemini-weekly"),
        ("cursor", "primary"),
        ("cursor", "secondary"),
        ("cursor", "tertiary"),
    ] {
        let fixture = QuotaFixture::new()?;
        for (candidate, payload) in USAGE_FIXTURES {
            if candidate != provider {
                fixture.write(&format!("{candidate}-usage.json"), "[]")?;
                continue;
            }
            let mut value: Value = serde_json::from_str(payload)?;
            let usage = value
                .pointer_mut("/0/usage")
                .and_then(Value::as_object_mut)
                .ok_or("missing usage fixture object")?;
            if provider == "antigravity" {
                usage
                    .get_mut("extraRateWindows")
                    .and_then(Value::as_array_mut)
                    .ok_or("missing extra windows in fixture")?
                    .retain(|window| window.get("id").and_then(Value::as_str) != Some(missing));
            } else {
                assert!(usage.remove(missing).is_some());
            }
            fixture.write(&format!("{provider}-usage.json"), &value.to_string())?;
        }
        fixture.assert_refused(0, 0)?;
    }
    Ok(())
}

#[test]
fn guard_error_or_missing_window_refuses_without_launching() -> Result<(), Box<dyn Error>> {
    for field in ["error", "window"] {
        let fixture = QuotaFixture::new()?;
        for (window, payload) in GUARD_FIXTURES {
            let mut value: Value = serde_json::from_str(payload)?;
            let guard = value
                .as_object_mut()
                .ok_or("invalid guard fixture object")?;
            if field == "error" {
                guard.insert(field.to_owned(), json!({"message": "quota unavailable"}));
            } else {
                assert!(guard.remove(field).is_some());
            }
            fixture.write(&format!("{window}.json"), &value.to_string())?;
        }
        fixture.assert_refused(0, 0)?;
    }
    Ok(())
}
