use super::*;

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
    let result = write_priority(&h.args, &h.target, Priority::P0, &commands)?;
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
        assert!(write_priority(&h.args, &h.target, Priority::P0, &commands).is_err());
        assert_eq!(commands.calls.borrow().len(), 1);
    }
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
    let error = write_priority(&h.args, &h.target, Priority::P0, &commands)
        .err()
        .ok_or("write accepted")?;
    assert!(error.contains("uncertain"));
    assert_eq!(commands.calls.borrow().len(), 3);
    fs::write(h.root.join("config.toml"), "invalid = [")?;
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
    let path = h.root.join("config.toml");
    fs::write(
        &path,
        r#"version = 1

[linear]
team = "ACME"
[linear.targets]
ACME-42 = ["acme-corp/service"]

[contexts.work.repositories."acme-corp/service"]
forge = "github"
collect = false
policy = "trusted"
user = "work-bot"
"#,
    )?;
    let commands = Commands {
        responses: RefCell::new(
            vec![json!({"data":{"issueUpdate":{"success":true,"issue":{"identifier":"ACME-42","priority":1}}}})]
                .into(),
        ),
        ..Default::default()
    };
    assert!(write_priority(&h.args, &h.target, Priority::P0, &commands)?.contains("P0"));
    assert_eq!(
        commands
            .calls
            .borrow()
            .first()
            .map(|(program, _)| program.as_str()),
        Some("linear")
    );
    h.sources("observe")?;
    assert!(write_priority(&h.args, &h.target, Priority::P0, &commands).is_err());
    assert_eq!(commands.calls.borrow().len(), 1);
    Ok(())
}

#[test]
fn project_priority_updates_the_exact_project_item() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let response = |name| json!({"data":{"repository":{"issueOrPullRequest":{"id":"issue-1","projectItems":{"nodes":[{"id":"project-item-1","project":{"id":"project-1"},"fieldValueByName":{"name":name,"field":{"id":"field-1","options":[{"id":"option-0","name":"P0"}]}}}],"pageInfo":{"hasNextPage":false}},"issueFieldValues":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}});
    let commands = Commands {
        responses: RefCell::new(
            vec![
                response("P3"),
                json!({"data":{"updateProjectV2ItemFieldValue":{"projectV2Item":{"id":"project-item-1"}}}}),
                response("P0"),
            ]
            .into(),
        ),
        ..Default::default()
    };
    write_priority(&h.args, &h.target, Priority::P0, &commands)?;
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
