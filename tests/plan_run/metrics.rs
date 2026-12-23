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
    for (minute, merged, expected) in [(0, false, 0), (2, true, 1), (4, true, 1)] {
        let restart = StateStore::new(&h.root, RunMode::Live);
        run_pass_with_planning(
            &restart,
            Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))?,
            &EmptyHerdr,
            &[&ReviewSource { merged }],
            &Quota,
            &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
            &h.policies,
        )?;
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["status", "--json", "--state-dir"])
            .arg(&h.root)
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
        &EmptyHerdr,
        &[&ReviewSource { merged: true }],
        &Quota,
        &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
        &unknown.policies,
    )?;
    let observations: Value =
        serde_json::from_slice(&fs::read(unknown.root.join("observations.json"))?)?;
    assert_eq!(observations.get("reviewed_then_merged"), Some(&json!([])));
    Ok(())
}

#[test]
fn task_census_includes_healthy_planned_work_once_across_restart() -> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let source = Source::new();
    for minute in 0..3 {
        let store = StateStore::new(&h.root, RunMode::Live);
        run_pass_with_planning(
            &store,
            Timestamp::parse(format!("2026-12-15T14:{minute:02}:00Z"))?,
            &EmptyHerdr,
            &[&source],
            &Quota,
            &agent_supervisor_runtime::run::DisabledWakeupDispatcher,
            &h.policies,
        )?;
        let state = store.load_state()?.ok_or("state")?;
        let metrics = state.planning().incidents.metrics();
        assert_eq!(metrics.occurrences, 0);
        let version = metrics
            .by_version
            .get(env!("CARGO_PKG_VERSION"))
            .ok_or("version")?;
        assert_eq!(version.tasks, 1);
        assert_eq!(version.incidents_per_100_tasks, Some(0.0));
    }
    Ok(())
}
