use agent_supervisor_process::command::CommandRunner;
use serde_json::{Value, json};

use crate::Result;

use super::{DispatchIssue, DispatchLinearPort};

const ISSUE_QUERY: &str = "query SupervisorLinearIssue($id: String!) { issue(id: $id) { identifier title description url } }";

pub struct LinearDispatchAdapter<'a> {
    pub commands: &'a dyn CommandRunner,
    pub workspace: Option<&'a str>,
}

impl DispatchLinearPort for LinearDispatchAdapter<'_> {
    fn view_issue(&self, identifier: &str) -> Result<DispatchIssue> {
        let trimmed = identifier.trim();
        if trimmed.is_empty() {
            return Err("Linear issue identifier must not be empty".to_owned());
        }
        let mut args = vec![
            "api".to_owned(),
            ISSUE_QUERY.to_owned(),
            "--variables-json".to_owned(),
            json!({ "id": trimmed }).to_string(),
            "--no-input".to_owned(),
        ];
        if let Some(workspace) = self.workspace {
            args.push("--workspace".to_owned());
            args.push(workspace.to_owned());
        }
        let response = self.commands.run("linear", &args)?;
        if response
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|errors| !errors.is_empty())
        {
            return Err(format!("Linear GraphQL returned errors for `{trimmed}`"));
        }
        let issue = response
            .pointer("/data/issue")
            .filter(|value| value.is_object())
            .ok_or_else(|| format!("Linear issue `{trimmed}` not found"))?;
        let description = issue
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(DispatchIssue {
            title: issue
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned),
            body: description.clone(),
            body_text: description,
            url: issue.get("url").and_then(Value::as_str).map(str::to_owned),
        })
    }
}
