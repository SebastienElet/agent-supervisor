use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_planning::RepositoryPolicy;

use crate::{
    CONFIG_FILE_NAME, CapOverrides, ConfigDocument, ConfigWriteError, ContextDefinition,
    RepositoryConfig, ReviewYieldPolicy, WorkflowConfig, WorkflowForge, WriteConfigOutcome,
    render_config_toml, write_config_toml,
};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-config-write-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sample_doc(repo: &str, policy: RepositoryPolicy, user: Option<&str>) -> ConfigDocument {
    let mut repositories = BTreeMap::new();
    repositories.insert(
        repo.to_owned(),
        RepositoryConfig {
            forge: WorkflowForge::Github,
            collect: true,
            checkout: None,
            policy,
            user: user.map(str::to_owned),
            bot: None,
            exclude_destination_branches: Vec::new(),
            ci_fix_only_own_pull_requests: false,
            exclude_ci_check_keys: Vec::new(),
            review_yield: ReviewYieldPolicy::Disabled,
            workflows: None,
            caps: CapOverrides::default(),
            steps: BTreeMap::new(),
            bots: BTreeMap::new(),
            lifecycle_mode: crate::GithubLifecycleMode::Legacy,
            herdr_runtime: crate::HerdrRuntime::Tui,
        },
    );
    let mut contexts = BTreeMap::new();
    contexts.insert(
        "default".to_owned(),
        ContextDefinition {
            repositories,
            ..ContextDefinition::default()
        },
    );
    ConfigDocument {
        version: 1,
        contexts,
        ..ConfigDocument::default()
    }
}

#[test]
fn fresh_write_creates_secure_dir_and_round_trips_workflow_load() -> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("fresh")?;
    let config_dir = root.0.join("nested").join("config");
    let doc = sample_doc("acme/service", RepositoryPolicy::Observe, Some("alice"));

    let rendered = render_config_toml(&doc)?;
    assert!(rendered.contains("version = 1"));
    assert!(rendered.ends_with('\n'));

    let outcome = write_config_toml(&config_dir, &doc, false)?;
    let expected_path = config_dir.join(CONFIG_FILE_NAME);
    assert_eq!(outcome, WriteConfigOutcome::Written(expected_path.clone()));
    assert!(outcome.is_written());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let dir_mode = fs::metadata(&config_dir)?.permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = fs::metadata(&expected_path)?.permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o644);
    }

    let loaded = WorkflowConfig::load(&config_dir)?;
    assert_eq!(loaded.document().version, 1);
    assert_eq!(
        loaded.find_repository_context("acme/service"),
        Some(("default", WorkflowForge::Github))
    );
    Ok(())
}

#[test]
fn preserve_existing_when_overwrite_false_and_replace_when_true() -> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("overwrite")?;
    let config_dir = root.0.join("cfg");
    let initial = sample_doc("acme/one", RepositoryPolicy::Observe, None);
    let replacement = sample_doc("acme/two", RepositoryPolicy::Assigned, Some("alice"));

    let first = write_config_toml(&config_dir, &initial, false)?;
    assert!(first.is_written());
    let original_body = fs::read_to_string(first.path())?;

    let preserved = write_config_toml(&config_dir, &replacement, false)?;
    assert_eq!(
        preserved,
        WriteConfigOutcome::Preserved(config_dir.join(CONFIG_FILE_NAME))
    );
    assert!(!preserved.is_written());
    assert_eq!(fs::read_to_string(preserved.path())?, original_body);

    let overwritten = write_config_toml(&config_dir, &replacement, true)?;
    assert!(overwritten.is_written());
    let loaded = WorkflowConfig::load(&config_dir)?;
    assert_eq!(
        loaded.find_repository_context("acme/two"),
        Some(("default", WorkflowForge::Github))
    );
    assert_eq!(loaded.find_repository_context("acme/one"), None);
    Ok(())
}

#[test]
fn rejects_target_inside_git_worktree_including_nonexistent_subdir() -> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("git")?;
    fs::create_dir(root.0.join(".git"))?;
    let nested = root.0.join("deep").join("config");
    let doc = sample_doc("acme/service", RepositoryPolicy::Observe, None);

    let result = write_config_toml(&nested, &doc, false);
    assert!(matches!(
        result,
        Err(ConfigWriteError::UntrustedDirectory(_))
    ));
    assert!(!nested.exists());
    Ok(())
}

#[test]
fn rejects_invalid_config_without_clobbering_or_leaving_temp_files() -> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("invalid")?;
    let config_dir = root.0.join("cfg");
    let valid = sample_doc("acme/valid", RepositoryPolicy::Observe, None);
    write_config_toml(&config_dir, &valid, false)?;
    let original = fs::read_to_string(config_dir.join(CONFIG_FILE_NAME))?;

    let invalid = sample_doc("acme/invalid", RepositoryPolicy::Assigned, None);
    let result = write_config_toml(&config_dir, &invalid, true);
    assert!(matches!(result, Err(ConfigWriteError::Validation(_))));
    assert_eq!(
        fs::read_to_string(config_dir.join(CONFIG_FILE_NAME))?,
        original
    );

    let entries: Vec<String> = fs::read_dir(&config_dir)?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    assert_eq!(entries, vec![CONFIG_FILE_NAME.to_owned()]);
    Ok(())
}
