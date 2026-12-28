use std::error::Error;

#[test]
fn legacy_scheduling_metadata_remains_readable() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_domain::SchedulingMetadata;
    use serde_json::json;

    for structured in [true, false] {
        let metadata: SchedulingMetadata = serde_json::from_value(json!({
            "structured": structured,
            "complete": true,
        }))?;
        assert!(metadata.complete);
        assert!(serde_json::to_value(&metadata)?.get("structured").is_none());
    }
    assert!(serde_json::from_value::<SchedulingMetadata>(json!({"unknown": true})).is_err());
    Ok(())
}
