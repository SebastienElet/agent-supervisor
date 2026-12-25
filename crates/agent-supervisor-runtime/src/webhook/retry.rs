pub use agent_supervisor_config::{DEFAULT_MAX_DELIVERY_ATTEMPTS, DecisionRetryPolicy};

#[cfg(test)]
mod tests {
    use super::*;
    use agent_supervisor_domain::{NonEmptyText, Timestamp};
    use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord};

    #[test]
    fn retry_configuration_rejects_invalid_values_and_supports_partial_overrides()
    -> Result<(), Box<dyn std::error::Error>> {
        for value in [
            serde_json::json!({"max_attempts":0}),
            serde_json::json!({"ack_timeout_secs":0}),
            serde_json::json!({"max_attempts":-1}),
            serde_json::json!({"max_attempts":4_294_967_296_u64}),
            serde_json::json!({"ack_timeout_secs":"30"}),
            serde_json::json!({"unknown":1}),
        ] {
            assert!(serde_json::from_value::<DecisionRetryPolicy>(value).is_err());
        }
        let policy: DecisionRetryPolicy =
            serde_json::from_value(serde_json::json!({"max_attempts":1}))?;
        assert_eq!(
            policy.ack_timeout_secs,
            DecisionRetryPolicy::default().ack_timeout_secs
        );
        assert_eq!(policy.max_attempts.get(), 1);
        Ok(())
    }

    #[test]
    fn deadlines_follow_the_latest_delivery_and_exhaustion_includes_previous_attempts()
    -> Result<(), Box<dyn std::error::Error>> {
        let at = Timestamp::parse("2026-12-15T14:00:00Z")?;
        let mut decision = DecisionRecord::new_pending(
            DecisionId::parse("retry")?,
            DecisionKind::parse("declared_blocked")?,
            vec!["github:owner/project#1:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?],
            NonEmptyText::parse("Human input required")?,
            at.clone(),
        )?;
        let policy = DecisionRetryPolicy::default();
        assert_eq!(policy.retry_at(&decision)?, None);
        decision.mark_sent(at)?;
        assert_eq!(
            policy.retry_at(&decision)?,
            Some(Timestamp::parse("2026-12-15T14:30:00Z")?)
        );
        let later = Timestamp::parse("2026-12-15T14:31:00Z")?;
        decision.requeue_pending(later.clone(), NonEmptyText::parse("Retry")?)?;
        decision.mark_sent(later.clone())?;
        assert_eq!(
            policy.retry_at(&decision)?,
            Some(Timestamp::parse("2026-12-15T15:01:00Z")?)
        );
        decision.requeue_pending(later.clone(), NonEmptyText::parse("Retry")?)?;
        decision.mark_sent(later)?;
        assert!(policy.exhausted(&decision));
        assert_eq!(policy.retry_at(&decision)?, None);
        let restored: DecisionRecord = serde_json::from_value(serde_json::to_value(decision)?)?;
        assert!(policy.exhausted(&restored));
        Ok(())
    }
}
