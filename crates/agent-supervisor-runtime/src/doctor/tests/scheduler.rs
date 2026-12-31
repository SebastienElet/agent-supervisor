use std::{ffi::OsString, path::PathBuf};

use agent_supervisor_config::WorkflowForge;

use super::{FakeProbe, TempWorkspace};
use crate::doctor::{
    CheckStatus, DoctorCheck, DoctorOptions, DoctorReport, probes::GitCheckoutInfo,
    run_doctor_with_probe,
};

fn find_check<'a>(report: &'a DoctorReport, id: &str) -> Result<&'a DoctorCheck, String> {
    report
        .checks
        .iter()
        .find(|check| check.id == id)
        .ok_or_else(|| format!("missing check `{id}`"))
}

#[test]
fn launchd_plist_unescapes_xml_entities_in_binary_and_path() -> Result<(), String> {
    let ws = TempWorkspace::new("sched-xml")?;
    let cfg_dir = ws.write_config(
        r#"version = 1

[profiles.default]
harness = "claude"
provider_pool = "claude"

[contexts.work.repositories."acme/service"]
forge = "github"
"#,
    )?;

    let mut probe = FakeProbe::default();
    probe.register_real_config_dir(&cfg_dir);
    let special_dir = PathBuf::from("/opt/tools & <bin>'s \"dir\"");
    let special_bin = special_dir.join("agent-supervisor");
    probe
        .executables
        .insert("agent-supervisor".to_owned(), special_bin.clone());
    probe
        .executables
        .insert("claude".to_owned(), special_dir.join("claude"));
    probe.files.insert(special_bin, String::new());

    let agents_dir = PathBuf::from("/Users/test/Library/LaunchAgents");
    let plist_path = agents_dir.join("com.agent-supervisor.plist");
    probe
        .dir_entries
        .insert(agents_dir, vec![plist_path.clone()]);
    probe.files.insert(
        plist_path,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>ProgramArguments</key>
  <array>
    <string>/opt/tools &amp; &lt;bin&gt;&apos;s &quot;dir&quot;/agent-supervisor</string>
    <string>run</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>/opt/tools &amp; &lt;bin&gt;&apos;s &quot;dir&quot;:/opt/homebrew/bin:/usr/bin:/bin</string>
  </dict>
</dict></plist>"#
            .to_owned(),
    );

    let options = DoctorOptions {
        config_dir: Some(cfg_dir),
        ..DoctorOptions::default()
    };
    let report = run_doctor_with_probe(&options, &probe);
    assert!(report.ok, "unexpected failures: {:#?}", report.checks);
    let sched = find_check(&report, "scheduler.launchd.com.agent-supervisor.plist")?;
    assert_eq!(sched.status, CheckStatus::Pass, "{sched:?}");
    Ok(())
}

#[test]
fn systemd_unit_respects_xdg_config_home_and_unescapes_quoted_execstart_and_path()
-> Result<(), String> {
    let ws = TempWorkspace::new("sched-xdg")?;
    let cfg_dir = ws.write_config(
        r#"version = 1

[profiles.default]
harness = "claude"
provider_pool = "claude"

[contexts.work.repositories."acme/service"]
forge = "github"
"#,
    )?;

    let mut probe = FakeProbe {
        os_name: "linux".to_owned(),
        ..FakeProbe::default()
    };
    probe.register_real_config_dir(&cfg_dir);
    probe.env.insert(
        "XDG_CONFIG_HOME".to_owned(),
        OsString::from("/custom/xdg-config"),
    );

    let spaced_dir = PathBuf::from(r#"/opt/my "tools" 100%\bin"#);
    let spaced_bin = spaced_dir.join("agent-supervisor");
    probe
        .executables
        .insert("agent-supervisor".to_owned(), spaced_bin.clone());
    probe
        .executables
        .insert("claude".to_owned(), spaced_dir.join("claude"));
    probe.files.insert(spaced_bin, String::new());

    let unit_path = PathBuf::from("/custom/xdg-config/systemd/user/agent-supervisor.service");
    probe.files.insert(
        unit_path,
        concat!(
            "[Unit]\nDescription=Agent Supervisor pass\n\n",
            "[Service]\nType=oneshot\n",
            "Environment=\"PATH=/opt/my \\\"tools\\\" 100%%\\\\bin:/opt/homebrew/bin:/usr/bin:/bin\"\n",
            "ExecStart=\"/opt/my \\\"tools\\\" 100%%\\\\bin/agent-supervisor\" run\n"
        )
        .to_owned(),
    );

    let options = DoctorOptions {
        config_dir: Some(cfg_dir),
        ..DoctorOptions::default()
    };
    let report = run_doctor_with_probe(&options, &probe);
    assert!(report.ok, "unexpected failures: {:#?}", report.checks);
    let sched = find_check(&report, "scheduler.systemd")?;
    assert_eq!(sched.status, CheckStatus::Pass, "{sched:?}");
    Ok(())
}

#[test]
fn github_checkout_remote_matching_is_case_insensitive() -> Result<(), String> {
    let ws = TempWorkspace::new("gh-case")?;
    let checkout_path = PathBuf::from("/Users/test/code/demo");
    let cfg_dir = ws.write_config(&format!(
        r#"version = 1

[profiles.default]
harness = "claude"
provider_pool = "claude"

[contexts.default.repositories."Octo/Demo"]
forge = "github"
checkout = "{}"
"#,
        checkout_path.display()
    ))?;

    let mut probe = FakeProbe::default();
    probe.register_real_config_dir(&cfg_dir);
    probe.dirs.insert(checkout_path.clone());
    probe.git_checkouts.insert(
        checkout_path.clone(),
        Ok(GitCheckoutInfo {
            root: checkout_path,
            origin_url: Some("git@github.com:octo/demo.git".to_owned()),
            forge: Some(WorkflowForge::Github),
            repository: Some("octo/demo".to_owned()),
        }),
    );

    let options = DoctorOptions {
        config_dir: Some(cfg_dir),
        ..DoctorOptions::default()
    };
    let report = run_doctor_with_probe(&options, &probe);
    assert!(report.ok, "unexpected failures: {:#?}", report.checks);
    assert_eq!(
        find_check(&report, "checkouts.default.Octo/Demo")?.status,
        CheckStatus::Pass
    );
    Ok(())
}
