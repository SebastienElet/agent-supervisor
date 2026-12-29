use super::*;

fn with_top_field(field: &str, value: Value) -> Result<Value, Box<dyn Error>> {
    let mut payload = sample_github_adapter_result_json();
    payload
        .as_object_mut()
        .ok_or("object")?
        .insert(field.to_owned(), value);
    Ok(payload)
}

fn with_pointer_insert(pointer: &str, field: &str, value: Value) -> Result<Value, Box<dyn Error>> {
    let mut payload = sample_github_adapter_result_json();
    payload
        .pointer_mut(pointer)
        .and_then(Value::as_object_mut)
        .ok_or("target object")?
        .insert(field.to_owned(), value);
    Ok(payload)
}

fn with_pointer_remove(pointer: &str, field: &str) -> Result<Value, Box<dyn Error>> {
    let mut payload = sample_github_adapter_result_json();
    let obj = if pointer.is_empty() {
        payload.as_object_mut()
    } else {
        payload.pointer_mut(pointer).and_then(Value::as_object_mut)
    };
    obj.ok_or("target object")?.remove(field);
    Ok(payload)
}

#[test]
fn adapter_result_rejects_invalid_json_structure_and_fields() -> Result<(), Box<dyn Error>> {
    assert!(matches!(
        ApiConsumption::new(ConsumptionUnit::Points, 10, Some(5001), Some(5000), None),
        Err(ValidationError::InvalidCombination { .. })
    ));
    assert!(matches!(
        ApiConsumption::new(ConsumptionUnit::Points, 0, Some(0), Some(0), None),
        Err(ValidationError::InvalidField { field: "limit", .. })
    ));

    assert_json_rejected(
        with_top_field("schema_version", json!(2))?,
        "unsupported schema_version 2",
    )?;
    assert_json_rejected(
        with_top_field("unexpected", json!(true))?,
        "unknown field `unexpected`",
    )?;
    assert_json_rejected(
        with_pointer_insert("/api_consumption", "extra", json!(1))?,
        "unknown field `extra`",
    )?;
    assert_json_rejected(
        with_pointer_remove("/pull_requests/0", "reviews")?,
        "missing field `reviews`",
    )?;
    assert_json_rejected(
        with_pointer_remove("", "partial_errors")?,
        "missing field `partial_errors`",
    )?;
    assert_json_rejected(
        with_pointer_remove("/pull_requests/0/threads/0", "is_outdated")?,
        "missing field `is_outdated`",
    )?;
    assert_json_rejected(
        with_pointer_insert("/pull_requests/0/ci_runs/0", "attempt", json!(0))?,
        "nonzero",
    )?;
    assert_json_rejected(
        with_pointer_insert(
            "/pull_requests/0",
            "head_sha",
            json!("4AB8C7C0123456789ABCDEF0123456789ABCDEF0"),
        )?,
        "invalid field `head_sha`",
    )?;
    Ok(())
}

#[test]
fn adapter_result_rejects_source_mismatches() -> Result<(), Box<dyn Error>> {
    assert_json_rejected(
        with_pointer_insert("/pull_requests/0", "forge", json!("bitbucket"))?,
        "adapter `github` cannot emit items or errors for `bitbucket`",
    )?;
    assert_json_rejected(
        with_top_field("adapter", json!("linear"))?,
        "adapter `linear` cannot emit items or errors for `github`",
    )?;

    let mut bitbucket_with_ticket = sample_github_adapter_result_json();
    let bb_obj = bitbucket_with_ticket.as_object_mut().ok_or("object")?;
    bb_obj.insert("adapter".to_owned(), json!("bitbucket"));
    bb_obj.insert("pull_requests".to_owned(), json!([]));
    assert_json_rejected(
        bitbucket_with_ticket,
        "adapter `bitbucket` cannot emit items or errors for `github_issues`",
    )?;

    assert_json_rejected(
        with_top_field(
            "partial_errors",
            json!([{
                "scope": { "kind": "ticket", "tracker": "linear", "id": "lin-1" },
                "code": "graphql_partial",
                "message": "mismatched tracker error"
            }]),
        )?,
        "adapter `github` cannot emit items or errors for `linear`",
    )?;
    assert_json_rejected(
        with_top_field(
            "partial_errors",
            json!([{
                "scope": { "kind": "herdr_workspace", "workspace_id": "w2" },
                "code": "herdr_git_command_timeout",
                "message": "herdr workspace `w2` timed out"
            }]),
        )?,
        "adapter `github` cannot emit items or errors for `herdr`",
    )?;
    Ok(())
}

#[test]
fn adapter_result_rejects_duplicates_and_partial_error_conflicts() -> Result<(), Box<dyn Error>> {
    assert_json_rejected(
        with_top_field(
            "pull_requests",
            json!([sample_github_pr_json(3), sample_github_pr_json(3)]),
        )?,
        "duplicate pull_request identifier",
    )?;

    let existing_ticket = sample_github_adapter_result_json()
        .get("tickets")
        .and_then(Value::as_array)
        .and_then(|t| t.first())
        .cloned()
        .ok_or("ticket")?;
    assert_json_rejected(
        with_top_field("tickets", json!([existing_ticket.clone(), existing_ticket]))?,
        "duplicate ticket identifier",
    )?;

    for (scope, message) in [
        (
            json!({
                "kind": "pull_request",
                "forge": "github",
                "repository": "SebastienElet/agent-supervisor",
                "number": 3
            }),
            "PR 3 had partial GraphQL errors",
        ),
        (
            json!({
                "kind": "repository",
                "forge": "github",
                "repository": "SebastienElet/agent-supervisor"
            }),
            "repository query failed partially",
        ),
        (
            json!({
                "kind": "ticket",
                "tracker": "github_issues",
                "id": "I_kwDO3"
            }),
            "ticket failed partially",
        ),
    ] {
        assert_json_rejected(
            with_top_field(
                "partial_errors",
                json!([{
                    "scope": scope,
                    "code": "graphql_partial",
                    "message": message
                }]),
            )?,
            "cannot be present while also listed in partial_errors",
        )?;
    }
    Ok(())
}
