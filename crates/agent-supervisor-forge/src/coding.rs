mod checkout;

use std::{collections::BTreeMap, time::Duration};

use agent_supervisor_config::{Action, PromptRequest, ReviewConfig, WorkflowConfig};
use serde::Deserialize;
use serde_json::Value;

use super::{CodingAgent, Evaluation, Result, Snapshot, Target};

pub struct CodexAgent {
    pub timeout: Duration,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    needs_fix: bool,
    changes: String,
    caveats: String,
}

impl CodexAgent {
    fn review(&self, settings: &ReviewConfig, prompt: &str, fix: bool) -> Result<Report> {
        let mut process = checkout::command(settings, "codex");
        process.args([
            "exec",
            "--ignore-user-config",
            "--ignore-rules",
            "--ephemeral",
            "--sandbox",
            if fix { "workspace-write" } else { "read-only" },
            "--json",
        ]);
        process.arg(format!(
            "{prompt}\n\nReturn only a JSON object with needs_fix (boolean), changes (string), caveats (string). Do not approve, merge, publish a review, or push. {}",
            if fix {
                "Apply the requested fixes without committing."
            } else {
                "Review only; do not modify files."
            }
        ));
        let output = checkout::run_command(process, self.timeout)?;
        let events = output
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        if !events
            .iter()
            .any(|e| e.get("type").and_then(Value::as_str) == Some("turn.completed"))
        {
            return Err("Coding agent did not complete".into());
        }
        let report = events
            .iter()
            .rev()
            .find(|e| e.pointer("/item/type").and_then(Value::as_str) == Some("agent_message"))
            .and_then(|e| e.pointer("/item/text"))
            .and_then(Value::as_str)
            .ok_or("Missing coding result")?;
        let report: Report =
            serde_json::from_str(report).map_err(|e| format!("Invalid coding result: {e}"))?;
        if report.changes.trim().is_empty() || report.caveats.trim().is_empty() {
            return Err("Empty coding result".into());
        }
        Ok(report)
    }
}

impl CodingAgent for CodexAgent {
    fn evaluate(
        &self,
        config: &WorkflowConfig,
        target: &Target,
        snapshot: &Snapshot,
    ) -> Result<Evaluation> {
        let settings = config
            .resolve(
                &target.context,
                target.forge,
                &target.repository,
                Some(&target.bot),
            )
            .map_err(|e| e.to_string())?
            .review
            .ok_or("Repository has not opted into review")?;
        checkout::prepare_checkout(&settings, self.timeout, target, snapshot)?;
        checkout::verify_clean_head(&settings, self.timeout, snapshot)?;
        let report = self.review(
            &settings,
            &render(config, target, snapshot, &settings.workflow, "review", None)?,
            false,
        )?;
        checkout::verify_clean_head(&settings, self.timeout, snapshot)?;
        let fixes_requested = report.needs_fix;
        let report = if fixes_requested {
            self.review(
                &settings,
                &render(
                    config,
                    target,
                    snapshot,
                    &settings.workflow,
                    "fix",
                    Some(&format!("{}\n{}", report.changes, report.caveats)),
                )?,
                true,
            )?
        } else {
            report
        };
        let head = checkout::run_tests_and_push(
            &settings,
            self.timeout,
            snapshot,
            fixes_requested,
            report.needs_fix,
        )?;
        Ok(Evaluation {
            head,
            needs_fix: report.needs_fix,
            changes: report.changes,
            tests: format!("Passed: {}", settings.tests.join(" ")),
            caveats: report.caveats,
        })
    }
}

fn render(
    config: &WorkflowConfig,
    target: &Target,
    snapshot: &Snapshot,
    workflow: &str,
    step: &str,
    previous: Option<&str>,
) -> Result<String> {
    let resolved = config
        .resolve(
            &target.context,
            target.forge,
            &target.repository,
            Some(&target.bot),
        )
        .map_err(|e| e.to_string())?;
    let definition = resolved
        .workflows
        .get(workflow)
        .and_then(|w| w.steps.get(step))
        .ok_or_else(|| format!("Missing workflow {workflow} {step} step"))?;
    if definition.action != Some(Action::Agent)
        || definition
            .when
            .iter()
            .flatten()
            .any(|condition| condition != "open" || !snapshot.open)
    {
        return Err("review requires an eligible agent step".into());
    }
    let mut values = BTreeMap::from([
        ("pr.id".into(), target.number.to_string()),
        ("pr.head".into(), snapshot.head.to_string()),
        ("pr.title".into(), snapshot.title.clone()),
        ("pr.description".into(), snapshot.description.clone()),
    ]);
    if let Some(previous) = previous {
        values.insert(format!("steps.{workflow}.review.result"), previous.into());
    }
    values.retain(|key, _| {
        definition
            .variables
            .as_ref()
            .is_some_and(|allowed| allowed.contains(key))
    });
    config
        .render_prompt(
            PromptRequest {
                context: &target.context,
                forge: target.forge,
                repository: &target.repository,
                bot: Some(&target.bot),
                workflow,
                step,
            },
            &values,
        )
        .map(|p| p.to_markdown())
        .map_err(|e| e.to_string())
}
