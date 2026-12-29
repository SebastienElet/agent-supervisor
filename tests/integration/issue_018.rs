use std::{error::Error, fs, process::Command};

use agent_supervisor_process::route::{Agent, CandidateStatus, RouteDecision};

use crate::{cli_support::bin_command, support, temp::TempDir};

mod scenarios;
mod windows;

pub(crate) const USAGE_FIXTURES: [(&str, &str); 3] = [
    (
        "codex",
        include_str!("../fixtures/codexbar/codex_usage_ok.json"),
    ),
    (
        "antigravity",
        include_str!("../fixtures/codexbar/antigravity_usage_ok.json"),
    ),
    (
        "cursor",
        include_str!("../fixtures/codexbar/cursor_usage_ok.json"),
    ),
];

pub(crate) const GUARD_FIXTURES: [(&str, &str); 4] = [
    (
        "codex-weekly",
        include_str!("../fixtures/codexbar/codex_guard_ok.json"),
    ),
    (
        "antigravity-session",
        include_str!("../fixtures/codexbar/antigravity_guard_ok.json"),
    ),
    (
        "cursor-session",
        include_str!("../fixtures/codexbar/cursor_guard_session_ok.json"),
    ),
    (
        "cursor-weekly",
        include_str!("../fixtures/codexbar/cursor_guard_weekly_ok.json"),
    ),
];

pub(crate) const CODEXBAR_RESPONSE: &str = r#"#!/bin/sh
set -eu
case "$1" in
  usage) /bin/cat "$QUOTA_FIXTURES/$3-usage.json"; exit "$USAGE_EXIT" ;;
  guard) /bin/cat "$QUOTA_FIXTURES/$3-$5.json"; exit "$GUARD_EXIT" ;;
  *) exit 99 ;;
esac
"#;

pub(crate) struct QuotaFixture {
    dir: TempDir,
}

impl QuotaFixture {
    pub(crate) fn new() -> Result<Self, Box<dyn Error>> {
        let dir = TempDir::new("issue-018")?;
        let fixture = Self { dir };
        for (provider, payload) in USAGE_FIXTURES {
            fixture.write(&format!("{provider}-usage.json"), payload)?;
        }
        for (window, payload) in GUARD_FIXTURES {
            fixture.write(&format!("{window}.json"), payload)?;
        }
        fixture.write("launches", "")?;
        for agent in ["codex", "agy", "cursor-agent"] {
            fixture.executable(
                agent,
                "#!/bin/sh\nprintf '%s\\n' \"$0\" >> \"$QUOTA_FIXTURES/launches\"\n",
            )?;
        }
        fixture.executable("codexbar", CODEXBAR_RESPONSE)?;
        Ok(fixture)
    }

    pub(crate) fn write(&self, name: &str, content: &str) -> Result<(), Box<dyn Error>> {
        fs::write(self.dir.join(name), content)?;
        Ok(())
    }

    pub(crate) fn executable(&self, name: &str, script: &str) -> Result<(), Box<dyn Error>> {
        support::write_executable(&self.dir.join(name), script)?;
        Ok(())
    }

    pub(crate) fn command(&self, usage_exit: i32, guard_exit: i32) -> Command {
        let mut command = bin_command();
        command
            .env_clear()
            .current_dir(self.dir.path())
            .env("PATH", self.dir.path())
            .env("QUOTA_FIXTURES", self.dir.path())
            .env("USAGE_EXIT", usage_exit.to_string())
            .env("GUARD_EXIT", guard_exit.to_string());
        command
    }

    pub(crate) fn route(
        &self,
        usage_exit: i32,
        guard_exit: i32,
    ) -> Result<RouteDecision, Box<dyn Error>> {
        let output = self
            .command(usage_exit, guard_exit)
            .args(["route", "--json"])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    pub(crate) fn assert_refused(
        &self,
        usage_exit: i32,
        guard_exit: i32,
    ) -> Result<(), Box<dyn Error>> {
        let decision = self.route(usage_exit, guard_exit)?;
        assert_eq!(decision.agent, Agent::None, "{decision:?}");
        assert_eq!(decision.provider, None);
        assert_eq!(decision.command, None);
        assert_eq!(decision.evaluations.len(), 3);
        for evaluation in decision.evaluations {
            assert_ne!(evaluation.status, CandidateStatus::Eligible);
            assert!(evaluation.reason.is_some());
        }
        let plain = self.command(usage_exit, guard_exit).arg("route").output()?;
        assert!(plain.status.success(), "{plain:?}");
        assert!(plain.stderr.is_empty(), "{plain:?}");
        assert_eq!(plain.stdout, b"none\n");
        assert!(fs::read_to_string(self.dir.join("launches"))?.is_empty());
        Ok(())
    }
}
