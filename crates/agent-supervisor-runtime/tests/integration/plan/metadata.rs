#![expect(
    clippy::indexing_slicing,
    reason = "test fixtures have fixed, asserted sizes"
)]

use std::error::Error;

use agent_supervisor_collect::metadata::{github_metadata, linear_metadata};
use agent_supervisor_planning::{DependencyResolution, Priority};
use serde_json::json;

use crate::queue_support::now;

#[test]
fn github_and_linear_metadata_are_read_without_trusting_incomplete_connections()
-> Result<(), Box<dyn Error>> {
    let connection = |nodes| json!({"nodes": nodes, "pageInfo":{"hasNextPage": false}});
    let mut github = json!({"createdAt": now()?, "body":"## Goal\nReturn a stable result\n## Acceptance criteria\nThe regression test passes", "author":{"login":"acme-user"}, "assignees": connection(json!([])), "labels":connection(json!([{"name":"urgent"}])), "projectItems":connection(json!([{"fieldValueByName":{"name":"Low"}}])), "issueFieldValues":connection(json!([])), "blockedBy":connection(json!([{"number":2,"repository":{"nameWithOwner":"acme-corp/service"},"state":"CLOSED","stateReason":"NOT_PLANNED"}]))});
    let parsed = github_metadata(&github);
    assert!(parsed.complete);
    assert_eq!(parsed.priority, Priority::P3);
    assert_eq!(
        parsed.dependencies[0].resolution,
        DependencyResolution::NotPlanned
    );
    github["projectItems"] = connection(json!([]));
    github["issueFieldValues"] = connection(json!([{"name":"High", "field":{"name":"Priority"}}]));
    assert_eq!(github_metadata(&github).priority, Priority::P1);
    github["issueFieldValues"] = connection(json!([]));
    assert_eq!(github_metadata(&github).priority, Priority::P0);
    for field in [
        "assignees",
        "labels",
        "blockedBy",
        "projectItems",
        "issueFieldValues",
    ] {
        let mut truncated = github.clone();
        truncated[field]["pageInfo"]["hasNextPage"] = json!(true);
        assert!(!github_metadata(&truncated).complete, "{field}");
        truncated[field] = json!(null);
        assert!(!github_metadata(&truncated).complete, "{field}");
    }
    github["projectItems"] = connection(json!([{"fieldValueByName":{"name":"unknown"}}]));
    assert!(!github_metadata(&github).complete);
    github["projectItems"] =
        connection(json!([{"fieldValueByName":{"name":"P0"}},{"fieldValueByName":{"name":"P1"}}]));
    assert!(!github_metadata(&github).complete);
    let mut linear = json!({"createdAt":now()?, "description":"## Objective\nExpose the result\n## Validation\nRun the test", "creator":{"id":"acme-user"}, "assignee":null, "labels":connection(json!([{"name":"urgent"}])), "priority":0});
    for (native, expected) in [
        (0, Priority::P0),
        (1, Priority::P0),
        (2, Priority::P1),
        (3, Priority::P2),
        (4, Priority::P3),
    ] {
        linear["priority"] = json!(native);
        let parsed = linear_metadata(&linear);
        assert!(parsed.complete);
        assert_eq!(parsed.priority, expected);
    }
    linear["priority"] = json!(5);
    assert!(!linear_metadata(&linear).complete);
    assert!(!github_metadata(&json!({})).complete);
    Ok(())
}
