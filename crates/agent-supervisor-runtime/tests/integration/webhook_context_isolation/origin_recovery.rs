use super::*;

#[test]
fn repository_found_routes_to_bound_context_and_unbound_context_uses_default() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let state = MachineState::empty(RunMode::Live, t0.clone());
    let herdr = empty_herdr()?;
    let routing = isolated_routing_with_default_for_personal();

    let work_decision = DecisionRecord::new_pending(
        DecisionId::parse("dec-work-pr")?,
        DecisionKind::parse("ci_intervention")?,
        vec!["github:example/work-api#4:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?],
        NonEmptyText::parse("CI failed on work repo")?,
        t0.clone(),
    )?;
    assert_eq!(
        routing.resolve_decision_target(&work_decision, &state, &herdr)?,
        WebhookRouteTarget::Named {
            context: "work".to_owned(),
            destination: "work_bot".to_owned(),
        }
    );

    let personal_decision = DecisionRecord::new_pending(
        DecisionId::parse("dec-personal-pr")?,
        DecisionKind::parse("ci_intervention")?,
        vec![
            "github:example/personal-app#2:head=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                .parse()?,
        ],
        NonEmptyText::parse("CI failed on personal repo")?,
        t0,
    )?;
    assert_eq!(
        routing.resolve_decision_target(&personal_decision, &state, &herdr)?,
        WebhookRouteTarget::Legacy
    );
    Ok(())
}

#[test]
fn missing_herdr_agent_recovers_origin_from_persisted_context_and_execution() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let routing = isolated_routing_with_default_for_personal();
    let empty = empty_herdr()?;

    let mut persisted_decision =
        herdr_blocked_decision("dec-herdr-persisted", 1, "term_closed_1", &t0)?;
    persisted_decision.set_origin_context(NonEmptyText::parse("work")?)?;
    assert_work_target(
        &routing,
        &persisted_decision,
        &MachineState::empty(RunMode::Live, t0.clone()),
        &empty,
    )?;

    let mut state_with_exec = MachineState::empty(RunMode::Live, t0.clone());
    state_with_exec.planning_mut().executions.insert(
        "example/work-api#42".to_owned(),
        Execution {
            profile: None,
            decision_id: "dec-origin-exec".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: "term_closed_2".to_owned(),
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 1,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: None,
        },
    );
    let exec_decision = herdr_blocked_decision("dec-herdr-exec", 2, "term_closed_2", &t0)?;
    assert_work_target(&routing, &exec_decision, &state_with_exec, &empty)?;
    Ok(())
}

#[test]
fn missing_herdr_agent_recovers_origin_from_human_context_and_history() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let routing = isolated_routing_with_default_for_personal();
    let empty = empty_herdr()?;

    let mut state_with_human = MachineState::empty(RunMode::Live, t0.clone());
    let human_id = DecisionId::parse("dec-herdr-human")?;
    state_with_human.insert_pending_decision(herdr_blocked_decision(
        "dec-herdr-human",
        3,
        "term_closed_3",
        &t0,
    )?)?;
    state_with_human.set_decision_human_context(
        &human_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("example/work-api#77")?,
            question: None,
            explicit: false,
        },
    )?;
    let human_decision = state_with_human
        .active_decision(&human_id)
        .ok_or("human decision")?;
    assert_work_target(&routing, human_decision, &state_with_human, &empty)?;

    let mut state_with_history = MachineState::empty(RunMode::Live, t0.clone());
    let old_id = DecisionId::parse("dec-herdr-old")?;
    let mut old = herdr_blocked_decision("dec-herdr-old", 1, "term_closed_4", &t0)?;
    old.set_origin_context(NonEmptyText::parse("work")?)?;
    state_with_history.insert_pending_decision(old)?;
    state_with_history.mark_decision_obsolete(
        &old_id,
        t0.clone(),
        NonEmptyText::parse("Superseded")?,
    )?;
    let newer = herdr_blocked_decision("dec-herdr-new", 2, "term_closed_4", &t0)?;
    assert_work_target(&routing, &newer, &state_with_history, &empty)?;
    Ok(())
}
