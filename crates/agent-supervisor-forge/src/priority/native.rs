use agent_supervisor_planning::Priority;
use agent_supervisor_process::command::JsonCommandRunner;
use serde_json::Value;

use crate::Result;

fn text<'a>(value: &'a Value, path: &str) -> Result<&'a str> {
    value
        .pointer(path)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| format!("Missing priority metadata: {path}"))
}

fn option(field: &Value, priority: Priority) -> Result<String> {
    let options = field
        .get("options")
        .and_then(Value::as_array)
        .ok_or("Missing native Priority options")?;
    let matches = options
        .iter()
        .filter(|option| {
            option
                .get("name")
                .and_then(Value::as_str)
                .and_then(Priority::from_name)
                == Some(priority)
        })
        .collect::<Vec<_>>();
    let [selected] = matches.as_slice() else {
        return Err("Missing or ambiguous native Priority option".to_owned());
    };
    text(selected, "/id").map(str::to_owned)
}

pub(super) fn write(
    item: &Value,
    priority: Priority,
    commands: &dyn JsonCommandRunner,
) -> Result<bool> {
    let projects = item
        .pointer("/projectItems/nodes")
        .and_then(Value::as_array)
        .ok_or("Incomplete project priorities")?;
    let fields = item
        .pointer("/issueFieldValues/nodes")
        .and_then(Value::as_array)
        .ok_or("Incomplete issue priorities")?;
    let mut mutations = Vec::new();
    for project in projects {
        let value = project
            .get("fieldValueByName")
            .ok_or("Missing project Priority metadata")?;
        if value.is_null() {
            continue;
        }
        let field = value.get("field").ok_or("Missing project Priority field")?;
        let option = option(field, priority)?;
        let project_id = text(project, "/project/id")?;
        let item_id = text(project, "/id")?;
        let field_id = text(field, "/id")?;
        mutations.push(format!(
            "mutation {{updateProjectV2ItemFieldValue(input:{{projectId:{},itemId:{},fieldId:{},value:{{singleSelectOptionId:{}}}}}){{projectV2Item{{id}}}}}}",
            json(project_id),
            json(item_id),
            json(field_id),
            json(&option)
        ));
    }
    for value in fields
        .iter()
        .filter(|value| value.pointer("/field/name").and_then(Value::as_str) == Some("Priority"))
    {
        let field = value.get("field").ok_or("Missing native Priority field")?;
        let option = option(field, priority)?;
        mutations.push(format!(
            "mutation {{updateIssueFieldValue(input:{{issueId:{},issueField:{{fieldId:{},singleSelectOptionId:{}}}}}){{issue{{id}}}}}}",
            json(text(item, "/id")?),
            json(text(field, "/id")?),
            json(&option)
        ));
    }
    if mutations.len() > 1 {
        return Err(
            "Several native Priority sources; arbitrate the authoritative field in the forge first"
                .to_owned(),
        );
    }
    let Some(mutation) = mutations.first() else {
        return Ok(false);
    };
    let response = commands
        .run(
            "gh",
            &[
                "api".into(),
                "graphql".into(),
                "-f".into(),
                format!("query={mutation}"),
            ],
        )
        .map_err(|error| {
            format!("Native Priority write uncertain; refresh before retry: {error}")
        })?;
    if response.get("errors").is_some() || response.pointer("/data").is_none_or(Value::is_null) {
        return Err("Native Priority write unconfirmed; refresh before retry".to_owned());
    }
    Ok(true)
}

fn json(text: &str) -> String {
    Value::String(text.to_owned()).to_string()
}
