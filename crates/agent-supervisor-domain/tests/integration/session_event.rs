use std::error::Error;

use agent_supervisor_domain::{SafeErrorClass, SessionId};

#[test]
fn rejects_hostile_session_identifiers_and_accepts_valid_ones() -> Result<(), Box<dyn Error>> {
    assert_eq!(SessionId::parse("sess-01:main")?.as_str(), "sess-01:main");
    for bad in [
        "",
        ".hidden",
        "../escape",
        "a/b",
        "a\\b",
        "has space",
        "has\nnewline",
        "a..b",
        &"x".repeat(129),
    ] {
        assert!(SessionId::parse(bad).is_err(), "accepted {bad:?}");
    }
    Ok(())
}

#[test]
fn round_trips_safe_error_classes_and_rejects_raw_strings() -> Result<(), Box<dyn Error>> {
    for class in [
        SafeErrorClass::None,
        SafeErrorClass::ProviderOutage,
        SafeErrorClass::Timeout,
        SafeErrorClass::NetworkError,
        SafeErrorClass::RateLimit,
    ] {
        let json = serde_json::to_string(&class)?;
        let decoded: SafeErrorClass = serde_json::from_str(&json)?;
        assert_eq!(decoded, class);
    }
    assert!(serde_json::from_str::<SafeErrorClass>(r#""Bearer sk-secret-token""#).is_err());
    Ok(())
}
