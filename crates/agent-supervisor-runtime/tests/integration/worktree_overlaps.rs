use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_domain::{AgentStatus, HerdrId, RepositoryId, TicketKey, Timestamp};
use agent_supervisor_process::herdr::ActiveWorktree;
use agent_supervisor_runtime::worktree_overlaps::{
    CoverageGapKind, OverlapSeverity, WorktreeOverlapConfig, WorktreeSummaryCache,
    inspect_worktrees,
};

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
        repo_root: None,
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
