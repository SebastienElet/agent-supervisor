use std::{error::Error, fs, path::Path};

use agent_supervisor_process::route::{Agent, Provider, RouteDecision};

use crate::{cli_support::bin_command, temp::TempDir, tools::write_executable_in};

fn run_route_json(path_env: &str) -> Result<RouteDecision, Box<dyn Error>> {
    let output = bin_command()
        .args(["route", "--json"])
        .env("PATH", path_env)
        .output()?;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn cli_route_json_executes_codexbar_without_fail_open_and_returns_selected_agent()
-> Result<(), Box<dyn Error>> {
    let temp = TempDir::new("route-cli-ok")?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codexbar");
    let log_file = temp.join("invocations.log");

    let script = format!(
        r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "--fail-open" ]; then
    echo "forbidden --fail-open flag" >&2
    exit 99
  fi
done
printf '%s\n' "$*" >> "{log}"
sub="$1"
shift
provider=""
window=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --provider) provider="$2"; shift 2 ;;
    --window) window="$2"; shift 2 ;;
    *) shift ;;
  esac
done
if [ "$sub" = "usage" ]; then
  case "$provider" in
    codex) cat "{fixtures}/codex_usage_ok.json"; exit 0 ;;
    antigravity) cat "{fixtures}/antigravity_usage_ok.json"; exit 0 ;;
    cursor) cat "{fixtures}/cursor_usage_ok.json"; exit 0 ;;
  esac
elif [ "$sub" = "guard" ]; then
  case "$provider:$window" in
    codex:weekly) cat "{fixtures}/codex_guard_ok.json"; exit 0 ;;
    antigravity:session) cat "{fixtures}/antigravity_guard_ok.json"; exit 0 ;;
    cursor:session) cat "{fixtures}/cursor_guard_session_ok.json"; exit 0 ;;
    cursor:weekly) cat "{fixtures}/cursor_guard_weekly_ok.json"; exit 0 ;;
  esac
fi
exit 1
"#,
        log = log_file.display(),
        fixtures = fixtures.display()
    );
    write_executable_in(temp.path(), "codexbar", &script)?;

    let path_env = format!("{}:/usr/bin:/bin", temp.path().display());
    let decision = run_route_json(&path_env)?;
    assert_eq!(decision.agent, Agent::Codex);
    assert_eq!(decision.provider, Some(Provider::Codex));
    assert_eq!(decision.command, Some(vec!["codex".to_owned()]));

    let plain_output = bin_command().arg("route").env("PATH", &path_env).output()?;
    assert!(plain_output.status.success());
    assert!(plain_output.stderr.is_empty());
    assert_eq!(plain_output.stdout, b"codex\n");

    let logged = fs::read_to_string(&log_file)?;
    assert!(!logged.contains("--fail-open"));
    assert!(logged.contains("usage --provider codex --json"));
    assert!(logged.contains("guard --provider codex --window weekly --min-remaining 10 --json"));
    Ok(())
}

#[test]
fn cli_route_json_returns_none_when_codexbar_exits_nonzero_with_valid_stdout_or_is_missing()
-> Result<(), Box<dyn Error>> {
    let temp = TempDir::new("route-cli-fail")?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codexbar");

    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "usage" ]; then
  cat "{fixtures}/codex_usage_ok.json"
  exit 1
fi
exit 69
"#,
        fixtures = fixtures.display()
    );
    write_executable_in(temp.path(), "codexbar", &script)?;

    let path_env = format!("{}:/usr/bin:/bin", temp.path().display());
    let decision = run_route_json(&path_env)?;
    assert_eq!(decision.agent, Agent::None);
    assert_eq!(decision.provider, None);
    assert_eq!(decision.command, None);

    let empty_dir = TempDir::new("route-cli-empty-path")?;
    let missing_decision = run_route_json(empty_dir.path().to_str().ok_or("empty path")?)?;
    assert_eq!(missing_decision.agent, Agent::None);
    assert_eq!(missing_decision.command, None);
    Ok(())
}
