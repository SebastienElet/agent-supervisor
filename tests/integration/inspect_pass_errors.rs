use std::{error::Error, path::Path};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_store::store::{MachineState, RunLockAcquisition, RunMode, StateStore};

use crate::{
    cli_support::{assert_success_utf8, bin_command},
    temp::TempDir,
};

fn write_pass_history(
    root: &Path,
    passes: &serde_json::Value,
    updated_at: &str,
) -> Result<(), Box<dyn Error>> {
    let store = StateStore::new(root, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("test lock busy".into());
    };
    lock.save_state(&MachineState::empty(
        RunMode::Live,
        Timestamp::parse(updated_at)?,
    ))?;
    let observations = serde_json::json!({
        "passes": passes,
        "state_updated_at": updated_at,
        "queue": [],
        "sources": {}
    });
    lock.save_observations(&observations)?;
    lock.release()?;
    Ok(())
}

fn run_inspect(root: &Path, args: &[&str], at: &str) -> Result<String, Box<dyn Error>> {
    let output = bin_command()
        .args(args)
        .args(["--state-dir", root.to_str().ok_or("root path")?, "--at", at])
        .env_clear()
        .output()?;
    assert_success_utf8(&output, &format!("{args:?}"))
}

#[test]
fn resolved_transient_pass_failures_leave_active_alerts_while_events_retain_counts()
-> Result<(), Box<dyn Error>> {
    let root = TempDir::new("inspect-pass-errors-resolved-transient")?;
    let passes = serde_json::json!([
        {
            "at": "2026-12-01T09:58:00Z",
            "outcome": "evaluated",
            "errors": ["github_adapter_failed"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:00:00Z",
            "outcome": "failed",
            "errors": ["session_snapshot_failed"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:02:00Z",
            "outcome": "evaluated",
            "errors": [],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        }
    ]);
    write_pass_history(root.path(), &passes, "2026-12-01T10:02:00Z")?;

    let digest = run_inspect(root.path(), &["status"], "2026-12-01T10:03:00Z")?;
    assert!(digest.contains("Alerts     none"), "{digest}");
    assert!(
        digest.contains("Work       No active work items or alerts."),
        "{digest}"
    );
    assert!(!digest.contains("Supervisor pass"), "{digest}");
    assert!(!digest.contains("session_snapshot_failed"), "{digest}");
    assert!(!digest.contains("github_adapter_failed"), "{digest}");
    assert!(
        digest.contains("Passes     3 recorded, 2 failed/errors"),
        "{digest}"
    );

    let attention = run_inspect(
        root.path(),
        &["top", "--snapshot", "--view", "attention"],
        "2026-12-01T10:03:00Z",
    )?;
    assert!(!attention.contains("Supervisor pass"), "{attention}");
    let header_line = attention.lines().next().unwrap_or_default();
    assert!(!header_line.contains("ERR"), "{header_line}");

    let all = run_inspect(
        root.path(),
        &["top", "--snapshot", "--view", "all"],
        "2026-12-01T10:03:00Z",
    )?;
    assert!(all.contains("RECENT (2)"), "{all}");
    assert!(all.contains("Supervisor pass"), "{all}");
    Ok(())
}

#[test]
fn ongoing_pass_failure_streak_shows_timestamp_age_and_error_reason_only_for_active_streak()
-> Result<(), Box<dyn Error>> {
    let root = TempDir::new("inspect-pass-errors-ongoing-streak")?;
    let passes = serde_json::json!([
        {
            "at": "2026-12-01T09:56:00Z",
            "outcome": "failed",
            "errors": ["old_resolved_error"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T09:58:00Z",
            "outcome": "evaluated",
            "errors": [],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:00:00Z",
            "outcome": "failed",
            "errors": ["network_timeout"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:02:00Z",
            "outcome": "failed",
            "errors": ["session_snapshot_failed"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        }
    ]);
    write_pass_history(root.path(), &passes, "2026-12-01T09:58:00Z")?;

    let digest = run_inspect(root.path(), &["status"], "2026-12-01T10:03:30Z")?;
    assert!(digest.contains("Alerts     2 error(s)"), "{digest}");
    assert!(!digest.contains("old_resolved_error"), "{digest}");
    assert!(!digest.contains("Pass-level information"), "{digest}");

    let latest_idx = digest
        .lines()
        .position(|line| line.contains("session_snapshot_failed"))
        .ok_or("missing latest failure row")?;
    let previous_idx = digest
        .lines()
        .position(|line| line.contains("network_timeout"))
        .ok_or("missing streak failure row")?;
    assert!(
        latest_idx < previous_idx,
        "expected newest first:\n{digest}"
    );

    let latest_row = digest.lines().nth(latest_idx).ok_or("latest row")?;
    assert!(latest_row.contains("ERROR"), "{latest_row}");
    assert!(latest_row.contains("2026-12-01T10:02:00Z"), "{latest_row}");
    assert!(latest_row.contains("1m"), "{latest_row}");

    let previous_row = digest.lines().nth(previous_idx).ok_or("previous row")?;
    assert!(previous_row.contains("ERROR"), "{previous_row}");
    assert!(
        previous_row.contains("2026-12-01T10:00:00Z"),
        "{previous_row}"
    );
    assert!(previous_row.contains("3m"), "{previous_row}");
    assert!(
        digest.contains("Passes     4 recorded, 3 failed/errors"),
        "{digest}"
    );
    Ok(())
}

#[test]
fn wakeup_failures_empty_error_code_and_clock_skew_format_cleanly() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new("inspect-pass-errors-edge-cases")?;
    let ongoing = serde_json::json!([
        {
            "at": "2026-12-01T10:00:00Z",
            "outcome": "failed",
            "errors": ["webhook_http_502"],
            "failed_wakeup": true,
            "webhook_rejected_status": 502,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:02:00Z",
            "outcome": "failed",
            "errors": ["wakeup_delivery_failed"],
            "failed_wakeup": true,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:05:00Z",
            "outcome": "failed",
            "errors": [],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        }
    ]);
    write_pass_history(root.path(), &ongoing, "2026-12-01T09:58:00Z")?;

    let digest = run_inspect(root.path(), &["status"], "2026-12-01T10:03:00Z")?;
    assert!(digest.contains("Alerts     3 error(s)"), "{digest}");
    assert!(
        digest.contains("2026-12-01T10:00:00Z · Grok Bot · HTTP 502"),
        "{digest}"
    );
    assert!(
        digest.contains("2026-12-01T10:02:00Z · Delivery uncertain (wakeup_delivery_failed)"),
        "{digest}"
    );
    let skewed_row = digest
        .lines()
        .find(|line| line.contains("2026-12-01T10:05:00Z · pass failed"))
        .ok_or("missing empty-errors skewed row")?;
    assert!(
        skewed_row.contains(" -       2026-12-01T10:05:00Z"),
        "{skewed_row}"
    );

    let resolved = serde_json::json!([
        {
            "at": "2026-12-01T10:00:00Z",
            "outcome": "failed",
            "errors": ["webhook_http_502"],
            "failed_wakeup": true,
            "webhook_rejected_status": 502,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:02:00Z",
            "outcome": "evaluated",
            "errors": [],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        }
    ]);
    write_pass_history(root.path(), &resolved, "2026-12-01T10:02:00Z")?;
    let resolved_digest = run_inspect(root.path(), &["status"], "2026-12-01T10:03:00Z")?;
    assert!(
        resolved_digest.contains("Alerts     none"),
        "{resolved_digest}"
    );
    assert!(!resolved_digest.contains("HTTP 502"), "{resolved_digest}");
    assert!(
        resolved_digest.contains("Passes     2 recorded, 1 failed/errors"),
        "{resolved_digest}"
    );
    Ok(())
}

struct SimulatedBitbucketTransport(serde_json::Map<String, serde_json::Value>);

impl agent_supervisor_collect::bitbucket::BktTransport for SimulatedBitbucketTransport {
    fn get(
        &self,
        path: &str,
    ) -> Result<String, agent_supervisor_collect::bitbucket::BitbucketError> {
        self.0
            .get(path)
            .map(std::string::ToString::to_string)
            .ok_or_else(|| {
                agent_supervisor_collect::bitbucket::BitbucketError::Transport(format!(
                    "missing fixture path: {path}"
                ))
            })
    }
}

fn simulated_70_pr_bitbucket_transport(repo: &str) -> SimulatedBitbucketTransport {
    let page1 = format!("/repositories/{repo}/pullrequests?state=OPEN&pagelen=50");
    let page2 = format!("{page1}&page=2");
    let mut responses = serde_json::Map::new();
    let mut first_page = Vec::with_capacity(50);
    let mut second_page = Vec::with_capacity(20);
    for id in 1..=70_u64 {
        let sha = format!("{id:040x}");
        let pr = serde_json::json!({
            "id": id,
            "title": format!("PR #{id}"),
            "state": "OPEN",
            "draft": false,
            "comment_count": 1,
            "task_count": 1,
            "source": { "commit": { "hash": sha } },
            "author": { "uuid": "{alice}" },
            "updated_on": "2026-12-16T11:00:00Z"
        });
        if id <= 50 {
            first_page.push(pr);
        } else {
            second_page.push(pr);
        }
        responses.insert(
            format!("/repositories/{repo}/commit/{sha}/statuses?pagelen=100"),
            serde_json::json!({ "values": [] }),
        );
        let uuid = format!("pipeline-{id}");
        responses.insert(
            format!("/repositories/{repo}/pipelines?target.commit.hash={sha}&pagelen=100"),
            serde_json::json!({
                "values": [{
                    "uuid": uuid,
                    "build_number": id,
                    "state": { "name": "COMPLETED", "result": { "name": "FAILED" } },
                    "target": { "commit": { "hash": sha } },
                    "created_on": "2026-12-16T11:00:00Z",
                    "completed_on": "2026-12-16T11:01:00Z"
                }]
            }),
        );
        responses.insert(
            format!("/repositories/{repo}/pipelines/{uuid}/steps?pagelen=100"),
            serde_json::json!({
                "values": [{
                    "uuid": format!("step-{id}"),
                    "name": "test",
                    "run_number": 1,
                    "state": { "name": "COMPLETED", "result": { "name": "FAILED" } },
                    "started_on": "2026-12-16T11:00:00Z",
                    "completed_on": "2026-12-16T11:01:00Z"
                }]
            }),
        );
        responses.insert(
            format!("/repositories/{repo}/pullrequests/{id}/comments?pagelen=100"),
            serde_json::json!({
                "values": [{
                    "id": id,
                    "user": { "uuid": "{bob}" },
                    "created_on": "2026-12-16T11:00:00Z",
                    "updated_on": "2026-12-16T11:00:00Z",
                    "deleted": false
                }]
            }),
        );
        responses.insert(
            format!("/repositories/{repo}/pullrequests/{id}/tasks?pagelen=100"),
            serde_json::json!({
                "values": [{
                    "id": id,
                    "state": "UNRESOLVED",
                    "content": { "raw": "fix" },
                    "updated_on": "2026-12-16T11:00:00Z"
                }]
            }),
        );
    }
    responses.insert(
        page1,
        serde_json::json!({
            "values": first_page,
            "next": format!("https://api.bitbucket.org/2.0{page2}")
        }),
    );
    responses.insert(
        page2,
        serde_json::json!({ "values": second_page, "next": null }),
    );
    SimulatedBitbucketTransport(responses)
}

fn collect_partial_pass_entries(repo: &str) -> Result<Vec<serde_json::Value>, Box<dyn Error>> {
    use agent_supervisor_collect::bitbucket::{
        BitbucketConfig, DEFAULT_MAX_REQUESTS_PER_PASS, digest_bitbucket,
    };
    use agent_supervisor_domain::RepositoryId;

    let config = BitbucketConfig::cloud_sources(vec![RepositoryId::parse(repo)?], false)?;
    let transport = simulated_70_pr_bitbucket_transport(repo);
    let mut previous = None;
    let mut pass_entries = Vec::new();
    for (at, expects_collect) in [
        ("2026-12-16T12:00:00Z", true),
        ("2026-12-16T12:05:00Z", false),
        ("2026-12-16T12:10:00Z", true),
    ] {
        let result = digest_bitbucket(
            &config,
            previous.as_ref(),
            Timestamp::parse(at)?,
            &transport,
        )?;
        let expected_consumed = if expects_collect {
            DEFAULT_MAX_REQUESTS_PER_PASS
        } else {
            0
        };
        assert_eq!(result.api_consumption().consumed(), expected_consumed);
        let errors: Vec<String> = result
            .partial_errors()
            .iter()
            .filter_map(|error| error.code().map(ToString::to_string))
            .collect();
        assert!(!errors.is_empty());
        assert!(
            errors
                .iter()
                .all(|code| agent_supervisor_domain::is_non_error_partial_code(code)),
            "unexpected non-deferred error codes: {errors:?}"
        );
        pass_entries.push(serde_json::json!({
            "at": at,
            "outcome": "evaluated",
            "errors": errors,
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        }));
        previous = Some(result);
    }
    Ok(pass_entries)
}

#[test]
fn budget_exhausted_bitbucket_passes_report_partial_not_failed_in_status()
-> Result<(), Box<dyn Error>> {
    let pass_entries = collect_partial_pass_entries("demo/repo")?;

    let root = TempDir::new("inspect-pass-errors-bitbucket-partial")?;
    let mut passes = vec![serde_json::json!({
        "at": "2026-12-16T11:55:00Z",
        "outcome": "failed",
        "errors": ["session_snapshot_failed"],
        "failed_wakeup": false,
        "counters": null,
        "deferred_by": null
    })];
    passes.extend(pass_entries.clone());
    write_pass_history(
        root.path(),
        &serde_json::Value::Array(passes),
        "2026-12-16T12:10:00Z",
    )?;
    let with_resolved_failure = run_inspect(root.path(), &["status"], "2026-12-16T12:11:00Z")?;
    assert!(
        with_resolved_failure.contains("Alerts     none"),
        "{with_resolved_failure}"
    );
    assert!(
        with_resolved_failure.contains("Activity   passes 4 (1 err, 3 partial)"),
        "{with_resolved_failure}"
    );
    assert!(
        with_resolved_failure.contains("Passes     4 recorded, 1 failed/errors, 3 partial"),
        "{with_resolved_failure}"
    );
    assert!(
        !with_resolved_failure.contains("ERROR"),
        "{with_resolved_failure}"
    );

    write_pass_history(
        root.path(),
        &serde_json::Value::Array(pass_entries),
        "2026-12-16T12:10:00Z",
    )?;
    let digest = run_inspect(root.path(), &["status"], "2026-12-16T12:11:00Z")?;
    assert!(digest.contains("Alerts     none"), "{digest}");
    assert!(
        digest.contains("Activity   passes 3 (0 err, 3 partial)"),
        "{digest}"
    );
    assert!(
        digest.contains("Passes     3 recorded, 3 partial"),
        "{digest}"
    );
    assert!(digest.contains("PART"), "{digest}");
    assert!(!digest.contains("ERROR"), "{digest}");
    assert!(!digest.contains("Supervisor pass ·"), "{digest}");

    let log = run_inspect(
        root.path(),
        &["top", "--snapshot", "--view", "log"],
        "2026-12-16T12:11:00Z",
    )?;
    assert!(log.contains("PARTIAL"), "{log}");
    assert!(!log.contains("errors:"), "{log}");
    Ok(())
}

#[test]
fn mixed_and_non_budget_errors_with_deferred_codes_still_count_as_failed()
-> Result<(), Box<dyn Error>> {
    let root = TempDir::new("inspect-pass-errors-mixed-deferred")?;
    let passes = serde_json::json!([
        {
            "at": "2026-12-01T10:00:00Z",
            "outcome": "evaluated",
            "errors": ["poll_interval"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:02:00Z",
            "outcome": "evaluated",
            "errors": ["bitbucket_discussion_partial", "bitbucket_steps_partial", "poll_interval"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:04:00Z",
            "outcome": "evaluated",
            "errors": ["bitbucket_steps_partial", "bitbucket_partial"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:06:00Z",
            "outcome": "evaluated",
            "errors": ["bitbucket_discussion_partial", "github_adapter_failed"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:08:00Z",
            "outcome": "failed",
            "errors": ["bitbucket_budget_exhausted"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:10:00Z",
            "outcome": "evaluated",
            "errors": ["bitbucket_steps_partial"],
            "failed_wakeup": true,
            "counters": null,
            "deferred_by": null
        }
    ]);
    write_pass_history(root.path(), &passes, "2026-12-01T10:10:00Z")?;

    let digest = run_inspect(root.path(), &["status"], "2026-12-01T10:11:00Z")?;
    assert!(
        digest.contains("Activity   passes 6 (4 err, 1 partial)"),
        "{digest}"
    );
    assert!(
        digest.contains("Passes     6 recorded, 4 failed/errors, 1 partial"),
        "{digest}"
    );
    assert!(digest.contains("Alerts     4 error(s)"), "{digest}");
    Ok(())
}

#[test]
fn pr_head_changed_passes_do_not_trigger_error_alerts_or_degraded_status()
-> Result<(), Box<dyn Error>> {
    let root = TempDir::new("inspect-pass-errors-pr-head-changed")?;
    let passes = serde_json::json!([
        {
            "at": "2026-12-01T10:00:00Z",
            "outcome": "evaluated",
            "errors": ["pr_head_changed"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        },
        {
            "at": "2026-12-01T10:02:00Z",
            "outcome": "evaluated",
            "errors": ["pr_head_changed"],
            "failed_wakeup": false,
            "counters": null,
            "deferred_by": null
        }
    ]);
    write_pass_history(root.path(), &passes, "2026-12-01T10:02:00Z")?;

    let digest = run_inspect(root.path(), &["status"], "2026-12-01T10:03:00Z")?;
    assert!(digest.contains("AGENT SUPERVISOR [LIVE]"), "{digest}");
    assert!(!digest.contains("DEGRADED"), "{digest}");
    assert!(digest.contains("Alerts     none"), "{digest}");
    assert!(digest.contains("Activity   passes 2 (0 err)"), "{digest}");
    assert!(digest.contains("Passes     2 recorded"), "{digest}");
    assert!(!digest.contains("failed/errors"), "{digest}");
    assert!(!digest.contains("ERROR"), "{digest}");
    Ok(())
}
