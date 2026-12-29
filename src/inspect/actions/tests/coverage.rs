use super::*;
use agent_supervisor_planning::{Dependency, DependencyResolution, Workload};
use agent_supervisor_store::store::{DecisionId, DecisionRecord};

#[test]
fn one_off_selects_only_the_requested_work_and_refuses_capacity_and_guard_failures()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    dispatch(&h)?;
    let commands = Commands::default();
    assert!(
        matches!(perform(Action::Start, &h.store, &h.args, &h.target, &commands)?, Outcome::Pass(Some(work)) if work == "acme-corp/service#1")
    );
    for (change, expected) in [
        ("quota", "quota"),
        ("capacity", "capacity"),
        ("triage", "NEEDS_TRIAGE"),
        ("blocked", "BLOCKED"),
        ("dependency", "depends"),
    ] {
        let h = Harness::new()?;
        dispatch(&h)?;
        update_plan(&h, |input| {
            if change == "quota" {
                input.snapshot.quota_used_percent = None;
            }
            if change == "capacity" {
                input.snapshot.workload.push(Workload {
                    work_id: "manual".into(),
                    repository: h.target.repository.clone(),
                    active_slots: 3,
                    manual_slots: 0,
                    provider_pool: None,
                });
            }
            if let Some(candidate) = input.snapshot.candidates.first_mut() {
                if change == "triage" {
                    candidate.metadata_complete = false;
                }
                if change == "blocked" {
                    candidate.readiness = Readiness::Blocked;
                }
                if change == "dependency" {
                    candidate.dependencies.push(Dependency {
                        key: "acme-corp/service#2".into(),
                        resolution: DependencyResolution::Open,
                        forge_lookup: false,
                    });
                }
            }
        })?;
        let error = perform(Action::Start, &h.store, &h.args, &h.target, &commands)
            .err()
            .ok_or("launch admitted")?;
        assert!(
            error.to_lowercase().contains(&expected.to_lowercase()),
            "{change}: {error}"
        );
    }
    assert!(commands.calls.borrow().is_empty());
    Ok(())
}

#[test]
fn explain_shows_field_by_field_exact_repository_winners() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    dispatch(&h)?;
    let Outcome::Detail(text) = perform(
        Action::Explain,
        &h.store,
        &h.args,
        &h.target,
        &Commands::default(),
    )?
    else {
        return Err("detail".into());
    };
    assert!(
        text.contains(
            "steps.ticket.start.priority = 100 <- contexts.work.repositories.acme-corp/service"
        ),
        "{text}"
    );
    assert!(text.contains("steps.ticket.start.action = \"agent\" <- global.workflow"));
    Ok(())
}

#[test]
fn ignore_and_relaunch_write_the_existing_controls() -> Result<(), Box<dyn Error>> {
    let mut h = Harness::new()?;
    let id = DecisionId::parse("work-bot-decision")?;
    let mut state = h.store.load_state()?.ok_or("state")?;
    let decision: DecisionRecord = serde_json::from_value(json!({
        "id":id,"kind":"ci_failure","event_ids":["github:acme-corp/service#1:ci=check-1:attempt=1:failure"],
        "summary":"CI failed", "status":"pending", "created_at":"2026-12-15T14:00:00Z", "updated_at":"2026-12-15T14:00:00Z", "last_claim_number":null, "transitions":[]
    }))?;
    state.insert_pending_decision(decision)?;
    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_state(&state)?;
    drop(lock);
    h.target.decision_id = Some(id.to_string());
    let commands = Commands::default();
    perform(Action::Ignore, &h.store, &h.args, &h.target, &commands)?;
    assert!(h.root.join("ignored/work-bot-decision").exists());
    perform(Action::Relaunch, &h.store, &h.args, &h.target, &commands)?;
    assert!(!h.root.join("ignored/work-bot-decision").exists());
    assert!(h.root.join("relaunch/work-bot-decision").exists());
    assert!(commands.calls.borrow().is_empty());
    Ok(())
}

#[test]
fn blocked_incident_without_a_decision_can_be_joined_and_arbitrated() -> Result<(), Box<dyn Error>>
{
    let h = Harness::new()?;
    h.observe_session()?;
    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_blocked_file(
        RunMode::Live,
        &json!({"schema_version":1,"mode":"live","updated_at":"2026-12-15T14:00:00Z","works":{"herdr:terminal-work-bot":{"progress":{"herdr":{"status":"blocked","state_change_seq":1,"completion_seq":null},"pr":null},"last_progress_at":"2026-12-15T13:00:00Z","declared_decision_id":null}}}),
    )?;
    lock.release()?;
    let snapshot = Snapshot::read_at(&h.store, h.args.state.at.as_deref())?;
    let view = crate::inspect::tui::View::Attention;
    let index = view
        .rows(&snapshot)
        .iter()
        .position(|row| row.terminal_id.as_deref() == Some("terminal-work-bot"))
        .ok_or("blocked row")?;
    let target = view.target(&snapshot, index);
    let commands = Commands::default();
    let Outcome::Detail(text) = perform(Action::Arbitrate, &h.store, &h.args, &target, &commands)?
    else {
        return Err("detail".into());
    };
    assert!(text.contains("Arbitration:"));
    perform(Action::Join, &h.store, &h.args, &target, &commands)?;
    assert_eq!(
        *commands.calls.borrow(),
        vec![(
            "herdr".into(),
            vec!["agent".into(), "focus".into(), "w1:p1".into()]
        )]
    );
    assert!(perform(Action::Force, &h.store, &h.args, &target, &commands).is_err());
    Ok(())
}
