use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::{EventId, NonEmptyText, Timestamp};
use agent_supervisor_runtime::{
    observations::{Observations, PassObservation},
    run::BlockedWebhookDelivery,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, MachineState, RunLockAcquisition, RunMode, StateStore,
};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cli-webhook-isolation-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_inspect(args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(args)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn status_and_explain_surface_blocked_webhook_traces() -> Result<(), Box<dyn Error>> {
    let temp = TempRoot::new("status-explain")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let decision_id = DecisionId::parse("dec-orphan-cli")?;
    let event: EventId = "herdr:status=blocked:seq=1:terminal=term_gone".parse()?;

    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    state.insert_pending_decision(DecisionRecord::new_pending(
        decision_id.clone(),
        DecisionKind::parse("workflow_human")?,
        vec![event],
        NonEmptyText::parse("Workflow requires human intervention")?,
        t0.clone(),
    )?)?;
    state.await_decision_human(
        &decision_id,
        t0.clone(),
        NonEmptyText::parse("Webhook delivery blocked: cannot reliably establish origin context")?,
    )?;

    let observations = Observations {
        passes: vec![PassObservation {
            at: t0.clone(),
            outcome: "evaluated".to_owned(),
            errors: Vec::new(),
            failed_wakeup: false,
            counters: None,
            deferred_by: None,
            events: Vec::new(),
            sent_decisions: Vec::new(),
            recommended_agent: None,
            webhook_delivery: None,
            webhook_deliveries: Vec::new(),
            blocked_webhooks: vec![BlockedWebhookDelivery {
                decision_id,
                reason: "Webhook delivery blocked: cannot reliably establish origin context"
                    .to_owned(),
            }],
            webhook_rejected_status: None,
            eligible_decisions: Vec::new(),
            delivery_skipped: false,
            event_reasons: std::collections::BTreeMap::new(),
            self_update: None,
        }],
        state_updated_at: Some(t0.clone()),
        ..Observations::default()
    };

    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock acquisition".into());
    };
    lock.save_state(&state)?;
    lock.save_observations(&observations)?;
    lock.release()?;

    let dir = temp.0.to_str().ok_or("utf8 path")?;
    let at = t0.as_str();

    let status_text = run_inspect(&["status", "--state-dir", dir, "--at", at])?;
    assert!(
        status_text.contains("1 blocked webhook(s)"),
        "{status_text}"
    );
    assert!(status_text.contains("dec-orphan-cli"), "{status_text}");

    let status_json: serde_json::Value = serde_json::from_str(&run_inspect(&[
        "status",
        "--json",
        "--state-dir",
        dir,
        "--at",
        at,
    ])?)?;
    assert_eq!(
        status_json
            .pointer("/blocked_webhooks/0/decision_id")
            .and_then(serde_json::Value::as_str),
        Some("dec-orphan-cli")
    );

    let explain_text = run_inspect(&["explain", "--state-dir", dir, "--at", at])?;
    assert!(explain_text.contains("Blocked webhooks:"), "{explain_text}");
    assert!(explain_text.contains("dec-orphan-cli"), "{explain_text}");

    let explain_json: serde_json::Value = serde_json::from_str(&run_inspect(&[
        "explain",
        "--json",
        "--state-dir",
        dir,
        "--at",
        at,
    ])?)?;
    assert_eq!(
        explain_json
            .pointer("/blocked_webhooks/0/decision_id")
            .and_then(serde_json::Value::as_str),
        Some("dec-orphan-cli")
    );
    Ok(())
}
