use std::{collections::BTreeMap, fs, path::Path, process::Output, time::Duration};

use agent_supervisor_config::{WorkflowConfig, WorkflowForge};
use agent_supervisor_domain::CommitSha;
use agent_supervisor_forge::{CodexAgent, CodingAgent, Snapshot, Target};
use serde_json::json;

use crate::{
    cli_support::bin_command,
    temp::{TempDir, set_mode},
};

use super::{
    harness::{Harness, TestResult, assert_review_status},
    harness_tools::script,
};

fn copy_dir_recursive(src: &Path, dst: &Path) -> TestResult {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn configure_two_repo_review_fixture(harness: &Harness, global_agents: &Path) -> TestResult {
    copy_dir_recursive(
        &harness.root.join("checkout"),
        &harness.root.join("checkout-other"),
    )?;
    copy_dir_recursive(
        &harness.root.join("remote"),
        &harness.root.join("remote-other"),
    )?;
    fs::create_dir_all(harness.root.join("agent-other"))?;
    let other_git_config = harness.root.join("checkout-other/.git/config");
    fs::write(
        &other_git_config,
        fs::read_to_string(&other_git_config)?.replace(
            &harness.root.join("remote").to_string_lossy().into_owned(),
            &harness.root.join("remote-other").to_string_lossy(),
        ),
    )?;

    let git_script = format!(
        r#"#!/bin/sh
if [ "$1 $2 $3" = 'remote get-url origin' ]; then
  case "$PWD" in
    */checkout-other) printf 'https://github.com/acme-corp/other.git\n' ;;
    *) printf 'https://github.com/acme-corp/service.git\n' ;;
  esac
else
  exec '{}' "$@"
fi
"#,
        harness.git
    );
    script(&harness.root.join("bin/git"), &git_script)?;

    let root_dir = harness.root.path().display();
    let gh_script = format!(
        r#"#!/bin/sh
set -eu
head=$('{}' --git-dir='{root_dir}/remote' rev-parse refs/heads/service-fix)
case "$4" in
  user) printf '{{"id":1001,"login":"work-bot"}}\n' ;;
  graphql)
    case "$*" in
      *name=other*) sed "s/@HEAD@/$head/g" '{root_dir}/snapshot-other.json' ;;
      *) sed "s/@HEAD@/$head/g" '{root_dir}/snapshot.json' ;;
    esac
    ;;
  */reviews)
    printf '%s\n' "$*" >> '{root_dir}/writes'
    case "$*" in *event=APPROVE*) state=APPROVED ;; *) state=COMMENTED ;; esac
    printf '{{"commit_id":"%s","state":"%s"}}\n' "$head" "$state" ;;
  */merge) printf '%s\n' "$*" >> '{root_dir}/writes'; printf '{{"merged":true}}\n' ;;
  *) exit 1 ;;
esac
"#,
        harness.git,
    );
    script(&harness.root.join("bin/gh"), &gh_script)?;
    fs::write(
        harness.root.join("snapshot-other.json"),
        json!({"data":{"repository":{"nameWithOwner":"acme-corp/other","viewerPermission":"WRITE","pullRequest":{
            "headRefOid":"@HEAD@","headRefName":"service-fix","title":"Other fix","body":"Plain PR body","state":"OPEN","isDraft":false,"mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":"APPROVED","viewerCanUpdate":true,
            "closingIssuesReferences":{"nodes":[],"pageInfo":{"hasNextPage":false}},
            "reviewRequests":{"nodes":[{"requestedReviewer":{"databaseId":2001}}],"pageInfo":{"hasNextPage":false}},"commits":{"nodes":[{"commit":{"oid":"@HEAD@","statusCheckRollup":{"state":"SUCCESS"}}}]}
        }}}}).to_string(),
    )?;
    write_two_repo_config(harness, global_agents)
}

fn write_two_repo_config(harness: &Harness, global_agents: &Path) -> TestResult {
    let root_dir = harness.root.path().display();
    let config = format!(
        r#"
version = 1
[workflows.review-loop.steps.review]
on = ["review_requested"]
action = "agent"
priority = 100
prompt = "review.md"
variables = ["repo","pr.head","pr.description"]
[workflows.review-loop.steps.fix]
on = ["changes_requested"]
action = "agent"
priority = 90
prompt = "fix.md"
variables = ["repo","pr.head","steps.review-loop.review.result"]
[contexts.work]
bots = ["1001"]
[contexts.work.repositories."acme-corp/service"]
forge = "github"
[contexts.work.repositories."acme-corp/service".steps.review-loop.review]
prompt_files = ["criteria/service-review.md", "{}"]
[contexts.work.repositories."acme-corp/service".bots."1001"]
permissions = ["publish"]
workflows = ["review-loop"]
[contexts.work.repositories."acme-corp/service".bots."1001".review]
workflow = "review-loop"
reviewer = "2001"
checkout = "{root_dir}/checkout"
agent_home = "{root_dir}/agent"
tests = ["/bin/sh", "{root_dir}/verify"]
[contexts.work.repositories."acme-corp/other"]
forge = "github"
[contexts.work.repositories."acme-corp/other".bots."1001"]
permissions = ["publish"]
workflows = ["review-loop"]
[contexts.work.repositories."acme-corp/other".bots."1001".review]
workflow = "review-loop"
reviewer = "2001"
checkout = "{root_dir}/checkout-other"
agent_home = "{root_dir}/agent-other"
tests = ["/bin/sh", "{root_dir}/verify"]
"#,
        global_agents.display(),
    );
    fs::write(harness.root.join("trusted/config.toml"), config)?;
    Ok(())
}

fn run_review_for_repo(
    harness: &Harness,
    repo: &str,
) -> Result<Output, Box<dyn std::error::Error>> {
    let base_cmd = harness.review_command("--config-dir", "trusted")?;
    let args: Vec<String> = base_cmd
        .get_args()
        .map(|arg| {
            if arg == "acme-corp/service" {
                repo.to_owned()
            } else {
                arg.to_string_lossy().into_owned()
            }
        })
        .collect();
    let mut cmd = bin_command();
    cmd.args(args);
    for (key, value) in base_cmd.get_envs() {
        if let Some(value) = value {
            cmd.env(key, value);
        }
    }
    Ok(cmd
        .env("GH_TOKEN", "neutral-engine-token")
        .env("BKT_TOKEN", "neutral-engine-token")
        .env("ENGINE_SECRET", "neutral-fixture")
        .output()?)
}

#[test]
fn configured_prompt_files_reach_reviewer_only_for_configured_repo_while_isolated() -> TestResult {
    let harness = Harness::new(false)?;
    let external = TempDir::new("review-external-instructions")?;
    let global_agents = external.join("AGENTS.md");
    fs::write(
        &global_agents,
        "# Global Operator Policy\n\nCheck `${{ github.event }}` and avoid unverified assumptions.\n",
    )?;
    fs::create_dir_all(harness.root.join("trusted/criteria"))?;
    fs::write(
        harness.root.join("trusted/criteria/service-review.md"),
        "# Service Review Criteria\n\n- Flag missing failure-path tests.",
    )?;
    configure_two_repo_review_fixture(&harness, &global_agents)?;

    let service_output = harness.run()?;
    assert_review_status(&service_output, "human")?;
    let service_stdout = String::from_utf8(service_output.stdout)?;
    assert!(
        service_stdout.contains("Missing Approve permission"),
        "{service_stdout}"
    );
    let service_prompts = fs::read_to_string(harness.root.join("agent/prompts"))?;
    assert!(service_prompts.contains("--ignore-user-config --ignore-rules"));
    assert!(service_prompts.contains("--sandbox read-only"));
    assert!(service_prompts.contains("Flag missing failure-path tests."));
    assert!(
        service_prompts.contains("Check `${{ github.event }}` and avoid unverified assumptions.")
    );
    let writes = fs::read_to_string(harness.root.join("writes"))?;
    assert!(!writes.contains("event=APPROVE"), "{writes}");
    assert!(!writes.contains("/merge"), "{writes}");

    let other_output = run_review_for_repo(&harness, "acme-corp/other")?;
    assert_review_status(&other_output, "human")?;
    let other_prompts = fs::read_to_string(harness.root.join("agent-other/prompts"))?;
    assert!(other_prompts.contains("acme-corp/other"));
    assert!(!other_prompts.contains("Flag missing failure-path tests."));
    assert!(!other_prompts.contains("Global Operator Policy"));
    Ok(())
}

#[test]
fn missing_or_unreadable_prompt_file_stops_review_visibly_without_invoking_codex() -> TestResult {
    let harness = Harness::new(false)?;
    let config_path = harness.root.join("trusted/config.toml");
    let base_config = fs::read_to_string(&config_path)?;
    fs::write(
        &config_path,
        format!(
            "{base_config}\n[contexts.work.repositories.\"acme-corp/service\".steps.review-loop.review]\nprompt_files = [\"criteria/missing.md\"]\n"
        ),
    )?;

    let missing_output = harness.run()?;
    assert!(!missing_output.status.success());
    let stderr = String::from_utf8(missing_output.stderr)?;
    assert!(stderr.contains("criteria/missing.md"), "{stderr}");
    assert!(stderr.contains("cannot read"), "{stderr}");
    assert!(!harness.root.join("agent/prompts").exists());
    assert!(!harness.root.join("writes").exists());

    fs::create_dir_all(harness.root.join("trusted/criteria"))?;
    let unreadable = harness.root.join("trusted/criteria/unreadable.md");
    fs::write(&unreadable, "# Criteria\n")?;
    set_mode(&unreadable, 0o000)?;
    fs::write(
        &config_path,
        format!(
            "{base_config}\n[contexts.work.repositories.\"acme-corp/service\".steps.review-loop.review]\nprompt_files = [\"criteria/unreadable.md\"]\n"
        ),
    )?;

    let unreadable_output = harness.run()?;
    let _ = set_mode(&unreadable, 0o600);
    assert!(!unreadable_output.status.success());
    let stderr = String::from_utf8(unreadable_output.stderr)?;
    assert!(stderr.contains("criteria/unreadable.md"), "{stderr}");
    assert!(stderr.contains("cannot read"), "{stderr}");
    assert!(!harness.root.join("agent/prompts").exists());
    assert!(!harness.root.join("writes").exists());
    Ok(())
}

#[test]
fn prompt_file_removed_after_config_load_stops_codex_agent_evaluate() -> TestResult {
    let harness = Harness::new(false)?;
    fs::create_dir_all(harness.root.join("trusted/criteria"))?;
    let criteria = harness.root.join("trusted/criteria/service.md");
    fs::write(&criteria, "# Criteria\n- Verify tests.\n")?;
    let config_path = harness.root.join("trusted/config.toml");
    let base_config = fs::read_to_string(&config_path)?;
    fs::write(
        &config_path,
        format!(
            "{base_config}\n[contexts.work.repositories.\"acme-corp/service\".steps.review-loop.review]\nprompt_files = [\"criteria/service.md\"]\n"
        ),
    )?;

    let config = WorkflowConfig::load(&harness.root.join("trusted"))?;
    fs::remove_file(&criteria)?;
    let head = CommitSha::parse(harness.git(&["rev-parse", "HEAD"])?)?;
    let agent = CodexAgent {
        timeout: Duration::from_secs(30),
    };
    let target = Target {
        context: "work".to_owned(),
        forge: WorkflowForge::Github,
        repository: "acme-corp/service".to_owned(),
        number: 7,
        bot: "1001".to_owned(),
    };
    let snapshot = Snapshot {
        head,
        bot: "1001".to_owned(),
        requested_reviewers: vec!["2001".to_owned()],
        reviewer_logins: BTreeMap::new(),
        open: true,
        ci_green: true,
        protections_satisfied: true,
        additional_approver: true,
        can_publish: true,
        can_approve: false,
        can_merge: false,
        title: "Service fix".to_owned(),
        description: "Body".to_owned(),
        branch: "service-fix".to_owned(),
    };
    let err = agent
        .evaluate(&config, &target, &snapshot)
        .err()
        .ok_or("expected missing prompt_file to stop evaluation")?;
    assert!(err.contains("criteria/service.md"), "{err}");
    assert!(err.contains("cannot read"), "{err}");
    assert!(!harness.root.join("agent/prompts").exists());
    Ok(())
}
