use super::*;

fn superseded_head_source(
    mode: &str,
    initial_adapter: &AdapterResult,
    baseline_source: StaticAdapter,
    workflow_dispatcher: &WorkflowDispatcher<Commands>,
) -> Result<StaticAdapter, Box<dyn std::error::Error>> {
    let new_head = "b".repeat(40);
    match mode {
        "adapter_in_progress" | "webhook_only_adapter_head" => Ok(StaticAdapter(
            pr_adapter_with_head(initial_adapter, &new_head, "11", "in_progress", None)?,
        )),
        "adapter_completed" => Ok(StaticAdapter(pr_adapter_with_head(
            initial_adapter,
            &new_head,
            "11",
            "completed",
            Some("success"),
        )?)),
        "live_pr_head" => {
            workflow_dispatcher
                .commands
                .pr_head
                .borrow_mut()
                .clone_from(&new_head);
            Ok(baseline_source)
        }
        _ => {
            workflow_dispatcher
                .commands
                .check_head
                .borrow_mut()
                .clone_from(&new_head);
            Ok(baseline_source)
        }
    }
}

#[test]
fn superseded_pr_head_obsoletes_ci_intervention_without_sending_webhook() -> TestResult {
    for mode in [
        "adapter_in_progress",
        "adapter_completed",
        "live_pr_head",
        "live_check_head",
        "webhook_only_adapter_head",
    ] {
        let h = Harness::new(true)?;
        let (workflow_dispatcher, notifications) = recording_dispatcher(&h)?;
        let webhook_only = RecordingNotifications(Rc::clone(&notifications));
        let initial_adapter = initial_github_adapter(&h)?;
        let initial_events = h
            .batch
            .decisions
            .first()
            .ok_or("decision")?
            .event_ids()
            .to_vec();
        let baseline_source = StaticAdapter(pr_adapter_with_head(
            &initial_adapter,
            SHA,
            "10",
            "completed",
            Some("failure"),
        )?);
        let active_dispatcher: &dyn WakeupDispatcher = if mode == "webhook_only_adapter_head" {
            &webhook_only
        } else {
            &workflow_dispatcher
        };
        run_pass_at(
            &h,
            now()?,
            &EmptyHerdr,
            &[&baseline_source],
            active_dispatcher,
        )?;
        let intervention_id = insert_pending_intervention(
            &h,
            "ci-int-stale",
            initial_events,
            "Two CI fix attempts exhausted; human intervention required",
            |state| {
                state
                    .planning_mut()
                    .ci_attempts
                    .insert("github:acme-corp/service#7".to_owned(), 2);
                Ok(())
            },
        )?;
        let next_source = superseded_head_source(
            mode,
            &initial_adapter,
            baseline_source,
            &workflow_dispatcher,
        )?;
        let report = run_pass_at(
            &h,
            minute_ts(14, 2)?,
            &EmptyHerdr,
            &[&next_source],
            active_dispatcher,
        )?;
        assert!(notifications.borrow().is_empty(), "{mode}");
        assert!(report.obsoleted_decisions.contains(&intervention_id));
        let persisted = h.store.load_state()?.ok_or("persisted")?;
        assert!(persisted.active_decision(&intervention_id).is_none());
        assert_eq!(
            persisted
                .historical_decision(&intervention_id)
                .map(DecisionRecord::status),
            Some(DecisionStatus::Obsolete)
        );
    }
    Ok(())
}
