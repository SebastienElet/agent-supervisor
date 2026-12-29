use std::{error::Error, fs, path::Path, process::Command};

use agent_supervisor_domain::AdapterResult;

use crate::{cli_support::bin_command, temp::TempDir, tools::write_executable_in};

const PRS: &str = "/repositories/acme/service/pullrequests?state=OPEN&pagelen=50";
const STATUSES: &str = "/repositories/acme/service/commit/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/statuses?pagelen=100";
const COMMENTS: &str = "/repositories/acme/service/pullrequests/42/comments?pagelen=100";
const TASKS: &str = "/repositories/acme/service/pullrequests/42/tasks?pagelen=100";
const PIPELINES: &str = "/repositories/acme/service/pipelines?target.commit.hash=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&pagelen=100";
const STEPS: &str = "/repositories/acme/service/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps?pagelen=100";

fn events(result: &AdapterResult) -> Vec<String> {
    result.event_ids().iter().map(ToString::to_string).collect()
}

fn fixture_script(root: &Path) -> Result<(), Box<dyn Error>> {
    let responses: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/bitbucket_cloud.json"))?;
    let mut cases = Vec::new();
    for (index, (path, response)) in responses.as_object().ok_or("responses")?.iter().enumerate() {
        fs::write(root.join(format!("{index}.json")), response.to_string())?;
        cases.push(format!(
            "'{path}') cat \"$BITBUCKET_FIXTURES/{index}.json\" ;;"
        ));
    }
    write_executable_in(
        root,
        "bkt",
        &format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$*\" >> \"$BITBUCKET_FIXTURES/args.log\"\ncase \"$2\" in\n{}\n*) exit 7 ;;\nesac\n",
            cases.join("\n")
        ),
    )?;
    Ok(())
}

fn cli(root: &Path) -> Command {
    let mut command = bin_command();
    command
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
        .env("BITBUCKET_FIXTURES", root);
    command.args(["digest", "--forge", "bitbucket", "--repo", "acme/service"]);
    command
}

#[test]
fn cli_uses_bkt_context_and_emits_normalized_json_and_summary() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("bkt-cli")?;
    fixture_script(tmp.path())?;
    let output = cli(tmp.path())
        .args(["--json", "--bkt-context", "work"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let result: AdapterResult = serde_json::from_slice(&output.stdout)?;
    assert!(!result.is_partial(), "{:?}", result.partial_errors());
    assert!(
        events(&result).contains(&"bitbucket:acme/service#42:comment=9007199254740993".to_owned())
    );
    assert_eq!(
        fs::read_to_string(tmp.join("args.log"))?
            .lines()
            .collect::<Vec<_>>(),
        [PRS, STATUSES, PIPELINES, COMMENTS, TASKS, STEPS]
            .map(|path| format!("api {path} --method GET --context work"))
    );
    let output = cli(tmp.path()).output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains(
        "bitbucket digest [ok]: 1 PR(s), 0 partial error(s), requests=6, poll interval=600s"
    ));
    let previous_path = tmp.join("previous.json");
    fs::write(&previous_path, serde_json::to_string(&result)?)?;
    let output = cli(tmp.path())
        .arg("--json")
        .arg("--previous-state")
        .arg(&previous_path)
        .output()?;
    assert!(output.status.success());
    let skipped: AdapterResult = serde_json::from_slice(&output.stdout)?;
    assert_eq!(skipped.api_consumption().consumed(), 0);
    assert_eq!(
        fs::read_to_string(tmp.join("args.log"))?.lines().count(),
        12
    );
    assert_eq!(skipped.pull_requests(), result.pull_requests());
    Ok(())
}

#[test]
fn invalid_cli_configuration_never_calls_bkt() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("bkt-cli-invalid")?;
    fixture_script(tmp.path())?;
    for args in [
        vec!["--poll-interval-secs", "0"],
        vec!["--poll-interval-secs", "120"],
        vec!["--timeout-secs", "0"],
        vec!["--requests-per-hour", "1001"],
        vec!["--bitbucket-edition", "unknown"],
    ] {
        let output = cli(tmp.path()).args(args).output()?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
        assert!(!tmp.join("args.log").exists());
    }
    Ok(())
}
