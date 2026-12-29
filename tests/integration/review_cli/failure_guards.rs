use std::fs;

use super::harness::{Harness, TestResult, assert_review_status};

fn assert_failure_never_publishes(failure: &str) -> TestResult {
    let harness = Harness::new(false)?;
    match failure {
        "dirty" => {
            fs::write(
                harness.root.join("checkout/unknown.txt"),
                "unrelated user work",
            )?;
        }
        "branch" => {
            harness.git(&["branch", "-m", "different-branch"])?;
        }
        "home" => {
            let path = harness.root.join("trusted/config.toml");
            let config = fs::read_to_string(&path)?.replace(
                &format!("{}/agent", harness.root.path().display()),
                &format!("{}/engine", harness.root.path().display()),
            );
            fs::write(path, config)?;
        }
        "origin" => {
            let path = harness.root.join("bin/git");
            fs::write(
                &path,
                fs::read_to_string(&path)?.replace("acme-corp/service.git", "acme-corp/other.git"),
            )?;
        }
        "human-step" => {
            let path = harness.root.join("trusted/config.toml");
            fs::write(
                &path,
                fs::read_to_string(&path)?.replacen("action = \"agent\"", "action = \"human\"", 1),
            )?;
        }
        "incomplete" => {
            let path = harness.root.join("bin/codex");
            fs::write(
                &path,
                fs::read_to_string(&path)?.replace("turn.completed", "turn.started"),
            )?;
        }
        other => {
            fs::write(harness.root.join("agent").join(other), "")?;
        }
    }
    assert_review_status(&harness.run()?, "human")?;
    assert!(!harness.root.join("writes").exists());
    Ok(())
}

macro_rules! review_failure_case_test {
    ($name:ident, $failure:literal) => {
        #[test]
        fn $name() -> TestResult {
            assert_failure_never_publishes($failure)
        }
    };
}

review_failure_case_test!(failed_tests_never_publish, "fail-tests");
review_failure_case_test!(malformed_results_never_publish, "malformed");
review_failure_case_test!(dirty_checkout_never_publishes, "dirty");
review_failure_case_test!(test_mutation_never_publishes, "test-mutation");
review_failure_case_test!(wrong_branch_never_publishes, "branch");
review_failure_case_test!(shared_home_never_publishes, "home");
review_failure_case_test!(mismatched_origin_never_publishes, "origin");
review_failure_case_test!(incomplete_turn_never_publishes, "incomplete");
review_failure_case_test!(human_step_never_publishes, "human-step");
