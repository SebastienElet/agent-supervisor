use std::{
    error::Error,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_config::{CONFIG_FILE_NAME, WorkflowConfig, write_config_toml};

use super::{
    DetectedCheckout, DetectedEnvironment, LAUNCHD_PLIST_FILE, RepositoryPolicy,
    SYSTEMD_ACTIVATION_COMMAND, SYSTEMD_SERVICE_FILE, SYSTEMD_TIMER_FILE, ServiceTarget,
    SetupActionKind, SetupActionStatus, SetupDefaults, SetupRequest, WorkflowForge,
    apply_service_plan, build_config_document, compose_service_path, escape_xml,
    execute_setup_with_defaults, render_service_plan,
};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-setup-{label}-{}-{seq}",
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

fn base_request(root: &TempRoot) -> SetupRequest {
    SetupRequest::new(root.0.join("config"), root.0.join("state"))
}

fn base_detected() -> DetectedEnvironment {
    DetectedEnvironment {
        binary_path: PathBuf::from("/opt/homebrew/bin/agent-supervisor"),
        ..DetectedEnvironment::default()
    }
}

#[test]
fn explicit_github_bitbucket_and_linear_configs_round_trip_workflow_load()
-> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("explicit-all")?;
    let mut req = base_request(&root);
    req.context = "work".to_owned();
    req.policy = RepositoryPolicy::Assigned;
    req.user = Some("alice".to_owned());
    req.github_repos = vec!["acme/api".to_owned()];
    req.bitbucket_repos = vec!["team/web".to_owned()];
    req.bitbucket_discover = true;
    req.bkt_context = Some("work-bkt".to_owned());
    req.linear_team = Some("ENG".to_owned());
    req.linear_workspace = Some("acme".to_owned());
    req.linear_assignee_id = Some("usr_123".to_owned());

    let mut detected = base_detected();
    detected.cwd_checkout = Some(DetectedCheckout {
        forge: WorkflowForge::Github,
        repo: "acme/api".to_owned(),
        root: PathBuf::from("/tmp/acme-api"),
    });

    let doc = build_config_document(&req, &detected)?;
    write_config_toml(&req.config_dir, &doc, false)?;
    let loaded = WorkflowConfig::load(&req.config_dir)?;

    let ctx = loaded
        .document()
        .contexts
        .get("work")
        .ok_or("missing work context")?;
    let gh = ctx
        .repositories
        .get("acme/api")
        .ok_or("missing github repo")?;
    assert_eq!(gh.forge, WorkflowForge::Github);
    assert_eq!(gh.checkout, Some(PathBuf::from("/tmp/acme-api")));
    assert_eq!(gh.policy, RepositoryPolicy::Assigned);
    assert_eq!(gh.user.as_deref(), Some("alice"));

    let bb = ctx
        .repositories
        .get("team/web")
        .ok_or("missing bitbucket repo")?;
    assert_eq!(bb.forge, WorkflowForge::Bitbucket);
    assert_eq!(bb.checkout, None);
    assert_eq!(bb.user.as_deref(), Some("alice"));

    let bitbucket = loaded
        .document()
        .bitbucket
        .as_ref()
        .ok_or("missing bitbucket settings")?;
    assert!(bitbucket.discover);
    assert_eq!(bitbucket.bkt_context.as_deref(), Some("work-bkt"));

    let linear = loaded
        .document()
        .linear
        .as_ref()
        .ok_or("missing linear settings")?;
    assert_eq!(linear.team.as_deref(), Some("ENG"));
    assert_eq!(linear.workspace.as_deref(), Some("acme"));
    assert_eq!(linear.assignee_id.as_deref(), Some("usr_123"));
    assert!(!linear.discover);
    Ok(())
}

#[test]
fn auto_detection_populates_cwd_checkout_and_github_user() -> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("auto-cwd")?;
    let mut req = base_request(&root);
    req.policy = RepositoryPolicy::Trusted;

    let detected = DetectedEnvironment {
        github_user: Some("octocat".to_owned()),
        linear_authenticated: true,
        cwd_checkout: Some(DetectedCheckout {
            forge: WorkflowForge::Github,
            repo: "octo/app".to_owned(),
            root: PathBuf::from("/Users/octo/code/app"),
        }),
        ..base_detected()
    };

    let doc = build_config_document(&req, &detected)?;
    write_config_toml(&req.config_dir, &doc, false)?;
    let loaded = WorkflowConfig::load(&req.config_dir)?;

    let ctx = loaded
        .document()
        .contexts
        .get("default")
        .ok_or("missing default context")?;
    let repo = ctx
        .repositories
        .get("octo/app")
        .ok_or("missing auto-detected repo")?;
    assert_eq!(repo.forge, WorkflowForge::Github);
    assert!(repo.collect);
    assert_eq!(repo.checkout, Some(PathBuf::from("/Users/octo/code/app")));
    assert_eq!(repo.policy, RepositoryPolicy::Trusted);
    assert_eq!(repo.user.as_deref(), Some("octocat"));
    assert!(loaded.document().linear.is_none());
    Ok(())
}

#[test]
fn auto_detection_enables_linear_discover_when_no_git_checkout() -> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("auto-linear")?;
    let req = base_request(&root);
    let detected = DetectedEnvironment {
        linear_authenticated: true,
        ..base_detected()
    };

    let doc = build_config_document(&req, &detected)?;
    write_config_toml(&req.config_dir, &doc, false)?;
    let loaded = WorkflowConfig::load(&req.config_dir)?;

    assert!(loaded.document().contexts.is_empty());
    let linear = loaded
        .document()
        .linear
        .as_ref()
        .ok_or("missing linear section")?;
    assert!(linear.discover);
    assert!(linear.team.is_none());
    Ok(())
}

#[test]
fn non_observe_policy_without_user_is_rejected() -> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("missing-user")?;
    let mut req = base_request(&root);
    req.policy = RepositoryPolicy::Assigned;
    req.github_repos = vec!["acme/api".to_owned()];

    let detected = base_detected();
    let result = build_config_document(&req, &detected);
    assert!(result.is_err());
    let message = result.err().unwrap_or_default();
    assert!(message.contains("requires a non-empty user"), "{message}");

    let mut bb_req = base_request(&root);
    bb_req.policy = RepositoryPolicy::Trusted;
    bb_req.bitbucket_repos = vec!["team/service".to_owned()];
    let detected_gh_only = DetectedEnvironment {
        github_user: Some("octocat".to_owned()),
        ..base_detected()
    };
    assert!(build_config_document(&bb_req, &detected_gh_only).is_err());
    Ok(())
}

#[test]
fn plist_rendering_escapes_xml_composes_path_and_includes_non_default_args()
-> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("plist")?;
    let mut req = SetupRequest::new(root.0.join("cfg & <one>"), root.0.join("state's \"dir\""));
    req.install_service = true;
    req.service_dir = Some(root.0.join("LaunchAgents"));

    let detected = DetectedEnvironment {
        tool_dirs: vec![
            PathBuf::from("/Users/dev/.cargo/bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/Users/dev/.local/bin"),
        ],
        binary_path: PathBuf::from("/opt/bin/agent&supervisor"),
        ..DetectedEnvironment::default()
    };

    let defaults = SetupDefaults {
        config_dir: Some(PathBuf::from("/Users/dev/.config/agent-supervisor")),
        state_dir: Some(PathBuf::from("/Users/dev/.local/state/agent-supervisor")),
        service_dir: Some(PathBuf::from("/Users/dev/Library/LaunchAgents")),
    };

    let path_env = compose_service_path(&detected.tool_dirs, ServiceTarget::Launchd)?;
    assert_eq!(
        path_env,
        "/Users/dev/.cargo/bin:/opt/homebrew/bin:/Users/dev/.local/bin:/usr/local/bin:/usr/bin:/bin"
    );
    assert_eq!(
        escape_xml("a&b<c>d\"e'f"),
        "a&amp;b&lt;c&gt;d&quot;e&apos;f"
    );

    let plan = render_service_plan(&req, &detected, ServiceTarget::Launchd, &defaults)?;
    assert_eq!(plan.target, ServiceTarget::Launchd);
    assert_eq!(plan.files.len(), 1);
    let plist = plan.files.first().ok_or("missing plist file")?;
    assert_eq!(
        plist.path,
        root.0.join("LaunchAgents").join(LAUNCHD_PLIST_FILE)
    );
    assert!(
        plist
            .content
            .contains("<string>com.agent-supervisor</string>")
    );
    assert!(
        plist
            .content
            .contains("<string>/opt/bin/agent&amp;supervisor</string>")
    );
    assert!(plist.content.contains("<string>--config</string>"));
    assert!(plist.content.contains("cfg &amp; &lt;one&gt;/config.toml"));
    assert!(plist.content.contains("<string>--state-dir</string>"));
    assert!(
        plist
            .content
            .contains("state&apos;s &quot;dir&quot;/logs/agent-supervisor.log")
    );
    assert!(
        plist
            .content
            .contains("state&apos;s &quot;dir&quot;/logs/agent-supervisor.err.log")
    );
    assert!(plist.content.contains(&path_env));
    assert!(
        plan.activation_command
            .starts_with("launchctl bootstrap gui/$(id -u) ")
    );
    Ok(())
}

#[test]
fn plist_omits_config_and_state_args_when_matching_defaults() -> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("plist-defaults")?;
    let mut req = base_request(&root);
    req.install_service = true;
    req.service_dir = Some(root.0.join("LaunchAgents"));
    let defaults = SetupDefaults {
        config_dir: Some(req.config_dir.clone()),
        state_dir: Some(req.state_dir.clone()),
        service_dir: req.service_dir.clone(),
    };
    let plan = render_service_plan(&req, &base_detected(), ServiceTarget::Launchd, &defaults)?;
    let plist = plan.files.first().ok_or("missing plist")?;
    assert!(!plist.content.contains("--config"));
    assert!(!plist.content.contains("--state-dir"));
    Ok(())
}

#[test]
fn systemd_unit_rendering_matches_conventions() -> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("systemd")?;
    let mut req = base_request(&root);
    req.install_service = true;
    req.service_dir = Some(root.0.join("systemd"));

    let detected = DetectedEnvironment {
        tool_dirs: vec![PathBuf::from("/home/dev/.cargo/bin")],
        binary_path: PathBuf::from("/home/dev/.cargo/bin/agent-supervisor"),
        ..DetectedEnvironment::default()
    };
    let defaults = SetupDefaults {
        config_dir: Some(req.config_dir.clone()),
        state_dir: Some(req.state_dir.clone()),
        service_dir: req.service_dir.clone(),
    };

    let plan = render_service_plan(&req, &detected, ServiceTarget::Systemd, &defaults)?;
    assert_eq!(plan.activation_command, SYSTEMD_ACTIVATION_COMMAND);
    assert_eq!(plan.files.len(), 2);

    let service = plan.files.first().ok_or("missing service file")?;
    assert_eq!(
        service.path,
        root.0.join("systemd").join(SYSTEMD_SERVICE_FILE)
    );
    assert!(
        service
            .content
            .contains("Environment=PATH=/home/dev/.cargo/bin:/usr/local/bin:/usr/bin:/bin")
    );
    assert!(
        service
            .content
            .contains("ExecStart=/home/dev/.cargo/bin/agent-supervisor run")
    );

    let timer = plan.files.get(1).ok_or("missing timer file")?;
    assert_eq!(timer.path, root.0.join("systemd").join(SYSTEMD_TIMER_FILE));
    assert!(timer.content.contains("OnBootSec=1min"));
    assert!(timer.content.contains("OnUnitActiveSec=2min"));
    assert!(timer.content.contains("WantedBy=timers.target"));
    Ok(())
}

#[test]
fn dry_run_write_preserve_and_force_behavior_for_setup_and_service() -> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("lifecycle")?;
    let mut req = base_request(&root);
    req.github_repos = vec!["acme/one".to_owned()];
    req.install_service = true;
    req.service_dir = Some(root.0.join("LaunchAgents"));
    req.dry_run = true;

    let detected = base_detected();
    let defaults = SetupDefaults {
        config_dir: Some(req.config_dir.clone()),
        state_dir: Some(req.state_dir.clone()),
        service_dir: req.service_dir.clone(),
    };

    let dry_outcome =
        execute_setup_with_defaults(&req, &detected, ServiceTarget::Launchd, &defaults)?;
    assert!(dry_outcome.dry_run);
    assert!(!req.config_dir.exists());
    assert!(!req.state_dir.exists());
    assert!(
        dry_outcome
            .actions
            .iter()
            .any(|action| action.kind == SetupActionKind::WriteConfig
                && action.status == SetupActionStatus::WouldWrite)
    );
    assert!(
        dry_outcome
            .actions
            .iter()
            .any(|action| action.kind == SetupActionKind::WriteServiceUnit
                && action.status == SetupActionStatus::WouldWrite)
    );

    req.dry_run = false;
    let first = execute_setup_with_defaults(&req, &detected, ServiceTarget::Launchd, &defaults)?;
    assert!(!first.dry_run);
    assert!(req.config_dir.join(CONFIG_FILE_NAME).is_file());
    assert!(req.state_dir.join("logs").is_dir());
    let plist_path = root.0.join("LaunchAgents").join(LAUNCHD_PLIST_FILE);
    assert!(plist_path.is_file());

    let custom_plist = "<plist>custom</plist>\n";
    fs::write(&plist_path, custom_plist)?;

    req.github_repos = vec!["acme/two".to_owned()];
    let preserved =
        execute_setup_with_defaults(&req, &detected, ServiceTarget::Launchd, &defaults)?;
    assert!(
        preserved
            .actions
            .iter()
            .any(|action| action.kind == SetupActionKind::WriteConfig
                && action.status == SetupActionStatus::Preserved)
    );
    assert!(
        preserved
            .actions
            .iter()
            .any(|action| action.kind == SetupActionKind::WriteServiceUnit
                && action.status == SetupActionStatus::Preserved)
    );
    assert_eq!(fs::read_to_string(&plist_path)?, custom_plist);

    req.force = true;
    let forced = execute_setup_with_defaults(&req, &detected, ServiceTarget::Launchd, &defaults)?;
    assert!(
        forced
            .actions
            .iter()
            .any(|action| action.kind == SetupActionKind::WriteConfig
                && action.status == SetupActionStatus::Written)
    );
    assert!(
        forced
            .actions
            .iter()
            .any(|action| action.kind == SetupActionKind::WriteServiceUnit
                && action.status == SetupActionStatus::Written)
    );
    assert!(fs::read_to_string(&plist_path)?.contains("com.agent-supervisor"));

    let service_plan = render_service_plan(&req, &detected, ServiceTarget::Launchd, &defaults)?;
    let dry_service_actions = apply_service_plan(&service_plan, &req.state_dir, false, true)?;
    assert_eq!(
        dry_service_actions.first().map(|action| action.status),
        Some(SetupActionStatus::WouldPreserve)
    );
    Ok(())
}

#[test]
fn rejects_invalid_inputs_and_ambiguous_checkout() -> Result<(), Box<dyn Error>> {
    let root = TempRoot::new("invalid-inputs")?;
    let detected = base_detected();

    let mut multi = base_request(&root);
    multi.github_repos = vec!["acme/one".to_owned(), "acme/two".to_owned()];
    multi.checkout = Some(PathBuf::from("/tmp/repo"));
    assert!(build_config_document(&multi, &detected).is_err());

    let mut relative = base_request(&root);
    relative.github_repos = vec!["acme/one".to_owned()];
    relative.checkout = Some(PathBuf::from("relative/path"));
    assert!(build_config_document(&relative, &detected).is_err());

    let mut dup = base_request(&root);
    dup.github_repos = vec!["Acme/One".to_owned()];
    dup.bitbucket_repos = vec!["acme/one".to_owned()];
    assert!(build_config_document(&dup, &detected).is_err());

    let mut bad_linear = base_request(&root);
    bad_linear.linear_workspace = Some("acme".to_owned());
    assert!(build_config_document(&bad_linear, &detected).is_err());

    let mut bad_context = base_request(&root);
    bad_context.context = "invalid context".to_owned();
    assert!(build_config_document(&bad_context, &detected).is_err());

    let bad_path = compose_service_path(&[PathBuf::from("/a:b")], ServiceTarget::Launchd);
    assert!(bad_path.is_err());
    Ok(())
}
