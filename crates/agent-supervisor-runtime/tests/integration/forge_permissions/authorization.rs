use agent_supervisor_config::{Permission, WorkflowConfig, WorkflowForge};
use agent_supervisor_runtime::review::{Outcome, Progress, advance};

use crate::forge_support::{AgentStub, ForgeStub, Harness, SHA, TestResult, target};

#[test]
fn opted_in_review_publishes_approves_and_merges_the_evaluated_commit() -> TestResult {
    let harness = Harness::new()?;
    let config = harness.default_config()?;
    let forge = ForgeStub::new()?;
    let agent = AgentStub::default();
    let mut progress = Progress::default();
    let result = advance(
        &config,
        &target(),
        &forge,
        &agent,
        &mut progress,
        &mut |_| Ok(()),
    )?;
    assert_eq!(result, Outcome::Done);
    let writes = forge.writes.borrow();
    assert_eq!(
        writes.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
        [Permission::Publish, Permission::Approve, Permission::Merge]
    );
    assert!(writes.iter().all(|(_, v)| v.head.as_str() == SHA));
    Ok(())
}

#[test]
fn generic_grants_and_opt_ins_are_rejected() -> TestResult {
    let harness = Harness::new()?;
    for selector in ["*", "acme-corp/*"] {
        assert!(
            harness
                .config("work", selector, "1001", &["approve", "merge"], false)
                .is_err()
        );
        assert!(harness.config("work", selector, "1001", &[], true).is_err());
    }
    let path = harness.join("config.toml");
    harness.config("work", "acme-corp/service", "1001", &["publish"], true)?;
    let unknown = std::fs::read_to_string(&path)?.replace(
        "workflow = \"review-loop\"",
        "workflow = \"missing-workflow\"",
    );
    std::fs::write(&path, unknown)?;
    assert!(WorkflowConfig::load(harness.path()).is_err());
    Ok(())
}

#[test]
fn missing_opt_in_or_request_never_launches_the_coding_agent() -> TestResult {
    let harness = Harness::new()?;
    let forge = ForgeStub::new()?;
    let agent = AgentStub::default();
    for opt_in in [false, true] {
        let config = harness.config(
            "work",
            "acme-corp/service",
            "1001",
            &["publish", "approve", "merge"],
            opt_in,
        )?;
        forge.current.borrow_mut().requested_reviewers = vec!["work-bot".into(), "2002".into()];
        let result = advance(
            &config,
            &target(),
            &forge,
            &agent,
            &mut Progress::default(),
            &mut |_| Ok(()),
        )?;
        assert_eq!(
            result,
            if opt_in {
                Outcome::WaitingForRequest
            } else {
                Outcome::Disabled
            }
        );
    }
    assert_eq!(agent.calls.get(), 0);
    assert!(forge.writes.borrow().is_empty());
    Ok(())
}

#[test]
fn wrong_account_ids_display_names_and_personal_context_never_approve_or_merge() -> TestResult {
    let harness = Harness::new()?;
    for scenario in [
        "wrong_grant",
        "wrong_authenticated_id",
        "display_name",
        "personal",
        "wrong_forge",
    ] {
        let mut target = target();
        let forge = ForgeStub::new()?;
        let grant = match scenario {
            "wrong_grant" => "1002",
            "display_name" => "work-bot",
            _ => "1001",
        };
        if scenario == "personal" {
            target.context = "personal".into();
        }
        if scenario == "display_name" {
            target.bot = "work-bot".into();
            forge.current.borrow_mut().bot = "work-bot".into();
        }
        if scenario == "wrong_forge" {
            target.forge = WorkflowForge::Bitbucket;
            target.bot = "{11111111-1111-1111-1111-111111111111}".into();
        }
        if scenario == "wrong_authenticated_id" {
            forge.current.borrow_mut().bot = "1002".into();
        }
        let forge_name = if scenario == "wrong_forge" {
            "bitbucket"
        } else {
            "github"
        };
        let config = harness.config_for_forge(
            &target.context,
            forge_name,
            "acme-corp/service",
            grant,
            &["publish", "approve", "merge"],
            true,
        )?;
        let result = advance(
            &config,
            &target,
            &forge,
            &AgentStub::default(),
            &mut Progress::default(),
            &mut |_| Ok(()),
        )?;
        assert_ne!(result, Outcome::Done);
        assert!(
            forge
                .writes
                .borrow()
                .iter()
                .all(|(p, _)| *p == Permission::Publish)
        );
    }
    Ok(())
}
