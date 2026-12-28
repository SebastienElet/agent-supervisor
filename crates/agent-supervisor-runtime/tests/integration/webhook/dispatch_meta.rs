use super::*;

#[test]
fn dry_run_simulates_without_calling_dispatcher_with_webhook_env_set() -> Result<(), Box<dyn Error>>
{
    if env::var_os("AGENT_SUPERVISOR_TEST_DRY_RUN_WEBHOOK").is_none() {
        let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
        let output = Command::new(env::current_exe()?)
            .args([
                "--exact",
                "webhook::dispatch_meta::dry_run_simulates_without_calling_dispatcher_with_webhook_env_set",
            ])
            .env("AGENT_SUPERVISOR_TEST_DRY_RUN_WEBHOOK", "1")
            .env(WEBHOOK_URL_ENV, server.url("/hook"))
            .env(WEBHOOK_SECRET_ENV, ephemeral_test_key("dry-run"))
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(server.requests().is_empty());
        return Ok(());
    }

    let tmp = TempDir::new("dry-run-configured-webhook")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let dispatcher =
        EnvWebhookDispatcher::from_env_for_mode(RunMode::Live, Duration::from_secs(5))?;
    assert!(dispatcher.is_configured());
    let t0 = ts("2026-12-15T14:00:00Z")?;
    let _ = run_pr_pass(&store, &t0, Vec::new(), Vec::new(), &dispatcher)?;
    let t1 = ts("2026-12-15T14:02:00Z")?;
    let report = run_pr_pass(
        &store,
        &t1,
        Vec::new(),
        vec![comment("dry-comment", "reviewer", &t1)?],
        &dispatcher,
    )?;
    assert_eq!(report.counters.wakeups, 1);
    assert_eq!(report.sent_decisions.len(), 1);
    assert_single_decision_status(&store, DecisionStatus::Sent)?;
    Ok(())
}

#[test]
fn decision_attempt_and_last_claim_number_are_reflected_in_payload_metadata()
-> Result<(), Box<dyn Error>> {
    let t0 = ts("2026-12-15T10:00:00Z")?;
    let t1 = ts("2026-12-15T10:01:00Z")?;
    let t2 = ts("2026-12-15T10:02:00Z")?;
    let t3 = ts("2026-12-15T10:35:00Z")?;
    let event_id: agent_supervisor_domain::EventId =
        "github:acme/service#42:comment=c-1".parse()?;
    let mut record = DecisionRecord::new_pending(
        DecisionId::parse("pr_comment-0123456789abcdef0123456789abcdef")?,
        DecisionKind::parse(KIND_PR_COMMENT)?,
        vec![event_id],
        NonEmptyText::parse("Comment")?,
        t0,
    )?;
    record.mark_sent(t1)?;
    let claim_one = NonZeroU64::new(1).ok_or("non-zero")?;
    record.mark_claimed(claim_one, t2)?;
    record.requeue_pending(t3.clone(), NonEmptyText::parse("expired lease")?)?;

    let batch = WakeupBatch {
        evaluated_at: t3,
        route: agent_supervisor_process::route::RouteDecision {
            agent: Agent::Codex,
            provider: Some(Provider::Codex),
            command: None,
            evaluations: Vec::new(),
        },
        decisions: vec![record],
    };

    let payload = WebhookPayload::from_batch(&batch)?;
    let meta = payload.decisions.first().ok_or("expected meta")?;
    assert_eq!(meta.attempt, 2);
    assert_eq!(meta.last_claim_number, Some(claim_one));
    Ok(())
}
