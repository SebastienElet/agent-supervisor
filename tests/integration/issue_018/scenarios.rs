use std::error::Error;

use agent_supervisor_process::route::Agent;

use super::{CODEXBAR_RESPONSE, GUARD_FIXTURES, QuotaFixture, USAGE_FIXTURES};

#[test]
fn known_quota_can_select_each_agent() -> Result<(), Box<dyn Error>> {
    for (available, expected) in [
        ("codex", Agent::Codex),
        ("antigravity", Agent::Agy),
        ("cursor", Agent::Grok),
    ] {
        let fixture = QuotaFixture::new()?;
        for (provider, _) in USAGE_FIXTURES {
            if provider != available {
                fixture.write(&format!("{provider}-usage.json"), "[]")?;
            }
        }
        let decision = fixture.route(0, 0)?;
        assert_eq!(decision.agent, expected);
        assert!(decision.command.is_some());
    }
    Ok(())
}

#[test]
fn usage_exit_1_or_69_rejects_valid_stdout_without_launching() -> Result<(), Box<dyn Error>> {
    for exit_code in [1, 69] {
        QuotaFixture::new()?.assert_refused(exit_code, 0)?;
    }
    Ok(())
}

#[test]
fn guard_exit_1_or_69_rejects_valid_stdout_without_launching() -> Result<(), Box<dyn Error>> {
    for exit_code in [1, 69] {
        QuotaFixture::new()?.assert_refused(0, exit_code)?;
    }
    Ok(())
}

#[test]
fn empty_or_invalid_json_refuses_without_launching() -> Result<(), Box<dyn Error>> {
    for payload in ["", " \n", "[]", "{}", "null", "{invalid"] {
        for usage in [true, false] {
            let fixture = QuotaFixture::new()?;
            if usage {
                for (provider, _) in USAGE_FIXTURES {
                    fixture.write(&format!("{provider}-usage.json"), payload)?;
                }
            } else {
                for (window, _) in GUARD_FIXTURES {
                    fixture.write(&format!("{window}.json"), payload)?;
                }
            }
            fixture.assert_refused(0, 0)?;
        }
    }
    Ok(())
}

#[test]
fn pipefail_preserves_quota_failure_through_a_pipeline() -> Result<(), Box<dyn Error>> {
    for exit_code in [1, 69] {
        let fixture = QuotaFixture::new()?;
        fixture.executable("codexbar-response", CODEXBAR_RESPONSE)?;
        fixture.executable(
            "codexbar",
            "#!/bin/bash\nset -euo pipefail\n\"$QUOTA_FIXTURES/codexbar-response\" \"$@\" | /bin/cat\n",
        )?;
        fixture.assert_refused(exit_code, 0)?;

        fixture.executable(
            "codexbar",
            "#!/bin/bash\nset -eu\n\"$QUOTA_FIXTURES/codexbar-response\" \"$@\" | /bin/cat\n",
        )?;
        let masked = fixture.route(exit_code, 0)?;
        assert_eq!(masked.agent, Agent::Codex);
        assert_eq!(masked.command, Some(vec!["codex".to_owned()]));
    }
    Ok(())
}
