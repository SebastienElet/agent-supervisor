use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use agent_supervisor_domain::AdapterResult;

use crate::support;

const PRS: &str = "/repositories/acme/service/pullrequests?state=OPEN&pagelen=50";
const STATUSES: &str = "/repositories/acme/service/commit/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/statuses?pagelen=100";
const COMMENTS: &str = "/repositories/acme/service/pullrequests/42/comments?pagelen=100";
const TASKS: &str = "/repositories/acme/service/pullrequests/42/tasks?pagelen=100";
const PIPELINES: &str = "/repositories/acme/service/pipelines?target.commit.hash=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&pagelen=100";
const STEPS: &str = "/repositories/acme/service/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps?pagelen=100";

fn events(result: &AdapterResult) -> Vec<String> {
    result.event_ids().iter().map(ToString::to_string).collect()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, Box<dyn Error>> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!("bkt-cli-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn script(&self, body: &str) -> Result<PathBuf, Box<dyn Error>> {
        let path = self.0.join("bkt");
        support::write_executable(&path, &format!("#!/bin/sh\nset -eu\n{body}\n"))?;
        Ok(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture_script(tmp: &TempDir) -> Result<PathBuf, Box<dyn Error>> {
    let responses: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/bitbucket_cloud.json"))?;
    let mut cases = Vec::new();
    for (index, (path, response)) in responses.as_object().ok_or("responses")?.iter().enumerate() {
        fs::write(tmp.0.join(format!("{index}.json")), response.to_string())?;
        cases.push(format!(
            "'{path}') cat \"$BITBUCKET_FIXTURES/{index}.json\" ;;"
        ));
    }
    tmp.script(&format!(
        "printf '%s\\n' \"$*\" >> \"$BITBUCKET_FIXTURES/args.log\"\ncase \"$2\" in\n{}\n*) exit 7 ;;\nesac",
        cases.join("\n")
    ))
}

fn cli(tmp: &TempDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"));
    command
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", tmp.0.display()))
        .env("BITBUCKET_FIXTURES", &tmp.0);
    command.args(["digest", "--forge", "bitbucket", "--repo", "acme/service"]);
    command
}

#[test]
fn cli_uses_bkt_context_and_emits_normalized_json_and_summary() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    fixture_script(&tmp)?;
    let output = cli(&tmp)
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
        fs::read_to_string(tmp.0.join("args.log"))?
            .lines()
            .collect::<Vec<_>>(),
        [PRS, STATUSES, PIPELINES, COMMENTS, TASKS, STEPS]
            .map(|path| format!("api {path} --method GET --context work"))
    );
    let output = cli(&tmp).output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains(
        "bitbucket digest [ok]: 1 PR(s), 0 partial error(s), requests=6, poll interval=600s"
    ));
    let previous_path = tmp.0.join("previous.json");
    fs::write(&previous_path, serde_json::to_string(&result)?)?;
    let output = cli(&tmp)
        .arg("--json")
        .arg("--previous-state")
        .arg(&previous_path)
        .output()?;
    assert!(output.status.success());
    let skipped: AdapterResult = serde_json::from_slice(&output.stdout)?;
    assert_eq!(skipped.api_consumption().consumed(), 0);
    assert_eq!(
        fs::read_to_string(tmp.0.join("args.log"))?.lines().count(),
        12
    );
    assert_eq!(skipped.pull_requests(), result.pull_requests());
    Ok(())
}

#[test]
fn invalid_cli_configuration_never_calls_bkt() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    fixture_script(&tmp)?;
    for args in [
        vec!["--poll-interval-secs", "0"],
        vec!["--poll-interval-secs", "120"],
        vec!["--timeout-secs", "0"],
        vec!["--requests-per-hour", "1001"],
        vec!["--bitbucket-edition", "unknown"],
    ] {
        let output = cli(&tmp).args(args).output()?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
        assert!(!tmp.0.join("args.log").exists());
    }
    Ok(())
}
