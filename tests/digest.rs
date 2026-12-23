#[path = "support/github.rs"]
mod github;
mod support;

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agent_supervisor_collect::github::{is_rate_limit_skipped, timestamp_from_unix_secs};
use agent_supervisor_domain::AdapterResult;

const COMPLETE_FIXTURE: &str = include_str!("fixtures/github_graphql_complete.json");
const PARTIAL_ERRORS_FIXTURE: &str = include_str!("fixtures/github_graphql_partial_errors.json");

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-{prefix}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_fake_gh(dir: &Path, script_body: &str) -> Result<PathBuf, Box<dyn Error>> {
    let gh_path = dir.join("gh");
    support::write_executable(&gh_path, &format!("#!/bin/sh\n{script_body}\n"))?;
    Ok(gh_path)
}

fn path_with_bin(bin_dir: &Path) -> String {
    format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

#[test]
fn cli_digest_json_and_summary_execute_one_gh_call_per_repo() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("digest-cli-ok")?;
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir)?;
    let fixture_path = tmp.path().join("response.json");
    let count_file = tmp.path().join("gh_calls.log");
    let args_file = tmp.path().join("gh_args.log");
    let stdin_file = tmp.path().join("gh_stdin.json");
    let path_env = path_with_bin(&bin_dir);

    fs::write(
        &fixture_path,
        github::response(COMPLETE_FIXTURE, "service")?.body,
    )?;
    let docs = tmp.path().join("docs.json");
    fs::write(&docs, github::response(COMPLETE_FIXTURE, "docs")?.body)?;
    write_fake_gh(
        &bin_dir,
        &format!(
            "echo call >> '{}'\nprintf '%s' \"$*\" > '{}'\ncat > '{}'\nprintf 'HTTP/2.0 200 OK\\nContent-Type: application/json\\r\\n\\r\\n'\nif grep -q docs '{}' ; then cat '{}'; else cat '{}'; fi\n",
            count_file.display(),
            args_file.display(),
            stdin_file.display(),
            stdin_file.display(),
            docs.display(),
            fixture_path.display()
        ),
    )?;

    let ok_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "digest",
            "--json",
            "--repo",
            "acme/service",
            "--repo",
            "acme/docs",
        ])
        .env("PATH", &path_env)
        .output()?;

    assert!(
        ok_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok_output.stderr)
    );
    assert!(ok_output.stderr.is_empty());
    let parsed: AdapterResult = serde_json::from_slice(&ok_output.stdout)?;
    assert_eq!(parsed.pull_requests().len(), 3);
    assert_eq!(parsed.tickets().len(), 3);
    assert_eq!(parsed.api_consumption().consumed(), 56);
    assert_eq!(parsed.api_consumption().remaining(), Some(4972));
    assert_eq!(fs::read_to_string(&count_file)?.lines().count(), 2);
    assert_eq!(
        fs::read_to_string(&args_file)?,
        "api graphql --include --input -"
    );
    let sent_payload: serde_json::Value = serde_json::from_str(&fs::read_to_string(&stdin_file)?)?;
    assert!(sent_payload.get("query").and_then(|v| v.as_str()).is_some());

    let human_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["digest", "--repo", "acme/service", "--repo", "acme/docs"])
        .env("PATH", &path_env)
        .output()?;
    assert!(human_output.status.success());
    assert!(human_output.stderr.is_empty());
    let summary = String::from_utf8(human_output.stdout)?;
    assert!(summary.contains("3 PR(s)"));
    assert!(summary.contains("cost=56"));
    assert!(summary.contains("remaining=4972/5000"));

    Ok(())
}

#[test]
fn cli_digest_json_handles_partial_http_200_when_gh_exits_1() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("digest-cli-partial")?;
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir)?;
    let fixture_path = tmp.path().join("response.json");
    let path_env = path_with_bin(&bin_dir);

    fs::write(
        &fixture_path,
        github::response(PARTIAL_ERRORS_FIXTURE, "service")?.body,
    )?;
    write_fake_gh(
        &bin_dir,
        &format!(
            "cat > /dev/null\nprintf 'HTTP/2.0 200 OK\\nContent-Type: application/json\\r\\n\\r\\n'\ncat '{}'\nprintf 'gh: Could not resolve\\n' >&2\nexit 1\n",
            fixture_path.display()
        ),
    )?;

    let partial_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["digest", "--json", "--repo", "acme/service"])
        .env("PATH", &path_env)
        .output()?;

    assert!(
        partial_output.status.success(),
        "HTTP 200 partial GraphQL response must succeed even when gh exits 1; stderr: {}",
        String::from_utf8_lossy(&partial_output.stderr)
    );
    assert!(partial_output.stderr.is_empty());
    let partial_parsed: AdapterResult = serde_json::from_slice(&partial_output.stdout)?;
    assert!(partial_parsed.is_partial());
    assert_eq!(partial_parsed.pull_requests().len(), 1);
    assert_eq!(partial_parsed.api_consumption().remaining(), Some(4944));

    Ok(())
}

#[test]
fn cli_digest_json_skips_low_rate_limit_and_rejects_http_and_previous_state_errors()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("digest-cli-guards")?;
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir)?;
    let path_env = path_with_bin(&bin_dir);

    let future_reset_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .checked_add(Duration::from_secs(3600))
        .ok_or("time overflow")?
        .as_secs();
    let future_reset = timestamp_from_unix_secs(future_reset_secs)?;
    let previous_low_file = tmp.path().join("previous_low.json");
    let low_state = serde_json::json!({
        "schema_version": 1,
        "adapter": "github",
        "collected_at": "2026-12-15T14:00:00Z",
        "api_consumption": {
            "unit": "points",
            "consumed": 28,
            "remaining": 500,
            "limit": 5000,
            "reset_at": future_reset.as_str()
        },
        "pull_requests": [],
        "tickets": [],
        "partial_errors": []
    });
    fs::write(&previous_low_file, serde_json::to_string(&low_state)?)?;
    let skip_marker = tmp.path().join("must_not_exist.marker");
    write_fake_gh(
        &bin_dir,
        &format!("touch '{}'\nexit 99\n", skip_marker.display()),
    )?;

    let skipped_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "digest",
            "--json",
            "--repo",
            "acme/service",
            "--previous-state",
        ])
        .arg(&previous_low_file)
        .env("PATH", &path_env)
        .output()?;

    assert!(
        skipped_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&skipped_output.stderr)
    );
    assert!(skipped_output.stderr.is_empty());
    assert!(
        !skip_marker.exists(),
        "gh must not be invoked when remaining rate limit is under 20%"
    );
    let skipped_parsed: AdapterResult = serde_json::from_slice(&skipped_output.stdout)?;
    assert!(is_rate_limit_skipped(&skipped_parsed));
    assert_eq!(skipped_parsed.api_consumption().consumed(), 0);
    assert_eq!(skipped_parsed.api_consumption().remaining(), Some(500));

    let bad_previous = tmp.path().join("bad_previous.json");
    fs::write(&bad_previous, "{not valid adapter result}")?;
    let bad_prev_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "digest",
            "--json",
            "--repo",
            "acme/service",
            "--previous-state",
        ])
        .arg(&bad_previous)
        .env("PATH", &path_env)
        .output()?;
    assert!(!bad_prev_output.status.success());
    assert!(bad_prev_output.stdout.is_empty());
    assert!(!skip_marker.exists());

    write_fake_gh(
        &bin_dir,
        "cat > /dev/null\nprintf 'HTTP/2.0 502 Bad Gateway\\r\\n\\r\\nBad Gateway'\nexit 1\n",
    )?;
    let error_output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["digest", "--json", "--repo", "acme/service"])
        .env("PATH", &path_env)
        .output()?;

    assert!(!error_output.status.success());
    assert!(error_output.stdout.is_empty());
    assert!(!error_output.stderr.is_empty());

    Ok(())
}
