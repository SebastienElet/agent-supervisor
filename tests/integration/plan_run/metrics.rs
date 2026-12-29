use super::*;

struct ReviewSource {
    merged: bool,
}
impl AdapterSource for ReviewSource {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }
    fn collect(
        &self,
        _previous: Option<&agent_supervisor_domain::ApiConsumption>,
        now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        let mut result =
            serde_json::to_value(Source::new().collect(None, now)?).map_err(|error| {
                RunError::InvalidJson {
                    message: error.to_string(),
                }
            })?;
        let prs = result
            .get_mut("pull_requests")
            .ok_or(RunError::InvalidConfig {
                reason: "pull request fixture",
            })?;
        *prs = json!([{
            "forge":"github", "repository":"acme-corp/service", "number":7, "title":"Expose metrics", "state": if self.merged { "merged" } else { "open" }, "is_draft":false,
            "head_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "author":"work-bot", "updated_at":"2026-12-15T13:00:00Z", "ci_runs":[], "comments":[], "threads":[], "tasks":[],
            "reviews":[{"id":"review-7", "author":"review-bot", "decision":"approved", "submitted_at":"2026-12-15T12:00:00Z"}]
        }]);
        serde_json::from_value(result).map_err(|error| RunError::InvalidJson {
            message: error.to_string(),
        })
    }
}

#[test]
fn review_then_merge_counts_once_across_restart_and_ignores_unknown_history()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let herdr = StaticHerdr::ok()?;
    let quota = StubCodexbar::codex_eligible();
    for (minute, merged, expected) in [(0, false, 0), (2, true, 1), (4, true, 1)] {
        let restart = StateStore::new(h.root.path(), RunMode::Live);
        run_pass_with_planning(
            &restart,
            Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))?,
            &herdr,
            &[&ReviewSource { merged }],
            &quota,
            &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
            &h.policies,
        )?;
        let output = crate::cli_support::bin_command()
            .args(["status", "--json", "--state-dir"])
            .arg(h.root.path())
            .env_clear()
            .output()?;
        assert!(output.status.success());
        let status: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(
            status.pointer("/metrics/reviewed_then_merged"),
            Some(&json!(expected))
        );
    }
    let unknown = Harness::new()?;
    run_pass_with_planning(
        &unknown.store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &herdr,
        &[&ReviewSource { merged: true }],
        &quota,
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
        &unknown.policies,
    )?;
    let observations: Value = unknown.store.load_observations()?.ok_or("observations")?;
    assert_eq!(observations.get("reviewed_then_merged"), Some(&json!([])));
    Ok(())
}
