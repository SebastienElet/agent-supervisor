use std::{env, error::Error, process::Command, time::Duration};

use agent_supervisor_domain::CommitSha;
use agent_supervisor_process::command::{CommandOutput, execute_command};
use serde_json::Value;

mod bitbucket_linear;
mod codexbar;
mod github;
mod herdr;

pub(crate) type TestResult = Result<(), Box<dyn Error>>;

const CONTRACT_ENV: &str = "AGENT_SUPERVISOR_CONTRACT_TESTS";
const DEFAULT_GH_REPO: &str = "SebastienElet/agent-supervisor";
pub(crate) const TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const FIXED_TS: &str = "2026-12-28T12:00:00Z";

pub(crate) fn opt_in() -> bool {
    env::var(CONTRACT_ENV).as_deref() == Ok("1")
}

pub(crate) fn env_value(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

pub(crate) fn gh_repo_slug() -> String {
    env_value("AGENT_SUPERVISOR_CONTRACT_GH_REPO").unwrap_or_else(|| DEFAULT_GH_REPO.to_owned())
}

pub(crate) fn run_words(program: &str, args: &str) -> Result<CommandOutput, Box<dyn Error>> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let out = execute_command(Command::new(program).args(&tokens), TIMEOUT)?;
    if out.exit_code != Some(0) {
        return Err(format!(
            "`{program} {args}` exited {:?}: {}",
            out.exit_code,
            out.stderr.trim()
        )
        .into());
    }
    Ok(out)
}

pub(crate) fn run_json(program: &str, args: &str) -> Result<Value, Box<dyn Error>> {
    Ok(serde_json::from_str(&run_words(program, args)?.stdout)?)
}

pub(crate) fn ptr_str<'a>(value: &'a Value, path: &str) -> Result<&'a str, Box<dyn Error>> {
    value
        .pointer(path)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing string at `{path}`").into())
}

pub(crate) fn ptr_u64(value: &Value, path: &str) -> Result<u64, Box<dyn Error>> {
    value
        .pointer(path)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("missing u64 at `{path}`").into())
}

pub(crate) fn ptr_array<'a>(
    value: &'a Value,
    path: &str,
) -> Result<&'a Vec<Value>, Box<dyn Error>> {
    value
        .pointer(path)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("missing array at `{path}`").into())
}

pub(crate) fn assert_invalid_flag_fails(program: &str, sub: &str) -> TestResult {
    let mut args: Vec<&str> = sub.split_whitespace().collect();
    args.push("--agent-supervisor-invalid-flag");
    let out = execute_command(Command::new(program).args(&args), TIMEOUT)?;
    assert_ne!(out.exit_code, Some(0), "`{program}` accepted invalid flag");
    Ok(())
}

pub(crate) fn assert_helps(program: &str, checks: &[(&str, &str)]) -> TestResult {
    for &(sub, tokens) in checks {
        let out = run_words(program, &format!("{sub} --help"))?;
        let help = format!("{}\n{}", out.stdout, out.stderr);
        for token in tokens.split_whitespace() {
            assert!(
                help.contains(token),
                "`{program} {sub}` missing `{token}`:\n{help}"
            );
        }
    }
    Ok(())
}

pub(crate) fn short_sha_prefix(sha: &CommitSha) -> Result<&str, Box<dyn Error>> {
    let short = sha.as_str().get(..12).ok_or("SHA shorter than 12 chars")?;
    assert!(CommitSha::parse(short).is_err());
    Ok(short)
}
