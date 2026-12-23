use super::*;
use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_planning::{Dependency, DependencyResolution, Workload};
use agent_supervisor_runtime::plan::PlanInput;
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord};

fn dispatch(h: &Harness) -> Result<(), Box<dyn Error>> {
    let path = h.root.join("sources.json");
    let mut sources: Value = serde_json::from_slice(&fs::read(&path)?)?;
    sources.as_object_mut().ok_or("sources object")?.insert("dispatch".to_owned(), json!({"config_dir":h.root,"context":"work","bot":"work-bot","repositories":{"acme-corp/service":h.root}}));
    sources.as_object_mut().ok_or("sources object")?.insert(
        "contexts".to_owned(),
        json!({"work":{"github":{"repos":["acme-corp/service"],"bots":["work-bot"]}}}),
    );
    fs::write(path, sources.to_string())?;
    fs::write(
        h.root.join("workflows.toml"),
        r#"
version = 1
[global.defaults]
workflows = ["ticket"]
[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
[[rules]]
context = "work"
forge = "github"
repo = "acme-corp/service"
[rules.config.steps.ticket.start]
priority = 100
"#,
    )?;
    fs::create_dir_all(h.root.join("prompts"))?;
    fs::write(
        h.root.join("prompts/start.md"),
        "Implement the selected ticket.",
    )?;
    Ok(())
}

fn update_plan(h: &Harness, change: impl FnOnce(&mut PlanInput)) -> Result<(), Box<dyn Error>> {
    let mut observations = Observations::load(h.store.paths())?;
    change(
        observations
            .plan
            .as_mut()
            .and_then(|plan| plan.input.as_mut())
            .ok_or("input")?,
    );
    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    lock.save_observations(&observations)?;
    Ok(())
}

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
        text.contains("steps.ticket.start.priority = 100 <- work / Github / acme-corp/service"),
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
fn native_priority_writes_the_existing_field_and_checks_read_back() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let item = |name| json!({"id":"issue-1", "projectItems":{"nodes":[],"pageInfo":{"hasNextPage":false}}, "issueFieldValues":{"nodes":[{"name":name,"field":{"id":"field-1","name":"Priority","options":[{"id":"option-0","name":"Urgent"}]}}],"pageInfo":{"hasNextPage":false}}});
    let response = |name| json!({"data":{"repository":{"issueOrPullRequest":item(name)}}});
    let commands = Commands {
        responses: RefCell::new(
            vec![
                response("Low"),
                json!({"data":{"updateIssueFieldValue":{"issue":{"id":"issue-1"}}}}),
                response("Urgent"),
            ]
            .into(),
        ),
        ..Default::default()
    };
    let result = super::super::super::priority::write(&h.args, &h.target, Priority::P0, &commands)?;
    assert!(result.contains("native priority"));
    let calls = commands.calls.borrow();
    assert_eq!(calls.len(), 3);
    assert!(
        calls
            .iter()
            .flat_map(|(_, args)| args)
            .any(|arg| arg.contains("updateIssueFieldValue") && arg.contains("option-0"))
    );
    Ok(())
}

#[test]
fn missing_native_option_and_conflicting_sources_refuse_before_write() -> Result<(), Box<dyn Error>>
{
    let h = Harness::new()?;
    for nodes in [
        json!([{"field":{"id":"field-1","name":"Priority","options":[]}}]),
        json!([{"field":{"id":"field-1","name":"Priority","options":[{"id":"option-0","name":"P0"}]}},{"field":{"id":"field-2","name":"Priority","options":[{"id":"option-0","name":"P0"}]}}]),
    ] {
        let response = json!({"data":{"repository":{"issueOrPullRequest":{"id":"issue-1","projectItems":{"nodes":[],"pageInfo":{"hasNextPage":false}}, "issueFieldValues":{"nodes":nodes,"pageInfo":{"hasNextPage":false}}}}}});
        let commands = Commands {
            responses: RefCell::new(vec![response].into()),
            ..Default::default()
        };
        assert!(
            super::super::super::priority::write(&h.args, &h.target, Priority::P0, &commands)
                .is_err()
        );
        assert_eq!(commands.calls.borrow().len(), 1);
    }
    Ok(())
}

#[test]
fn interaction_priority_picker_does_not_change_views_or_pause() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let snapshot = Snapshot::read_at(&h.store, h.args.state.at.as_deref())?;
    let commands = Commands {
        responses: RefCell::new(label_responses().into()),
        ..Default::default()
    };
    let mut ui =
        super::super::super::interaction::Interaction::new(super::super::super::tui::View::Queue);
    let press = |key| KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE);
    assert!(!ui.key(press('P'), Some(&snapshot), &h.store, &h.args, &commands));
    assert!(ui.message.contains("Priority:"));
    assert!(!ui.key(press('0'), Some(&snapshot), &h.store, &h.args, &commands));
    assert!(ui.message.contains("Forge priority set to P0"));
    assert_eq!(ui.view, super::super::super::tui::View::Queue);
    assert!(!control::is_paused(h.store.paths())?);
    assert!(!ui.key(press('p'), Some(&snapshot), &h.store, &h.args, &commands));
    assert!(control::is_paused(h.store.paths())?);
    Ok(())
}

#[test]
fn interaction_blocks_every_observe_mutation_without_spawning() -> Result<(), Box<dyn Error>> {
    use crate::inspect::tui::View;

    let h = Harness::new()?;
    h.sources("observe")?;
    let snapshot = Snapshot::read_at(&h.store, h.args.state.at.as_deref())?;
    let commands = Commands::default();
    let mut ui = super::super::super::interaction::Interaction::new(View::Queue);
    for key in ['p', 'P', 'n', 'i', 'r', 'f'] {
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
fn priority_timeout_is_not_retried_and_policy_unavailability_refuses_mutations()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let mut responses = label_responses();
    responses.pop();
    responses.push(json!({"failure":"timeout"}));
    let commands = Commands {
        responses: RefCell::new(responses.into()),
        ..Default::default()
    };
    let error = super::super::super::priority::write(&h.args, &h.target, Priority::P0, &commands)
        .err()
        .ok_or("write accepted")?;
    assert!(error.contains("uncertain"));
    assert_eq!(commands.calls.borrow().len(), 3);
    fs::write(h.root.join("sources.json"), "invalid")?;
    assert!(perform(Action::Pause, &h.store, &h.args, &h.target, &commands).is_err());
    assert!(perform(Action::Force, &h.store, &h.args, &h.target, &commands).is_err());
    assert!(!control::is_paused(h.store.paths())?);
    assert_eq!(commands.calls.borrow().len(), 3);
    Ok(())
}

#[test]
fn linear_priority_requires_a_unique_managed_target_and_confirms_the_identifier()
-> Result<(), Box<dyn Error>> {
    let mut h = Harness::new()?;
    let item = h.target.item.as_mut().ok_or("item")?;
    item.candidate.kind = CandidateKind::LinearIssue;
    item.candidate.work_id = "ACME-42".into();
    let path = h.root.join("sources.json");
    fs::write(&path, json!({"linear_team":"ACME", "planning":{"repositories":{"acme-corp/service":{"policy":"trusted","user":"work-bot"}}, "linear_targets":{"ACME-42":["acme-corp/service"]}}}).to_string())?;
    let commands = Commands { responses: RefCell::new(vec![json!({"data":{"issueUpdate":{"success":true,"issue":{"identifier":"ACME-42","priority":1}}}})].into()), ..Default::default() };
    assert!(
        super::super::super::priority::write(&h.args, &h.target, Priority::P0, &commands)?
            .contains("P0")
    );
    assert_eq!(
        commands
            .calls
            .borrow()
            .first()
            .map(|(program, _)| program.as_str()),
        Some("linear")
    );
    h.sources("observe")?;
    assert!(
        super::super::super::priority::write(&h.args, &h.target, Priority::P0, &commands).is_err()
    );
    assert_eq!(commands.calls.borrow().len(), 1);
    Ok(())
}

#[test]
fn blocked_incident_without_a_decision_can_be_joined_and_arbitrated() -> Result<(), Box<dyn Error>>
{
    let h = Harness::new()?;
    h.observe_session()?;
    fs::write(h.root.join("blocked.json"), json!({"schema_version":1,"mode":"live","updated_at":"2026-12-15T14:00:00Z","works":{"herdr:terminal-work-bot":{"progress":{"herdr":{"status":"blocked","state_change_seq":1,"completion_seq":null},"pr":null},"last_progress_at":"2026-12-15T13:00:00Z","declared_decision_id":null}}}).to_string())?;
    let snapshot = Snapshot::read_at(&h.store, h.args.state.at.as_deref())?;
    let view = super::super::super::tui::View::Attention;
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

#[test]
fn project_priority_updates_the_exact_project_item() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let response = |name| json!({"data":{"repository":{"issueOrPullRequest":{"id":"issue-1","projectItems":{"nodes":[{"id":"project-item-1","project":{"id":"project-1"},"fieldValueByName":{"name":name,"field":{"id":"field-1","options":[{"id":"option-0","name":"P0"}]}}}],"pageInfo":{"hasNextPage":false}},"issueFieldValues":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}});
    let commands = Commands { responses: RefCell::new(vec![response("P3"), json!({"data":{"updateProjectV2ItemFieldValue":{"projectV2Item":{"id":"project-item-1"}}}}), response("P0")].into()), ..Default::default() };
    super::super::super::priority::write(&h.args, &h.target, Priority::P0, &commands)?;
    assert!(
        commands
            .calls
            .borrow()
            .iter()
            .flat_map(|(_, args)| args)
            .any(|arg| arg.contains("updateProjectV2ItemFieldValue")
                && arg.contains("project-item-1")
                && arg.contains("option-0"))
    );
    Ok(())
}

#[test]
fn attention_selects_managed_work_and_all_retains_excluded_candidates() -> Result<(), Box<dyn Error>>
{
    use crate::inspect::tui::View;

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
    assert_eq!(rows.len(), 4);
    assert_eq!(rows.last().ok_or("history")?.status, "OBSOLETE");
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
    let mut ui =
        super::super::super::interaction::Interaction::new(super::super::super::tui::View::Queue);
    ui.refresh(&snapshot);
    snapshot.planned.items.reverse();
    ui.refresh(&snapshot);
    assert_eq!(ui.selected, 1);
    let target = ui.view.target(&snapshot, ui.selected);
    assert_eq!(target.candidate()?.work_id, "acme-corp/service#1");
    Ok(())
}
