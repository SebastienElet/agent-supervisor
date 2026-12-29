use agent_supervisor_config::Permission;
use agent_supervisor_runtime::review::{Outcome, Progress, advance};

use crate::forge_support::{AgentStub, ForgeStub, Harness, NEXT, SHA, TestResult, target};

#[test]
fn head_changes_stop_writes_and_force_a_new_evaluation() -> TestResult {
    let harness = Harness::new()?;
    let config = harness.default_config()?;
    for change_at in [2, 3, 4] {
        let forge = ForgeStub::new()?;
        forge.change_at.set(Some(change_at));
        let agent = AgentStub::default();
        let mut progress = Progress::default();
        assert_eq!(
            advance(
                &config,
                &target(),
                &forge,
                &agent,
                &mut progress,
                &mut |_| Ok(())
            )?,
            Outcome::Reverify
        );
        assert!(
            forge
                .writes
                .borrow()
                .iter()
                .all(|(_, v)| v.head.as_str() == SHA)
        );
        assert!(
            !forge
                .writes
                .borrow()
                .iter()
                .any(|(p, _)| *p == Permission::Merge)
        );
        forge.current.borrow_mut().ci_green = false;
        forge.change_at.set(None);
        assert_eq!(
            advance(
                &config,
                &target(),
                &forge,
                &agent,
                &mut progress,
                &mut |_| Ok(())
            )?,
            Outcome::WaitingForCi
        );
        assert_eq!(agent.calls.get(), 2);
        assert_eq!(
            progress.evaluation.as_ref().map(|v| v.head.as_str()),
            Some(NEXT)
        );
        assert!(
            forge
                .writes
                .borrow()
                .iter()
                .filter(|(_, v)| v.head.as_str() == NEXT)
                .all(|(p, _)| *p == Permission::Publish)
        );
    }
    Ok(())
}

#[test]
fn each_permission_is_independent_and_missing_permissions_wait_for_a_human() -> TestResult {
    let harness = Harness::new()?;
    for (grants, expected) in [
        (vec!["approve", "merge"], vec![]),
        (vec!["publish", "merge"], vec![Permission::Publish]),
        (
            vec!["publish", "approve"],
            vec![Permission::Publish, Permission::Approve],
        ),
    ] {
        let config = harness.config("work", "acme-corp/service", "1001", &grants, true)?;
        let forge = ForgeStub::new()?;
        let outcome = advance(
            &config,
            &target(),
            &forge,
            &AgentStub::default(),
            &mut Progress::default(),
            &mut |_| Ok(()),
        )?;
        assert!(matches!(outcome, Outcome::Human(_)));
        assert_eq!(
            forge
                .writes
                .borrow()
                .iter()
                .map(|(p, _)| *p)
                .collect::<Vec<_>>(),
            expected
        );
    }
    Ok(())
}

#[test]
fn missing_protection_approver_ci_or_forge_permission_prevents_sensitive_writes() -> TestResult {
    let harness = Harness::new()?;
    let config = harness.default_config()?;
    for scenario in [
        "protection",
        "approver",
        "ci",
        "publish",
        "approve",
        "merge",
        "needs_fix",
    ] {
        let forge = ForgeStub::new()?;
        let agent = AgentStub::default();
        {
            let mut s = forge.current.borrow_mut();
            match scenario {
                "protection" => s.protections_satisfied = false,
                "approver" => s.additional_approver = true,
                "ci" => s.ci_green = false,
                "publish" => s.can_publish = false,
                "approve" => s.can_approve = false,
                "merge" => s.can_merge = false,
                _ => agent.needs_fix.set(true),
            }
        }
        let result = advance(
            &config,
            &target(),
            &forge,
            &agent,
            &mut Progress::default(),
            &mut |_| Ok(()),
        )?;
        assert!(matches!(result, Outcome::Human(_) | Outcome::WaitingForCi));
        assert!(
            !forge
                .writes
                .borrow()
                .iter()
                .any(|(p, _)| *p == Permission::Merge)
        );
        if scenario != "merge" {
            assert!(
                !forge
                    .writes
                    .borrow()
                    .iter()
                    .any(|(p, _)| *p == Permission::Approve)
            );
        }
    }
    Ok(())
}
