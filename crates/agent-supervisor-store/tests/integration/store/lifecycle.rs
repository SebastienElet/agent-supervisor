use super::*;

#[test]
fn decision_identifiers_and_kinds_enforce_safe_canonical_formats() -> Result<(), Box<dyn Error>> {
    for valid in ["dec-1", "DEC_2026.01", "a", "01JABC-xyz_9"] {
        assert_eq!(DecisionId::parse(valid)?.as_str(), valid);
    }
    for invalid in [
        "",
        ".hidden",
        "..",
        "a..b",
        "../escape",
        "dir/file",
        "dir\\file",
        "with space",
        "-leading-dash",
        "_leading-underscore",
        "line\nbreak",
    ] {
        assert!(
            DecisionId::parse(invalid).is_err(),
            "expected DecisionId `{invalid}` to be rejected"
        );
    }

    for valid in ["handle_pr", "relaunch-agent", "ask_human2"] {
        assert_eq!(DecisionKind::parse(valid)?.as_str(), valid);
    }
    for invalid in ["", "HandlePr", "1numeric", "with space", "a/b"] {
        assert!(
            DecisionKind::parse(invalid).is_err(),
            "expected DecisionKind `{invalid}` to be rejected"
        );
    }

    Ok(())
}

#[test]
fn decision_lifecycle_supports_pending_sent_claimed_requeue_handled_and_obsolete()
-> Result<(), Box<dyn Error>> {
    let mut state = MachineState::empty(RunMode::Live, ts("2026-12-15T14:00:00Z")?);
    state.upsert_adapter(sample_adapter_result("2026-12-15T14:00:00Z")?);

    let d1 = DecisionId::parse("dec-1")?;
    let d2 = DecisionId::parse("dec-2")?;
    let d3 = DecisionId::parse("dec-3")?;
    state.insert_pending_decision(sample_decision("dec-1", "2026-12-15T14:00:00Z")?)?;
    state.insert_pending_decision(sample_decision("dec-2", "2026-12-15T14:01:00Z")?)?;
    state.insert_pending_decision(sample_decision("dec-3", "2026-12-15T14:02:00Z")?)?;

    state.mark_decision_sent(&d1, ts("2026-12-15T14:03:00Z")?)?;
    state.mark_decision_claimed(&d1, nz(1)?, ts("2026-12-15T14:04:00Z")?)?;
    state.requeue_decision_pending(
        &d1,
        ts("2026-12-15T14:25:00Z")?,
        text("Lease expired without action traces")?,
    )?;
    state.mark_decision_sent(&d1, ts("2026-12-15T14:26:00Z")?)?;
    state.mark_decision_claimed(&d1, nz(2)?, ts("2026-12-15T14:27:00Z")?)?;
    state.mark_decision_handled(
        &d1,
        ts("2026-12-15T14:30:00Z")?,
        Some(nz(2)?),
        Some(text("Comment posted and PR updated")?),
    )?;

    state.mark_decision_sent(&d2, ts("2026-12-15T14:03:00Z")?)?;
    state.mark_decision_handled(&d2, ts("2026-12-15T14:05:00Z")?, Some(nz(1)?), None)?;

    state.mark_decision_obsolete(
        &d3,
        ts("2026-12-15T14:06:00Z")?,
        text("PR merged before wake-up")?,
    )?;

    assert!(state.decisions().is_empty());
    assert_eq!(state.history().len(), 3);
    assert_eq!(
        state.historical_decision(&d1).map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    assert_eq!(
        state
            .historical_decision(&d1)
            .and_then(DecisionRecord::last_claim_number),
        Some(nz(2)?)
    );
    assert_eq!(
        state.historical_decision(&d2).map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    assert_eq!(
        state.historical_decision(&d3).map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );

    let serialized = serde_json::to_string_pretty(&state)?;
    let parsed: MachineState = serde_json::from_str(&serialized)?;
    assert_eq!(parsed, state);
    assert_eq!(parsed.schema_version(), STATE_SCHEMA_VERSION);

    Ok(())
}
