use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use agent_supervisor_config::WorkflowForge;

use super::{FakeProbe, TempWorkspace};
use crate::doctor::probes::{
    DoctorProbe, HerdrHealth, ProbeCommandOutput, SystemProbe, check_bkt_auth, check_gh_auth,
    check_herdr_snapshot, check_linear_auth, has_git_ancestor, parse_remote_forge_repo,
    query_tool_version, resolve_executable_in_path,
};

#[test]
fn parses_github_and_bitbucket_remote_urls() {
    assert_eq!(
        parse_remote_forge_repo("git@github.com:acme-corp/service.git"),
        Some((WorkflowForge::Github, "acme-corp/service".to_owned()))
    );
    assert_eq!(
        parse_remote_forge_repo("https://github.com/acme-corp/service"),
        Some((WorkflowForge::Github, "acme-corp/service".to_owned()))
    );
    assert_eq!(
        parse_remote_forge_repo("git@bitbucket.org:acme-ws/api.git"),
        Some((WorkflowForge::Bitbucket, "acme-ws/api".to_owned()))
    );
    assert_eq!(
        parse_remote_forge_repo("https://user@bitbucket.org/acme-ws/api.git"),
        Some((WorkflowForge::Bitbucket, "acme-ws/api".to_owned()))
    );
    assert_eq!(parse_remote_forge_repo("https://gitlab.com/a/b.git"), None);
}

#[test]
fn auth_and_version_probe_helpers_handle_success_and_error_paths() -> Result<(), String> {
    let mut probe = FakeProbe::default();
    let git = Path::new("/usr/bin/git");
    assert_eq!(
        query_tool_version(&probe, git).as_deref(),
        Some("git version 2.47.0")
    );

    assert_eq!(
        check_gh_auth(&probe, Path::new("/opt/homebrew/bin/gh"))?,
        "octocat"
    );

    probe.commands.insert(
        (
            "/opt/homebrew/bin/bkt".to_owned(),
            vec![
                "api".to_owned(),
                "/user".to_owned(),
                "--method".to_owned(),
                "GET".to_owned(),
            ],
        ),
        Ok(ProbeCommandOutput {
            exit_code: Some(0),
            stdout: r#"{"display_name":"Ada"}"#.to_owned(),
            stderr: String::new(),
        }),
    );
    assert_eq!(
        check_bkt_auth(&probe, Path::new("/opt/homebrew/bin/bkt"), None)?,
        "Ada"
    );

    probe.commands.insert(
        (
            "/opt/homebrew/bin/linear".to_owned(),
            vec![
                "api".to_owned(),
                "{ viewer { id } }".to_owned(),
                "--no-input".to_owned(),
            ],
        ),
        Ok(ProbeCommandOutput {
            exit_code: Some(4),
            stdout: String::new(),
            stderr: "not authenticated".to_owned(),
        }),
    );
    let linear_err = check_linear_auth(&probe, Path::new("/opt/homebrew/bin/linear"), None)
        .err()
        .ok_or_else(|| "expected linear auth failure".to_owned())?;
    assert!(linear_err.contains("exit 4"));

    probe.herdr_result = Ok(HerdrHealth {
        version: "0.9.0".to_owned(),
        protocol: 0,
        workspaces: 0,
        agents: 0,
    });
    assert!(check_herdr_snapshot(&probe, Path::new("/opt/homebrew/bin/herdr")).is_err());
    Ok(())
}

#[test]
fn resolve_executable_and_git_ancestor_and_state_dir_work_on_real_fs() -> Result<(), String> {
    let ws = TempWorkspace::new("real-fs")?;
    let bin_dir = ws.path().join("bin");
    fs::create_dir_all(&bin_dir).map_err(|err| err.to_string())?;

    let tool = bin_dir.join("my-tool");
    fs::write(&tool, "#!/bin/sh\necho ok\n").map_err(|err| err.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
    }

    let path_env = OsString::from(bin_dir.as_os_str());
    assert_eq!(
        resolve_executable_in_path("my-tool", Some(path_env.as_os_str())),
        Some(tool)
    );
    assert_eq!(
        resolve_executable_in_path("missing-tool", Some(path_env.as_os_str())),
        None
    );

    let repo_dir = ws.path().join("repo");
    let nested = repo_dir.join("sub");
    fs::create_dir_all(&nested).map_err(|err| err.to_string())?;
    let init = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&repo_dir)
        .status()
        .map_err(|err| err.to_string())?;
    assert!(init.success());
    let remote = Command::new("git")
        .args([
            "remote",
            "add",
            "origin",
            "https://github.com/acme/demo.git",
        ])
        .current_dir(&repo_dir)
        .status()
        .map_err(|err| err.to_string())?;
    assert!(remote.success());

    assert!(has_git_ancestor(&nested));

    let sys = SystemProbe::new(Duration::from_secs(5));
    let checkout = sys.inspect_git_checkout(&nested)?;
    assert_eq!(checkout.forge, Some(WorkflowForge::Github));
    assert_eq!(checkout.repository.as_deref(), Some("acme/demo"));

    let state_dir = ws.path().join("state").join("agent-supervisor");
    let state_msg = sys.check_state_dir(&state_dir)?;
    assert!(state_msg.contains("file locks"));
    assert!(
        !state_dir.exists(),
        "doctor probe must not leave permanent dirs"
    );

    fs::create_dir_all(&state_dir).map_err(|err| err.to_string())?;
    let existing_msg = sys.check_state_dir(&state_dir)?;
    assert!(existing_msg.contains("writable"));
    let leftovers: Vec<PathBuf> = fs::read_dir(&state_dir)
        .map_err(|err| err.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert!(
        leftovers.is_empty(),
        "doctor probe left files behind: {leftovers:?}"
    );
    Ok(())
}
