use std::{collections::BTreeMap, process::Command, time::Duration};

use agent_supervisor_config::{Action, PromptRequest, ReviewConfig, WorkflowConfig, WorkflowForge};
use agent_supervisor_domain::CommitSha;
use agent_supervisor_process::command::execute_command;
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

fn command(settings: &ReviewConfig, program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("HOME", &settings.agent_home)
        .env("CODEX_HOME", settings.agent_home.join(".codex"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(&settings.checkout);
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
}

impl CodexAgent {
    fn run(&self, mut command: Command) -> Result<String> {
        let output = execute_command(&mut command, self.timeout).map_err(|e| e.to_string())?;
        if output.exit_code != Some(0) {
            return Err(format!("Coding/test command failed: {}", output.stderr));
        }
        Ok(output.stdout)
    }

    fn git(&self, settings: &ReviewConfig, args: &[&str]) -> Result<String> {
        let mut process = command(settings, "git");
        process.args(args);
        self.run(process).map(|s| s.trim().to_owned())
    }

    fn validate_checkout(&self, settings: &ReviewConfig, target: &Target) -> Result<()> {
        let checkout = settings
            .checkout
            .canonicalize()
            .map_err(|e| e.to_string())?;
        let agent_home = settings
            .agent_home
            .canonicalize()
            .map_err(|e| e.to_string())?;
        let engine_home = std::env::var_os("HOME")
            .and_then(|p| std::path::PathBuf::from(p).canonicalize().ok())
            .ok_or("Missing engine home")?;
        if [(&checkout, &agent_home), (&agent_home, &checkout)]
            .iter()
            .any(|(path, parent)| path.starts_with(parent))
            || agent_home == engine_home
        {
            return Err("Coding home must be separate from engine home and checkout".into());
        }
        let origin = self.git(settings, &["remote", "get-url", "origin"])?;
        let host = match target.forge {
            WorkflowForge::Github => "github.com",
            WorkflowForge::Bitbucket => "bitbucket.org",
        };
        if ![
            format!("git@{host}:{}.git", target.repository),
            format!("https://{host}/{}.git", target.repository),
            format!("https://{host}/{}", target.repository),
        ]
        .contains(&origin)
        {
            return Err("Coding checkout origin mismatch".into());
        }
        Ok(())
    }

    fn prepare_checkout(
        &self,
        settings: &ReviewConfig,
        target: &Target,
        snapshot: &Snapshot,
    ) -> Result<()> {
        self.validate_checkout(settings, target)?;
        self.git(
            settings,
            &["check-ref-format", "--branch", &snapshot.branch],
        )?;
        if self.git(settings, &["symbolic-ref", "--short", "HEAD"])? != snapshot.branch
            || !self.git(settings, &["status", "--porcelain"])?.is_empty()
        {
            return Err("Coding checkout must be clean on the PR branch".into());
        }
        if self.git(settings, &["rev-parse", "HEAD"])? != snapshot.head.as_str() {
            self.git(
                settings,
                &[
                    "fetch",
                    "origin",
                    &format!("refs/heads/{}", snapshot.branch),
                ],
            )?;
            if self.git(settings, &["rev-parse", "FETCH_HEAD"])? != snapshot.head.as_str() {
                return Err(
                    "Remote head changed during fetch; re-verify on the next invocation".into(),
                );
            }
            self.git(settings, &["merge", "--ff-only", "FETCH_HEAD"])?;
        }
        Ok(())
    }

    fn review(&self, settings: &ReviewConfig, prompt: &str, fix: bool) -> Result<Report> {
        let mut process = command(settings, "codex");
        process.args([
            "exec",
            "--ignore-user-config",
            "--ignore-rules",
            "--ephemeral",
            "--sandbox",
            if fix { "workspace-write" } else { "read-only" },
            "--json",
        ]);
        process.arg(format!("{prompt}\n\nReturn only a JSON object with needs_fix (boolean), changes (string), caveats (string). Do not approve, merge, publish a review, or push. {}", if fix { "Apply the requested fixes without committing." } else { "Review only; do not modify files." }));
        let output = self.run(process)?;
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
        self.prepare_checkout(&settings, target, snapshot)?;
        let verify = || -> Result<()> {
            if self.git(&settings, &["rev-parse", "HEAD"])? != snapshot.head.as_str()
                || !self.git(&settings, &["status", "--porcelain"])?.is_empty()
            {
                return Err("Checkout must be clean at the evaluated PR head".into());
            }
            Ok(())
        };
        verify()?;
        let report = self.review(
            &settings,
            &render(config, target, snapshot, &settings.workflow, "review", None)?,
            false,
        )?;
        verify()?;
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
        let changed = !self.git(&settings, &["status", "--porcelain"])?.is_empty();
        if changed && (!fixes_requested || report.needs_fix) {
            return Err("Unrequested or incomplete fix requires a human".into());
        }
        self.git(&settings, &["add", "--all", "--", "."])?;
        let patch = self.git(&settings, &["diff", "--cached", "--binary"])?;
        let status = self.git(&settings, &["status", "--porcelain"])?;
        let mut test = settings.tests.iter();
        let program = test.next().ok_or("Missing test command")?;
        let mut process = command(&settings, program);
        process.args(test);
        self.run(process)?;
        if self.git(&settings, &["rev-parse", "HEAD"])? != snapshot.head.as_str() {
            return Err("Coding agent or tests changed HEAD; re-verify manually".into());
        }
        if self.git(&settings, &["diff", "--cached", "--binary"])? != patch
            || self.git(&settings, &["status", "--porcelain"])? != status
            || !self.git(&settings, &["diff", "--binary"])?.is_empty()
        {
            return Err(
                "Tests modified the evaluated checkout; human verification required".into(),
            );
        }
        if !patch.is_empty() {
            self.git(
                &settings,
                &["commit", "-m", "fix: address pull request review"],
            )?;
            self.git(
                &settings,
                &[
                    "push",
                    "origin",
                    &format!("HEAD:refs/heads/{}", snapshot.branch),
                ],
            )?;
        }
        let head = CommitSha::parse(self.git(&settings, &["rev-parse", "HEAD"])?)
            .map_err(|e| e.to_string())?;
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
