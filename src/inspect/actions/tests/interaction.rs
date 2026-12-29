use super::*;
use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord};

use crate::inspect::{interaction::Interaction, tui::View};

#[test]
fn interaction_priority_picker_does_not_change_views_or_pause() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let snapshot = Snapshot::read_at(&h.store, h.args.state.at.as_deref())?;
    let commands = Commands {
        responses: RefCell::new(label_responses().into()),
        ..Default::default()
    };
    let mut ui = Interaction::new(View::Queue);
    let press = |key| KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE);
    assert!(!ui.key(press('P'), Some(&snapshot), &h.store, &h.args, &commands));
    assert!(ui.message.contains("Priority:"));
    assert!(!ui.key(press('0'), Some(&snapshot), &h.store, &h.args, &commands));
    assert!(ui.message.contains("Forge priority set to P0"));
    assert_eq!(ui.view, View::Queue);
    assert!(!control::is_paused(h.store.paths())?);
    assert!(!ui.key(press('p'), Some(&snapshot), &h.store, &h.args, &commands));
    assert!(control::is_paused(h.store.paths())?);
    Ok(())
}

#[test]
fn interaction_blocks_every_observe_mutation_without_spawning() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    h.sources("observe")?;
    let snapshot = Snapshot::read_at(&h.store, h.args.state.at.as_deref())?;
    let commands = Commands::default();
    let mut ui = Interaction::new(View::Queue);
    for key in ['p', 'P', 'n', 'i', 'r', 'A', 'f'] {
        ui.key(
            KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE),
            Some(&snapshot),
            &h.store,
            &h.args,
            &commands,
        );
        assert!(
            ui.message.contains("DISABLED: observe"),
            "{key}: {}",
            ui.message
        );
        assert!(ui.child.is_none());
    }
    update_plan(&h, |input| input.policy.repositories.clear())?;
    let observed = Snapshot::read_at(&h.store, h.args.state.at.as_deref())?;
    assert_eq!(View::Attention.len(&observed), 0);
    assert!(View::Attention.target(&observed, 0).is_empty());
    let target = View::All.target(&observed, 0);
    assert_eq!(target.candidate()?.work_id, "acme-corp/service#1");
    assert!(!target.saved_writable(&observed));
    assert!(commands.calls.borrow().is_empty());
    assert!(!control::is_paused(h.store.paths())?);
    Ok(())
}

#[test]
fn attention_selects_managed_work_and_all_retains_excluded_candidates() -> Result<(), Box<dyn Error>>
{
    let h = Harness::new()?;
    let template = h.target.candidate()?;
    let mut state = h.store.load_state()?.ok_or("state")?;
    let mut candidates = Vec::new();
    for (id, repo) in [
        ("observe", "acme-corp/docs"),
        ("managed", "acme-corp/service"),
        ("prior", "acme-corp/old"),
    ] {
        state.insert_pending_decision(DecisionRecord::new_pending(
            DecisionId::parse(id)?,
            DecisionKind::parse("ci_failure")?,
            vec![format!("github:{repo}#42:ci=check-42:attempt=1:failure").parse()?],
            NonEmptyText::parse("CI failed")?,
            template.queued_at.clone(),
        )?)?;
        if id == "prior" {
            state.mark_decision_obsolete(
                &DecisionId::parse(id)?,
                template.queued_at.clone(),
                NonEmptyText::parse("Closed")?,
            )?;
            continue;
        }
        candidates.push(Candidate {
            id: id.into(),
            work_id: format!("{repo}#42"),
            repository: Some(RepositoryId::parse(repo)?),
            kind: CandidateKind::CiFix,
            issue: false,
            active_session: true,
            ..template.clone()
        });
    }
    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;
    candidates.push(Candidate {
        id: "blocked".into(),
        work_id: "acme-corp/service#2".into(),
        readiness: Readiness::Blocked,
        ..template.clone()
    });
    candidates.push(Candidate {
        id: "disabled".into(),
        work_id: "acme-corp/service#3".into(),
        labels: vec!["no-agent".into()],
        ..template.clone()
    });
    update_plan(&h, |input| input.snapshot.candidates.extend(candidates))?;
    let snapshot = Snapshot::read_at(&h.store, h.args.state.at.as_deref())?;
    let rows = View::Attention.rows(&snapshot);
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row.status != "OBSOLETE"));
    assert_eq!(
        rows.first().ok_or("managed work")?.delivery,
        "WAIT ACTIVE_SESSION"
    );
    assert!(rows.iter().any(|row| row.delivery == "BLOCKED"));
    assert!(rows.iter().any(|row| row.delivery == "READY"));
    let target = View::Attention.target(&snapshot, 0);
    assert_eq!(target.decision_id.as_deref(), Some("managed"));
    assert_eq!(target.candidate()?.work_id, "acme-corp/service#42");
    let all = View::All.rows(&snapshot);
    assert_eq!(all.len(), 6);
    assert!(all.iter().any(|row| row.status == "OBSOLETE"));
    assert!(all.iter().any(|row| row.delivery == "EXCLUDED OBSERVE"));
    assert!(all.iter().any(|row| row.delivery == "EXCLUDED NO_AGENT"));
    Ok(())
}

#[test]
fn refresh_keeps_the_selected_identity_when_queue_order_changes() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let mut snapshot = Snapshot::read_at(&h.store, h.args.state.at.as_deref())?;
    let mut second = snapshot.planned.items.first().ok_or("item")?.clone();
    second.candidate.id = "issue:acme-corp/service#2".into();
    second.candidate.work_id = "acme-corp/service#2".into();
    snapshot.planned.items.push(second);
    let mut ui = Interaction::new(View::Queue);
    ui.refresh(&snapshot);
    snapshot.planned.items.reverse();
    ui.refresh(&snapshot);
    assert_eq!(ui.selected, 1);
    let target = ui.view.target(&snapshot, ui.selected);
    assert_eq!(target.candidate()?.work_id, "acme-corp/service#1");
    Ok(())
}
