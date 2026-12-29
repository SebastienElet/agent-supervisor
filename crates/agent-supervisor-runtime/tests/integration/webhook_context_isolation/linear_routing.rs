use super::*;

fn linear_routing_fixture(
    t0: &Timestamp,
) -> Result<(WebhookRoutingConfig, MachineState), Box<dyn Error>> {
    let mut routing = isolated_routing_with_default_for_personal();
    routing.linear_targets.insert(
        "ENG-10".to_owned(),
        vec![RepositoryId::parse("example/work-api")?],
    );
    routing.linear_targets.insert(
        "ENG-AMBIG".to_owned(),
        vec![
            RepositoryId::parse("example/work-api")?,
            RepositoryId::parse("example/personal-app")?,
        ],
    );
    routing
        .linear_team_targets
        .insert("OPS".to_owned(), RepositoryId::parse("example/work-api")?);

    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let tickets = vec![
        linear_ticket("lin-10", "ENG-10", t0, Vec::new())?,
        linear_ticket("lin-20", "OPS-20", t0, Vec::new())?,
        linear_ticket(
            "lin-30",
            "MISC-30",
            t0,
            vec!["github:example/work-api#99".to_owned()],
        )?,
        linear_ticket("lin-40", "UNMAPPED-40", t0, Vec::new())?,
        linear_ticket("lin-50", "ENG-AMBIG", t0, Vec::new())?,
    ];
    state.upsert_adapter(linear_adapter(t0, tickets)?);
    Ok((routing, state))
}

#[test]
fn external_linear_tickets_route_when_target_deduced_and_fail_closed_when_unmapped_or_ambiguous()
-> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let herdr = empty_herdr()?;
    let (routing, state) = linear_routing_fixture(&t0)?;

    for (id, ticket_id) in [("d-10", "lin-10"), ("d-20", "lin-20"), ("d-30", "lin-30")] {
        assert_work_target(
            &routing,
            &make_linear_decision(id, ticket_id, &t0)?,
            &state,
            &herdr,
        )?;
    }

    let unmapped_err = routing
        .resolve_decision_target(
            &make_linear_decision("d-40", "lin-40", &t0)?,
            &state,
            &herdr,
        )
        .err()
        .ok_or("expected fail-closed error for unmapped Linear ticket")?;
    assert!(matches!(
        unmapped_err,
        RunError::WebhookOriginUnresolved { .. }
    ));

    let ambig_err = routing
        .resolve_decision_target(
            &make_linear_decision("d-50", "lin-50", &t0)?,
            &state,
            &herdr,
        )
        .err()
        .ok_or("expected ambiguity error for multi-context Linear targets")?;
    assert!(ambig_err.to_string().contains("ambiguous"), "{ambig_err}");

    let mut reloaded_without_live_adapters =
        serde_json::from_str::<MachineState>(&serde_json::to_string(&state)?)?;
    assert!(reloaded_without_live_adapters.adapters().is_empty());
    assert_work_target(
        &routing,
        &make_linear_decision("d-10-mem", "lin-10", &t0)?,
        &reloaded_without_live_adapters,
        &herdr,
    )?;
    reloaded_without_live_adapters.set_updated_at(t0)?;
    Ok(())
}
