use super::*;

#[test]
fn completed_work_releases_capacity_only_after_a_complete_read_of_the_same_scope()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let mut source = Source {
        scope: vec![GithubRepo::parse("acme-corp/service")?],
        ..Source::new()
    };
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    h.pass(2, &source, &dispatcher)?;
    *source
        .body
        .borrow_mut()
        .pointer_mut("/data/r0/issues/nodes")
        .ok_or("nodes")? = json!([]);
    source
        .body
        .borrow_mut()
        .as_object_mut()
        .ok_or("body")?
        .insert(
            "errors".into(),
            json!([{"path":["r0","issues"],"message":"temporary failure"}]),
        );
    h.pass(14, &source, &dispatcher)?;
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .len(),
        1
    );
    source
        .body
        .borrow_mut()
        .as_object_mut()
        .ok_or("body")?
        .remove("errors");
    source.include_issues = false;
    h.pass(16, &source, &dispatcher)?;
    assert_eq!(
        h.store
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .len(),
        1
    );
    source.include_issues = true;
    h.pass(18, &source, &dispatcher)?;
    assert!(
        h.store
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .is_empty()
    );
    assert_eq!(dispatcher.calls.get(), 1);
    Ok(())
}

#[test]
fn an_ignored_issue_does_not_consume_the_next_eligible_start() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    {
        let mut body = source.body.borrow_mut();
        let nodes = body
            .pointer_mut("/data/r0/issues/nodes")
            .and_then(Value::as_array_mut)
            .ok_or("nodes")?;
        let mut second = nodes.first().ok_or("first")?.clone();
        *second.get_mut("id").ok_or("id")? = json!("acme-issue-2");
        *second.get_mut("number").ok_or("number")? = json!(2);
        nodes.push(second);
    }
    let dispatcher = Dispatcher {
        store: &h.store,
        calls: Cell::new(0),
        outcome: Some(WakeupOutcome::Sent),
    };
    h.pass(0, &source, &dispatcher)?;
    let state = h.store.load_state()?.ok_or("state")?;
    agent_supervisor::control::ignore(&h.store, state.decisions().first().ok_or("decision")?.id())?;
    let report = h.pass(2, &source, &dispatcher)?;
    assert_eq!(report.sent_decisions.len(), 1);
    assert!(
        report
            .plan
            .ok_or("plan")?
            .items
            .iter()
            .any(|item| item.reason == Reason::Ignored)
    );
    assert!(
        h.store
            .load_state()?
            .ok_or("state")?
            .planning()
            .reservations
            .contains_key("acme-corp/service#2")
    );
    Ok(())
}
