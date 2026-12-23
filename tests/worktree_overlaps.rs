use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption, ConsumptionUnit,
    ExternalId, HerdrId, NonEmptyText, RepositoryId, Ticket, TicketInput, TicketKey, TicketState,
    Timestamp, Tracker,
};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule, SchedulingMetadata};
use agent_supervisor_process::{
    command::CommandOutput,
    herdr::{ActiveWorktree, HerdrError, HerdrSnapshot, HerdrSource, parse_snapshot_str},
    route::{CodexbarRunner, GuardWindow, Provider, RunnerError},
};
use agent_supervisor_runtime::{
    run::{
        AdapterSource, DisabledWakeupDispatcher, RunError, RunPolicies, preview_pass,
        run_pass_with_planning,
        sources::{RunSources, SourceOverrides},
    },
    worktree_overlaps::{
        CoverageGapKind, OverlapSeverity, WORKTREE_OVERLAP_CACHE_FILE_NAME, WorktreeOverlapConfig,
        WorktreeSummaryCache, inspect_worktrees,
    },
};
use agent_supervisor_store::store::{RunMode, StatePaths, StateStore};
use serde_json::Value;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Result<Self, Box<dyn Error>> {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "supervisor-overlaps-{name}-{}-{id}",
            std::process::id()
        ));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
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

struct WorktreeHerdr {
    snapshot: HerdrSnapshot,
    worktrees: Vec<ActiveWorktree>,
}

impl HerdrSource for WorktreeHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.snapshot.clone())
    }

    fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        Ok((self.snapshot.clone(), self.worktrees.clone()))
    }
}

struct StubAdapter {
    result: AdapterResult,
}

impl AdapterSource for StubAdapter {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.result.clone())
    }
}

struct StubCodexbar;

impl CodexbarRunner for StubCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        let stdout = match provider {
            Provider::Codex => include_str!("fixtures/codexbar/codex_usage_ok.json"),
            Provider::Antigravity => include_str!("fixtures/codexbar/antigravity_usage_ok.json"),
            Provider::Cursor => include_str!("fixtures/codexbar/cursor_usage_ok.json"),
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }

    fn run_guard(
        &self,
        provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        let stdout = match provider {
            Provider::Codex => include_str!("fixtures/codexbar/codex_guard_ok.json"),
            Provider::Antigravity => include_str!("fixtures/codexbar/antigravity_guard_ok.json"),
            Provider::Cursor => include_str!("fixtures/codexbar/cursor_guard_session_ok.json"),
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed in {}: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn init_repo_with_lines(root: &Path, repo_remote: Option<&str>) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(root)?;
    git(root, &["init", "--quiet", "--initial-branch", "main"])?;
    if let Some(remote) = repo_remote {
        git(root, &["remote", "add", "origin", remote])?;
    }
    let lines: String = (1..=40).fold(String::new(), |mut acc, idx| {
        use std::fmt::Write as _;
        let _ = writeln!(acc, "line-{idx:02}");
        acc
    });
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join("src/lib.rs"), &lines)?;
    fs::write(root.join("src/alpha.rs"), "pub fn alpha() {}\n")?;
    fs::write(root.join("src/beta.rs"), "pub fn beta() {}\n")?;
    fs::write(root.join("src/legacy.rs"), &lines)?;
    fs::write(root.join("logo.bin"), [0_u8, 1, 2, 3, 255, 0, 10])?;
    git(root, &["add", "."])?;
    git(root, &["commit", "--quiet", "-m", "base"])?;
    Ok(())
}

fn add_worktree(repo: &Path, path: &Path, branch: &str) -> Result<(), Box<dyn Error>> {
    let path_str = path.to_str().ok_or("utf8 path")?;
    git(
        repo,
        &["worktree", "add", "-q", "-b", branch, path_str, "main"],
    )?;
    Ok(())
}

fn active_wt(
    id: &str,
    path: &Path,
    repo: Option<&str>,
    issue: Option<&str>,
) -> Result<ActiveWorktree, Box<dyn Error>> {
    Ok(ActiveWorktree {
        workspace_id: HerdrId::parse(id)?,
        checkout_path: path.to_path_buf(),
        agent_status: AgentStatus::Working,
        repository: repo.map(RepositoryId::parse).transpose()?,
        issue_key: issue.map(TicketKey::parse).transpose()?,
    })
}

fn replace_line(path: &Path, line_number: usize, replacement: &str) -> Result<(), Box<dyn Error>> {
    let content = fs::read_to_string(path)?;
    let mut lines: Vec<String> = content.lines().map(ToOwned::to_owned).collect();
    let slot = lines
        .get_mut(line_number.saturating_sub(1))
        .ok_or("line out of bounds")?;
    replacement.clone_into(slot);
    let mut updated = lines.join("\n");
    updated.push('\n');
    fs::write(path, updated)?;
    Ok(())
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn enabled_config() -> WorktreeOverlapConfig {
    WorktreeOverlapConfig {
        enabled: true,
        ..WorktreeOverlapConfig::default()
    }
}

fn stub_adapter_with_issue(now: &Timestamp) -> Result<StubAdapter, Box<dyn Error>> {
    Ok(StubAdapter {
        result: AdapterResult::new(AdapterResultInput {
            schema_version: 1,
            adapter: AdapterId::Github,
            collected_at: now.clone(),
            api_consumption: ApiConsumption::new(
                ConsumptionUnit::Points,
                0,
                Some(100),
                Some(100),
                None,
            )?,
            pull_requests: Vec::new(),
            tickets: vec![Ticket::new(TicketInput {
                scheduling: SchedulingMetadata {
                    author: Some("acme-user".to_owned()),
                    complete: true,
                    ..SchedulingMetadata::default()
                },
                tracker: Tracker::GithubIssues,
                id: ExternalId::parse("99")?,
                key: TicketKey::parse("acme-corp/service#99")?,
                title: NonEmptyText::parse("Unrelated open issue")?,
                state: TicketState::parse("open")?,
                updated_at: now.clone(),
                coordinator: None,
                has_open_pull_request: false,
                comments: Vec::new(),
            })?],
            partial_errors: Vec::new(),
        })?,
    })
}

fn git_state_snapshot(dir: &Path) -> Result<(String, String), Box<dyn Error>> {
    Ok((
        git(dir, &["rev-parse", "HEAD"])?,
        git(dir, &["status", "--porcelain=v1"])?,
    ))
}

fn prepare_overlapping_pair(tmp: &TempDir) -> Result<(PathBuf, PathBuf), Box<dyn Error>> {
    let repo = tmp.path().join("repo");
    init_repo_with_lines(&repo, Some("https://github.com/acme-corp/service.git"))?;
    let left_wt = tmp.path().join("wt-a");
    let right_wt = tmp.path().join("wt-b");
    add_worktree(&repo, &left_wt, "issue-1-a")?;
    add_worktree(&repo, &right_wt, "issue-2-b")?;
    replace_line(&left_wt.join("src/lib.rs"), 10, "TOP_SECRET_PATCH_A")?;
    replace_line(&right_wt.join("src/lib.rs"), 10, "TOP_SECRET_PATCH_B")?;
    fs::write(left_wt.join("logo.bin"), [0_u8, 5, 5, 0])?;
    fs::write(right_wt.join("logo.bin"), [0_u8, 6, 6, 0])?;
    fs::write(left_wt.join("untracked.txt"), "PRIVATE_UNTRACKED_A\n")?;
    fs::write(right_wt.join("untracked.txt"), "PRIVATE_UNTRACKED_B\n")?;
    Ok((left_wt, right_wt))
}

fn load_optin_policies(tmp: &TempDir) -> Result<RunPolicies, Box<dyn Error>> {
    let optin_cfg_path = tmp.path().join("optin-sources.json");
    fs::write(
        &optin_cfg_path,
        r#"{
            "github_repos": ["acme-corp/service"],
            "planning": { "repositories": { "acme-corp/service": { "policy": "observe" } } },
            "worktree_overlaps": { "enabled": true, "base_refs": ["main"], "proximity_lines": 3 }
        }"#,
    )?;
    let optin_sources = RunSources::load(&SourceOverrides {
        config: Some(optin_cfg_path),
        ..SourceOverrides::default()
    })?;
    assert_eq!(
        optin_sources
            .planning
            .repositories
            .get(&RepositoryId::parse("acme-corp/service")?)
            .map(|rule| rule.policy),
        Some(RepositoryPolicy::Observe)
    );
    Ok(RunPolicies {
        planning: optin_sources.planning,
        worktree_overlaps: optin_sources.worktree_overlaps,
        ..RunPolicies::default()
    })
}

fn assert_status_and_top_advisories(
    state_dir: &Path,
    leaked_path: &Path,
) -> Result<(), Box<dyn Error>> {
    let status_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--json", "--state-dir"])
        .arg(state_dir)
        .env_clear()
        .output()?;
    assert!(
        status_out.status.success(),
        "{}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_text = String::from_utf8(status_out.stdout)?;
    let path_str = leaked_path.to_str().ok_or("utf8 path")?;
    for forbidden in ["TOP_SECRET_PATCH_A", "PRIVATE_UNTRACKED_A", path_str] {
        assert!(!status_text.contains(forbidden));
    }
    let status_json: Value = serde_json::from_str(&status_text)?;
    assert_eq!(
        status_json
            .pointer("/worktree_overlaps/advisories")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(
        status_json.pointer("/worktree_overlaps/complete_coverage"),
        Some(&Value::Bool(false))
    );

    let top_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["top", "--snapshot", "--view", "attention", "--state-dir"])
        .arg(state_dir)
        .env_clear()
        .output()?;
    assert!(
        top_out.status.success(),
        "{}",
        String::from_utf8_lossy(&top_out.stderr)
    );
    let frame = String::from_utf8(top_out.stdout)?;
    assert_eq!(
        frame
            .matches("Worktree overlap · overlapping hunks")
            .count(),
        1,
        "expected exactly one pair advisory row in top:\n{frame}"
    );
    assert!(frame.contains("Worktree overlap · incomplete coverage"));
    assert!(frame.contains("Advisory only · no automatic hold"));
    for forbidden in ["TOP_SECRET_PATCH_A", "PRIVATE_UNTRACKED_A", path_str] {
        assert!(!frame.contains(forbidden));
    }
    let cache_text = fs::read_to_string(state_dir.join(WORKTREE_OVERLAP_CACHE_FILE_NAME))?;
    for forbidden in ["TOP_SECRET_PATCH_A", "PRIVATE_UNTRACKED_A", path_str] {
        assert!(!cache_text.contains(forbidden));
    }
    Ok(())
}

#[test]
fn disjoint_files_and_far_apart_hunks_are_distinguished_from_nearby_and_overlapping_hunks()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("hunk-classes")?;
    let repo = tmp.path().join("repo");
    init_repo_with_lines(&repo, Some("https://github.com/acme-corp/service.git"))?;

    let wt_a = tmp.path().join("wt-a");
    let wt_b = tmp.path().join("wt-b");
    let wt_c = tmp.path().join("wt-c");
    add_worktree(&repo, &wt_a, "issue-1-a")?;
    add_worktree(&repo, &wt_b, "issue-2-b")?;
    add_worktree(&repo, &wt_c, "issue-3-c")?;

    fs::write(wt_a.join("src/alpha.rs"), "pub fn alpha() { /* a */ }\n")?;
    fs::write(wt_b.join("src/beta.rs"), "pub fn beta() { /* b */ }\n")?;

    let mut cache = WorktreeSummaryCache::default();
    let worktrees = vec![
        active_wt(
            "w1",
            &wt_a,
            Some("acme-corp/service"),
            Some("acme-corp/service#1"),
        )?,
        active_wt(
            "w2",
            &wt_b,
            Some("acme-corp/service"),
            Some("acme-corp/service#2"),
        )?,
    ];
    let report = inspect_worktrees(
        &worktrees,
        &enabled_config(),
        &mut cache,
        &ts("2026-12-23T10:00:00Z")?,
        Duration::from_secs(10),
    );
    assert!(report.complete_coverage);
    assert!(report.advisories.is_empty());

    replace_line(&wt_a.join("src/lib.rs"), 3, "SECRET_TOKEN_ALPHA_3")?;
    replace_line(&wt_b.join("src/lib.rs"), 35, "SECRET_TOKEN_BETA_35")?;
    let report = inspect_worktrees(
        &worktrees,
        &enabled_config(),
        &mut cache,
        &ts("2026-12-23T10:01:00Z")?,
        Duration::from_secs(10),
    );
    assert!(report.complete_coverage);
    assert_eq!(report.advisories.len(), 1);
    let advisory = report.advisories.first().ok_or("advisory")?;
    assert_eq!(advisory.severity, OverlapSeverity::SharedPaths);
    assert_eq!(advisory.shared_only_paths, 1);
    assert_eq!(advisory.nearby_hunk_paths, 0);
    assert_eq!(advisory.overlapping_hunk_paths, 0);
    let serialized = serde_json::to_string(&report)?;
    assert!(!serialized.contains("SECRET_TOKEN_ALPHA_3"));
    assert!(!serialized.contains("SECRET_TOKEN_BETA_35"));

    replace_line(&wt_c.join("src/lib.rs"), 5, "nearby-edit")?;
    let pair_ac = vec![
        active_wt(
            "w1",
            &wt_a,
            Some("acme-corp/service"),
            Some("acme-corp/service#1"),
        )?,
        active_wt(
            "w3",
            &wt_c,
            Some("acme-corp/service"),
            Some("acme-corp/service#3"),
        )?,
    ];
    let report = inspect_worktrees(
        &pair_ac,
        &enabled_config(),
        &mut cache,
        &ts("2026-12-23T10:02:00Z")?,
        Duration::from_secs(10),
    );
    assert_eq!(report.advisories.len(), 1);
    let advisory = report.advisories.first().ok_or("advisory")?;
    assert_eq!(advisory.severity, OverlapSeverity::NearbyHunks);
    assert_eq!(advisory.nearby_hunk_paths, 1);
    assert_eq!(advisory.overlapping_hunk_paths, 0);

    replace_line(&wt_c.join("src/lib.rs"), 3, "overlapping-edit")?;
    let report = inspect_worktrees(
        &pair_ac,
        &enabled_config(),
        &mut cache,
        &ts("2026-12-23T10:03:00Z")?,
        Duration::from_secs(10),
    );
    assert_eq!(report.advisories.len(), 1);
    let advisory = report.advisories.first().ok_or("advisory")?;
    assert_eq!(advisory.severity, OverlapSeverity::OverlappingHunks);
    assert_eq!(advisory.overlapping_hunk_paths, 1);
    Ok(())
}

#[test]
fn committed_staged_unstaged_untracked_renames_and_binaries_are_detected()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("all-kinds")?;
    let repo = tmp.path().join("repo");
    init_repo_with_lines(&repo, Some("https://github.com/acme-corp/service.git"))?;

    let wt_a = tmp.path().join("wt-a");
    let wt_b = tmp.path().join("wt-b");
    add_worktree(&repo, &wt_a, "feat-a")?;
    add_worktree(&repo, &wt_b, "feat-b")?;

    replace_line(&wt_a.join("src/lib.rs"), 10, "committed-a")?;
    git(&wt_a, &["add", "src/lib.rs"])?;
    git(&wt_a, &["commit", "--quiet", "-m", "edit lib"])?;

    replace_line(&wt_b.join("src/lib.rs"), 10, "staged-b")?;
    git(&wt_b, &["add", "src/lib.rs"])?;

    git(&wt_a, &["mv", "src/legacy.rs", "src/modern.rs"])?;
    replace_line(&wt_b.join("src/legacy.rs"), 15, "unstaged-b-on-legacy")?;

    fs::write(wt_a.join("logo.bin"), [0_u8, 9, 9, 9, 0, 1])?;
    fs::write(wt_b.join("logo.bin"), [0_u8, 8, 8, 8, 0, 2])?;
    git(&wt_b, &["add", "logo.bin"])?;

    fs::write(wt_a.join("notes.txt"), "untracked-secret-a\n")?;
    fs::write(wt_b.join("notes.txt"), "untracked-secret-b\n")?;
    fs::write(wt_a.join("only_a.txt"), "a\n")?;
    fs::write(wt_b.join("only_b.txt"), "b\n")?;

    let worktrees = vec![
        active_wt("w1", &wt_a, Some("acme-corp/service"), None)?,
        active_wt("w2", &wt_b, Some("acme-corp/service"), None)?,
    ];
    let mut cache = WorktreeSummaryCache::default();
    let report = inspect_worktrees(
        &worktrees,
        &enabled_config(),
        &mut cache,
        &ts("2026-12-23T10:10:00Z")?,
        Duration::from_secs(10),
    );
    assert!(report.complete_coverage);
    assert_eq!(report.advisories.len(), 1);
    let advisory = report.advisories.first().ok_or("advisory")?;
    assert_eq!(advisory.severity, OverlapSeverity::OverlappingHunks);
    assert_eq!(advisory.paths.len(), 4);

    let lib = advisory
        .paths
        .iter()
        .find(|p| p.path == "src/lib.rs")
        .ok_or("lib")?;
    assert_eq!(lib.severity, OverlapSeverity::OverlappingHunks);
    assert!(!lib.binary && !lib.untracked && !lib.renamed);

    let legacy = advisory
        .paths
        .iter()
        .find(|p| p.path == "src/legacy.rs")
        .ok_or("legacy")?;
    assert!(legacy.renamed);
    assert_eq!(legacy.other_path.as_deref(), Some("src/modern.rs"));

    let binary = advisory
        .paths
        .iter()
        .find(|p| p.path == "logo.bin")
        .ok_or("logo")?;
    assert!(binary.binary);
    assert_eq!(binary.severity, OverlapSeverity::SharedPaths);
    assert!(binary.overlapping_ranges.is_empty());

    let untracked = advisory
        .paths
        .iter()
        .find(|p| p.path == "notes.txt")
        .ok_or("notes")?;
    assert!(untracked.untracked);
    assert_eq!(untracked.severity, OverlapSeverity::SharedPaths);

    let serialized = serde_json::to_string(&report)?;
    assert!(!serialized.contains("untracked-secret-a"));
    assert!(!serialized.contains("committed-a"));
    Ok(())
}

#[test]
fn missing_base_and_unreadable_worktrees_show_incomplete_coverage_and_different_repos_never_collide()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("coverage-and-isolation")?;
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    init_repo_with_lines(&repo_a, Some("https://github.com/acme-corp/service.git"))?;
    init_repo_with_lines(&repo_b, Some("https://github.com/acme-corp/service.git"))?;

    let wt_a = tmp.path().join("wt-a");
    let wt_b = tmp.path().join("wt-b");
    add_worktree(&repo_a, &wt_a, "feat-a")?;
    add_worktree(&repo_b, &wt_b, "feat-b")?;

    replace_line(&wt_a.join("src/lib.rs"), 10, "repo-a-edit")?;
    replace_line(&wt_b.join("src/lib.rs"), 10, "repo-b-edit")?;

    let repo_no_base = tmp.path().join("repo-no-base");
    fs::create_dir_all(&repo_no_base)?;
    git(
        &repo_no_base,
        &["init", "--quiet", "--initial-branch", "develop"],
    )?;
    fs::write(repo_no_base.join("a.txt"), "hello\n")?;
    git(&repo_no_base, &["add", "a.txt"])?;
    git(&repo_no_base, &["commit", "--quiet", "-m", "init"])?;

    let missing_dir = tmp.path().join("does-not-exist");

    let worktrees = vec![
        active_wt("w1", &wt_a, Some("acme-corp/service"), None)?,
        active_wt("w2", &wt_b, Some("acme-corp/service"), None)?,
        active_wt("w3", &repo_no_base, None, None)?,
        active_wt("w4", &missing_dir, None, None)?,
    ];
    let mut cache = WorktreeSummaryCache::default();
    let report = inspect_worktrees(
        &worktrees,
        &enabled_config(),
        &mut cache,
        &ts("2026-12-23T10:20:00Z")?,
        Duration::from_secs(10),
    );
    assert!(report.advisories.is_empty());
    assert!(!report.complete_coverage);
    assert!(
        report
            .coverage_gaps
            .iter()
            .any(|gap| gap.workspace_id == "w3" && gap.kind == CoverageGapKind::MissingBase)
    );
    assert!(
        report
            .coverage_gaps
            .iter()
            .any(|gap| gap.workspace_id == "w4" && gap.kind == CoverageGapKind::UnreadableWorktree)
    );
    Ok(())
}

#[test]
fn cache_reuses_bounded_summaries_and_refreshes_after_upstream_merge() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("cache-refresh")?;
    let repo = tmp.path().join("repo");
    init_repo_with_lines(&repo, Some("https://github.com/acme-corp/service.git"))?;

    let wt_a = tmp.path().join("wt-a");
    let wt_b = tmp.path().join("wt-b");
    add_worktree(&repo, &wt_a, "feat-a")?;
    add_worktree(&repo, &wt_b, "feat-b")?;

    replace_line(&wt_a.join("src/lib.rs"), 10, "feat-a-line-10")?;
    git(&wt_a, &["add", "src/lib.rs"])?;
    git(&wt_a, &["commit", "--quiet", "-m", "feat a"])?;

    replace_line(&wt_b.join("src/lib.rs"), 10, "feat-b-line-10")?;
    git(&wt_b, &["add", "src/lib.rs"])?;
    git(&wt_b, &["commit", "--quiet", "-m", "feat b"])?;

    let worktrees = vec![
        active_wt("w1", &wt_a, Some("acme-corp/service"), None)?,
        active_wt("w2", &wt_b, Some("acme-corp/service"), None)?,
    ];
    let mut cache = WorktreeSummaryCache::default();
    let cfg = WorktreeOverlapConfig {
        enabled: true,
        max_cached_worktrees: 2,
        ..WorktreeOverlapConfig::default()
    };

    let first = inspect_worktrees(
        &worktrees,
        &cfg,
        &mut cache,
        &ts("2026-12-23T10:30:00Z")?,
        Duration::from_secs(10),
    );
    assert_eq!(first.refreshed_summaries, 2);
    assert_eq!(first.cached_summaries, 0);
    assert_eq!(first.advisories.len(), 1);
    assert_eq!(cache.entries_len(), 2);

    let second = inspect_worktrees(
        &worktrees,
        &cfg,
        &mut cache,
        &ts("2026-12-23T10:31:00Z")?,
        Duration::from_secs(10),
    );
    assert_eq!(second.refreshed_summaries, 0);
    assert_eq!(second.cached_summaries, 2);
    assert_eq!(second.advisories, first.advisories);

    git(
        &repo,
        &[
            "merge",
            "--quiet",
            "--no-ff",
            "feat-a",
            "-m",
            "merge feat-a",
        ],
    )?;

    let third = inspect_worktrees(
        &worktrees,
        &cfg,
        &mut cache,
        &ts("2026-12-23T10:32:00Z")?,
        Duration::from_secs(10),
    );
    assert_eq!(third.refreshed_summaries, 2);
    assert_eq!(third.cached_summaries, 0);
    assert!(third.advisories.is_empty());

    let small_cfg = WorktreeOverlapConfig {
        enabled: true,
        max_cached_worktrees: 1,
        ..WorktreeOverlapConfig::default()
    };
    let _ = inspect_worktrees(
        &worktrees,
        &small_cfg,
        &mut cache,
        &ts("2026-12-23T10:33:00Z")?,
        Duration::from_secs(10),
    );
    assert_eq!(cache.entries_len(), 1);
    Ok(())
}

#[test]
fn top_and_status_show_one_advisory_per_pair_without_mutating_git_or_holding_plan()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("end-to-end-top")?;
    let (left_wt, right_wt) = prepare_overlapping_pair(&tmp)?;
    let left_before = git_state_snapshot(&left_wt)?;
    let right_before = git_state_snapshot(&right_wt)?;

    let herdr = WorktreeHerdr {
        snapshot: parse_snapshot_str(include_str!("fixtures/herdr/snapshot_no_agents.json"))?,
        worktrees: vec![
            active_wt(
                "w1",
                &left_wt,
                Some("acme-corp/service"),
                Some("acme-corp/service#1"),
            )?,
            active_wt(
                "w2",
                &right_wt,
                Some("acme-corp/service"),
                Some("acme-corp/service#2"),
            )?,
            active_wt(
                "w3",
                &tmp.path().join("unreadable-wt"),
                Some("acme-corp/service"),
                None,
            )?,
        ],
    };
    let now = ts("2026-12-23T11:00:00Z")?;
    let adapter = stub_adapter_with_issue(&now)?;

    let legacy_state = tmp.path().join("legacy-state");
    let legacy_report = run_pass_with_planning(
        &StateStore::new(&legacy_state, RunMode::Live),
        now.clone(),
        &herdr,
        &[&adapter],
        &StubCodexbar,
        &DisabledWakeupDispatcher,
        &RunPolicies::default(),
    )?;
    assert!(legacy_report.worktree_overlaps.is_none());
    assert!(!legacy_state.join(WORKTREE_OVERLAP_CACHE_FILE_NAME).exists());

    let mut policies = load_optin_policies(&tmp)?;
    let preview_state = tmp.path().join("preview-state");
    let preview_report = preview_pass(
        &StateStore::new(&preview_state, RunMode::Live),
        now.clone(),
        &herdr,
        &[&adapter],
        &StubCodexbar,
        &policies,
    )?;
    assert!(!preview_state.exists());
    let preview_overlaps = preview_report
        .worktree_overlaps
        .as_ref()
        .ok_or("preview overlaps")?;
    assert_eq!(preview_overlaps.advisories.len(), 1);
    assert!(!preview_overlaps.complete_coverage);

    policies.planning.repositories.insert(
        RepositoryId::parse("acme-corp/service")?,
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("acme-user".to_owned()),
            active_cap: None,
        },
    );
    let state_dir = tmp.path().join("state");
    let report = run_pass_with_planning(
        &StateStore::new(&state_dir, RunMode::Live),
        now,
        &herdr,
        &[&adapter],
        &StubCodexbar,
        &DisabledWakeupDispatcher,
        &policies,
    )?;
    let overlaps = report.worktree_overlaps.as_ref().ok_or("report overlaps")?;
    assert_eq!(overlaps.advisories.len(), 1);
    assert!(!overlaps.complete_coverage);
    let item99 = report
        .plan
        .as_ref()
        .ok_or("plan")?
        .items
        .iter()
        .find(|item| item.candidate.work_id == "acme-corp/service#99")
        .ok_or("issue 99")?;
    assert_eq!(item99.reason, agent_supervisor_planning::Reason::Selected);
    assert_eq!(git_state_snapshot(&left_wt)?, left_before);
    assert_eq!(git_state_snapshot(&right_wt)?, right_before);
    assert_status_and_top_advisories(&state_dir, &left_wt)
}

#[test]
fn insertions_rename_hunks_staged_masking_three_way_pairs_and_truncation_are_handled()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("hunk-edge-cases")?;
    let repo = tmp.path().join("repo");
    init_repo_with_lines(&repo, Some("https://github.com/acme-corp/service.git"))?;

    let wt_a = tmp.path().join("wt-a");
    let wt_b = tmp.path().join("wt-b");
    let wt_c = tmp.path().join("wt-c");
    add_worktree(&repo, &wt_a, "feat-a")?;
    add_worktree(&repo, &wt_b, "feat-b")?;
    add_worktree(&repo, &wt_c, "feat-c")?;

    let insert_after_20 = |path: &Path, inserted: &str| -> Result<(), Box<dyn Error>> {
        let content = fs::read_to_string(path)?;
        let mut lines: Vec<String> = content.lines().map(ToOwned::to_owned).collect();
        lines.insert(20, inserted.to_owned());
        let mut updated = lines.join("\n");
        updated.push('\n');
        fs::write(path, updated)?;
        Ok(())
    };
    insert_after_20(&wt_a.join("src/lib.rs"), "inserted-by-a")?;
    insert_after_20(&wt_b.join("src/lib.rs"), "inserted-by-b")?;

    git(&wt_a, &["mv", "src/legacy.rs", "src/renamed_legacy.rs"])?;
    replace_line(&wt_a.join("src/renamed_legacy.rs"), 10, "renamed-line-10")?;

    let base_legacy = fs::read_to_string(wt_b.join("src/legacy.rs"))?;
    replace_line(&wt_b.join("src/legacy.rs"), 10, "staged-line-10")?;
    git(&wt_b, &["add", "src/legacy.rs"])?;
    fs::write(wt_b.join("src/legacy.rs"), base_legacy)?;

    fs::write(wt_b.join("src/beta.rs"), "pub fn beta() { /* b */ }\n")?;
    fs::write(wt_c.join("src/beta.rs"), "pub fn beta() { /* c */ }\n")?;

    let worktrees = vec![
        active_wt("w1", &wt_a, Some("acme-corp/service"), None)?,
        active_wt("w2", &wt_b, Some("acme-corp/service"), None)?,
        active_wt("w3", &wt_c, Some("acme-corp/service"), None)?,
    ];
    let mut cache = WorktreeSummaryCache::default();
    let report = inspect_worktrees(
        &worktrees,
        &enabled_config(),
        &mut cache,
        &ts("2026-12-23T12:00:00Z")?,
        Duration::from_secs(10),
    );
    assert!(report.complete_coverage);
    assert_eq!(report.advisories.len(), 2);
    let pair_12 = report
        .advisories
        .iter()
        .find(|adv| adv.left.workspace_id == "w1" && adv.right.workspace_id == "w2")
        .ok_or("pair w1-w2")?;
    assert_eq!(
        pair_12
            .paths
            .iter()
            .find(|p| p.path == "src/lib.rs")
            .ok_or("lib")?
            .severity,
        OverlapSeverity::OverlappingHunks
    );
    let legacy = pair_12
        .paths
        .iter()
        .find(|p| p.path == "src/legacy.rs")
        .ok_or("legacy")?;
    assert!(legacy.renamed);
    assert_eq!(legacy.severity, OverlapSeverity::OverlappingHunks);

    fs::write(wt_c.join("src/beta.rs"), "pub fn beta() { /* X */ }\n")?;
    let refreshed = inspect_worktrees(
        &worktrees,
        &enabled_config(),
        &mut cache,
        &ts("2026-12-23T12:00:01Z")?,
        Duration::from_secs(10),
    );
    assert_eq!(refreshed.cached_summaries, 2);
    assert_eq!(refreshed.refreshed_summaries, 1);

    let truncated_cfg = WorktreeOverlapConfig {
        enabled: true,
        max_paths_per_worktree: 1,
        ..WorktreeOverlapConfig::default()
    };
    let truncated = inspect_worktrees(
        &worktrees,
        &truncated_cfg,
        &mut cache,
        &ts("2026-12-23T12:01:00Z")?,
        Duration::from_secs(10),
    );
    assert!(!truncated.complete_coverage);
    assert!(
        truncated
            .coverage_gaps
            .iter()
            .any(|gap| gap.kind == CoverageGapKind::SummaryTruncated)
    );
    Ok(())
}

#[test]
fn config_validation_corrupt_cache_recovery_and_workflow_validate_compatibility()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("config-and-cache")?;
    for (name, body) in [
        (
            "empty-refs",
            r#"{"github_repos":["a/b"],"worktree_overlaps":{"enabled":true,"base_refs":[]}}"#,
        ),
        (
            "flag-ref",
            r#"{"github_repos":["a/b"],"worktree_overlaps":{"enabled":true,"base_refs":["--exec"]}}"#,
        ),
        (
            "zero-bound",
            r#"{"github_repos":["a/b"],"worktree_overlaps":{"enabled":true,"max_cached_worktrees":0}}"#,
        ),
        (
            "unknown-field",
            r#"{"github_repos":["a/b"],"worktree_overlaps":{"enabled":true,"bogus":1}}"#,
        ),
    ] {
        let path = tmp.path().join(format!("{name}.json"));
        fs::write(&path, body)?;
        let loaded = RunSources::load(&SourceOverrides {
            config: Some(path),
            ..SourceOverrides::default()
        });
        assert!(loaded.is_err(), "{name} should fail validation");
    }

    let state_paths = StatePaths::new(tmp.path().join("corrupt-cache"), RunMode::Live);
    fs::create_dir_all(state_paths.state_dir())?;
    fs::write(
        state_paths
            .state_dir()
            .join(WORKTREE_OVERLAP_CACHE_FILE_NAME),
        b"{not-valid-json",
    )?;
    assert_eq!(WorktreeSummaryCache::load(&state_paths).entries_len(), 0);

    let cfg_dir = tmp.path().join("trusted-cfg");
    fs::create_dir_all(cfg_dir.join("prompts"))?;
    fs::write(cfg_dir.join("prompts/start.md"), "Implement {{repo}}.\n")?;
    fs::write(
        cfg_dir.join("sources.json"),
        r#"{
            "contexts": {
                "personal": {
                    "github": { "repos": ["acme-corp/service"], "bots": [] }
                }
            },
            "worktree_overlaps": { "enabled": true }
        }"#,
    )?;
    fs::write(
        cfg_dir.join("workflows.toml"),
        "version = 1\n[workflows.ticket.steps.start]\non = [\"ticket_ready\"]\npriority = 10\naction = \"agent\"\nprompt = \"prompts/start.md\"\nvariables = [\"repo\"]\n",
    )?;
    let validate_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["validate", "--config-dir"])
        .arg(&cfg_dir)
        .env_clear()
        .output()?;
    assert!(
        validate_out.status.success(),
        "{}",
        String::from_utf8_lossy(&validate_out.stderr)
    );
    Ok(())
}
