use super::*;

#[test]
fn malformed_missing_or_duplicate_grok_bot_payloads_yield_unknown_usage_and_block()
-> Result<(), Box<dyn Error>> {
    let policy = BudgetPolicy::default().with_max_grok_bot_usage_percent(85.0)?;
    let now = ts("2026-12-15T10:00:00Z")?;

    let mut missing_window: Value = serde_json::from_str(CURSOR_USAGE_OK)?;
    if let Some(extras) = missing_window
        .pointer_mut("/0/usage/extraRateWindows")
        .and_then(Value::as_array_mut)
    {
        extras.clear();
    }
    let mut duplicate_window: Value = serde_json::from_str(CURSOR_USAGE_OK)?;
    if let Some(extras) = duplicate_window
        .pointer_mut("/0/usage/extraRateWindows")
        .and_then(Value::as_array_mut)
    {
        extras.push(json!({
            "id": GROK_BOT_WINDOW_ID,
            "title": "Duplicate Grok Bot",
            "window": { "usedPercent": 10.0 }
        }));
    }

    let bad_payloads = vec![
        String::new(),
        "   \n\t ".to_owned(),
        "{not json".to_owned(),
        "[]".to_owned(),
        "{}".to_owned(),
        json!([{"provider": "codex", "usage": {"extraRateWindows": [{"id": GROK_BOT_WINDOW_ID, "window": {"usedPercent": 10.0}}]}}]).to_string(),
        json!([{"provider": "cursor", "error": null, "usage": {"extraRateWindows": [{"id": GROK_BOT_WINDOW_ID, "window": {"usedPercent": 10.0}}]}}]).to_string(),
        json!([{"provider": "cursor", "usage": {"error": "stale", "extraRateWindows": [{"id": GROK_BOT_WINDOW_ID, "window": {"usedPercent": 10.0}}]}}]).to_string(),
        json!([{"provider": "cursor", "usage": {}}]).to_string(),
        json!([{"provider": "cursor", "usage": {"extraRateWindows": ["not-an-object"]}}]).to_string(),
        json!([{"provider": "cursor", "usage": {"extraRateWindows": [{"id": GROK_BOT_WINDOW_ID}]}}]).to_string(),
        missing_window.to_string(),
        duplicate_window.to_string(),
        cursor_fixture_with_grok_bot(&json!("40"))?,
        cursor_fixture_with_grok_bot(&json!(null))?,
        cursor_fixture_with_grok_bot(&json!(-0.1))?,
        cursor_fixture_with_grok_bot(&json!(true))?,
    ];

    for payload in bad_payloads {
        assert!(
            parse_grok_bot_usage(&payload).is_err(),
            "expected parse failure for payload: {payload}"
        );
        let runner = StubCodexbar::with_cursor_only(Ok(ok_output(payload)));
        let probe = read_grok_bot_usage(&runner);
        assert!(matches!(probe, GrokBotUsageProbe::Unknown { .. }));
        let gate = evaluate_budget_gate(&now, &[], &probe, &policy)?;
        assert!(matches!(
            gate,
            BudgetGate::Block(ref d) if d.reason == BudgetBlockReason::GrokBotUsageUnknown
        ));
    }
    Ok(())
}
