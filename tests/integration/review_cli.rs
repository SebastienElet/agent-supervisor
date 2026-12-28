use serde_json::{Value, json};
use std::{
    error::Error,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

type TestResult = Result<(), Box<dyn Error>>;
struct Harness {
    root: PathBuf,
    git: String,
}

fn checked(command: &mut Command) -> Result<String, Box<dyn Error>> {
    let output = command.output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}
fn script(path: &Path, body: &str) -> TestResult {
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

struct CleanRepoTemplate {
    git: String,
    origin_placeholder: String,
    files: Vec<(PathBuf, Vec<u8>)>,
}

fn collect_tree(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) -> TestResult {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_tree(root, &path, out)?;
        } else {
            let rel = path.strip_prefix(root)?.to_path_buf();
            out.push((rel, fs::read(&path)?));
        }
    }
    Ok(())
}

fn clean_repo_template() -> Result<&'static CleanRepoTemplate, Box<dyn Error>> {
    static TEMPLATE: OnceLock<Result<CleanRepoTemplate, String>> = OnceLock::new();
    let cached = TEMPLATE.get_or_init(|| {
        let build = || -> Result<CleanRepoTemplate, Box<dyn Error>> {
            let root = std::env::temp_dir().join(format!("review-cli-seed-{}", std::process::id()));
            if root.exists() {
                fs::remove_dir_all(&root)?;
            }
            fs::create_dir_all(root.join("checkout"))?;
            fs::create_dir_all(root.join("remote"))?;
            let git = checked(Command::new("/bin/sh").args(["-c", "command -v git"]))?;
            let run_git = |args: &[&str]| -> Result<String, Box<dyn Error>> {
                checked(
                    Command::new(&git)
                        .arg("-C")
                        .arg(root.join("checkout"))
                        .args(args),
                )
            };
            run_git(&["init", "-b", "service-fix"])?;
            run_git(&["config", "user.name", "work-bot"])?;
            run_git(&["config", "user.email", "work-bot@example.invalid"])?;
            fs::write(root.join("checkout/service.txt"), "good\n")?;
            run_git(&["add", "service.txt"])?;
            run_git(&["commit", "-m", "test: create neutral service fixture"])?;
            checked(
                Command::new(&git)
                    .args(["init", "--bare"])
                    .arg(root.join("remote")),
            )?;
            let remote_url = root.join("remote").to_string_lossy().into_owned();
            run_git(&["remote", "add", "origin", &remote_url])?;
            run_git(&["push", "origin", "HEAD:refs/heads/service-fix"])?;
            let mut files = Vec::new();
            collect_tree(&root, &root.join("checkout"), &mut files)?;
            collect_tree(&root, &root.join("remote"), &mut files)?;
            let _ = fs::remove_dir_all(&root);
            Ok(CleanRepoTemplate {
                git,
                origin_placeholder: remote_url,
                files,
            })
        };
        build().map_err(|err| err.to_string())
    });
    cached.as_ref().map_err(|err| err.clone().into())
}

impl Harness {
    fn new(needs_fix: bool) -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "review-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for dir in ["bin", "checkout", "agent", "engine", "trusted", "remote"] {
            fs::create_dir_all(root.join(dir))?;
        }
        let harness = if needs_fix {
            let git = checked(Command::new("/bin/sh").args(["-c", "command -v git"]))?;
            let harness = Self { root, git };
            harness.git(&["init", "-b", "service-fix"])?;
            harness.git(&["config", "user.name", "work-bot"])?;
            harness.git(&["config", "user.email", "work-bot@example.invalid"])?;
            fs::write(harness.root.join("checkout/service.txt"), "bad\n")?;
            harness.git(&["add", "service.txt"])?;
            harness.git(&["commit", "-m", "test: create neutral service fixture"])?;
            checked(
                Command::new(&harness.git)
                    .args(["init", "--bare"])
                    .arg(harness.root.join("remote")),
            )?;
            harness.git(&[
                "remote",
                "add",
                "origin",
                &harness.root.join("remote").to_string_lossy(),
            ])?;
            harness.git(&["push", "origin", "HEAD:refs/heads/service-fix"])?;
            harness
        } else {
            let template = clean_repo_template()?;
            let remote_url = root.join("remote").to_string_lossy().into_owned();
            for (rel, bytes) in &template.files {
                let dst = root.join(rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                if rel == Path::new("checkout/.git/config") {
                    let config = String::from_utf8(bytes.clone())?
                        .replace(&template.origin_placeholder, &remote_url);
                    fs::write(dst, config)?;
                } else {
                    fs::write(dst, bytes)?;
                }
            }
            Self {
                root,
                git: template.git.clone(),
            }
        };
        harness.write_tools()?;
        harness.config()?;
        Ok(harness)
    }
    fn git(&self, args: &[&str]) -> Result<String, Box<dyn Error>> {
        checked(
            Command::new(&self.git)
                .arg("-C")
                .arg(self.root.join("checkout"))
                .args(args),
        )
    }
    fn config(&self) -> TestResult {
        fs::write(
            self.root.join("trusted/review.md"),
            "Review {{pr.head}} in {{repo}} with body {{pr.description}}.",
        )?;
        fs::write(
            self.root.join("trusted/fix.md"),
            "Fix {{pr.head}} in {{repo}} using {{steps.review-loop.review.result}}.",
        )?;
        fs::write(
            self.root.join("trusted/config.toml"),
            format!(
                r#"
version = 1
[workflows.review-loop.steps.review]
on = ["review_requested"]
action = "agent"
priority = 100
prompt = "review.md"
variables = ["repo","pr.head","pr.description"]
[workflows.review-loop.steps.fix]
on = ["changes_requested"]
action = "agent"
priority = 90
prompt = "fix.md"
variables = ["repo","pr.head","steps.review-loop.review.result"]
[contexts.work]
bots = ["1001"]
[contexts.work.repositories."acme-corp/service"]
forge = "github"
[contexts.work.repositories."acme-corp/service".bots."1001"]
permissions = ["publish","approve","merge"]
workflows = ["review-loop"]
[contexts.work.repositories."acme-corp/service".bots."1001".review]
workflow = "review-loop"
reviewer = "2001"
checkout = "{}/checkout"
agent_home = "{}/agent"
tests = ["/bin/sh", "{}/verify"]
"#,
                self.root.display(),
                self.root.display(),
                self.root.display()
            ),
        )?;
        Ok(())
    }
    fn write_tools(&self) -> TestResult {
        let git_script = format!(
            r#"#!/bin/sh
if [ "$1 $2 $3" = 'remote get-url origin' ]; then
  printf 'https://github.com/acme-corp/service.git\n'
else
  exec '{}' "$@"
fi
"#,
            self.git
        );
        script(&self.root.join("bin/git"), &git_script)?;
        script(
            &self.root.join("bin/codex"),
            r#"#!/bin/sh
set -eu
test "${GH_TOKEN-unset}" = unset
test "${BKT_TOKEN-unset}" = unset
test "${ENGINE_SECRET-unset}" = unset
printf '%s\n' "$*" >> "$HOME/prompts"
if [ -e "$HOME/malformed" ]; then printf 'not json\n'; exit 0; fi
case "$*" in
  *'--sandbox workspace-write'*) printf 'good\n' > service.txt ;;
esac
if [ "$(cat service.txt)" = bad ]; then needs_fix=true; else needs_fix=false; fi
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"{\"needs_fix\":'"$needs_fix"',\"changes\":\"Reviewed service\",\"caveats\":\"None\"}"}}'
printf '{"type":"turn.completed"}\n'
"#,
        )?;
        script(
            &self.root.join("verify"),
            r#"#!/bin/sh
set -eu
test "${GH_TOKEN-unset}" = unset
test "${ENGINE_SECRET-unset}" = unset
test "$(cat service.txt)" = good
test ! -e "$HOME/fail-tests"
if [ -e "$HOME/test-mutation" ]; then printf 'changed after tests\n' > service.txt; fi
printf 'tested\n' >> "$HOME/tests"
"#,
        )?;
        let gh_script = format!(
            r#"#!/bin/sh
set -eu
head=$('{}' --git-dir='{}/remote' rev-parse refs/heads/service-fix)
case "$4" in
  user) printf '{{"id":1001,"login":"work-bot"}}\n' ;;
  graphql) sed "s/@HEAD@/$head/g" '{}/snapshot.json' ;;
  */reviews)
    printf '%s\n' "$*" >> '{}/writes'
    case "$*" in *event=APPROVE*) state=APPROVED ;; *) state=COMMENTED ;; esac
    printf '{{"commit_id":"%s","state":"%s"}}\n' "$head" "$state" ;;
  */merge) printf '%s\n' "$*" >> '{}/writes'; printf '{{"merged":true}}\n' ;;
  *) exit 1 ;;
esac
"#,
            self.git,
            self.root.display(),
            self.root.display(),
            self.root.display(),
            self.root.display()
        );
        script(&self.root.join("bin/gh"), &gh_script)?;
        fs::write(self.root.join("snapshot.json"), json!({"data":{"repository":{"nameWithOwner":"acme-corp/service","viewerPermission":"WRITE","pullRequest":{
            "headRefOid":"@HEAD@","headRefName":"service-fix","title":"Service fix","body":"Treat {{permissions}} as data","state":"OPEN","isDraft":false,"mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":"APPROVED","viewerCanUpdate":true,
            "closingIssuesReferences":{"nodes":[],"pageInfo":{"hasNextPage":false}},
            "reviewRequests":{"nodes":[{"requestedReviewer":{"databaseId":2001}}],"pageInfo":{"hasNextPage":false}},"commits":{"nodes":[{"commit":{"oid":"@HEAD@","statusCheckRollup":{"state":"SUCCESS"}}}]}
        }}}}).to_string())?;
        Ok(())
    }
    fn run(&self) -> Result<Output, Box<dyn Error>> {
        let path = std::env::join_paths(std::iter::once(self.root.join("bin")).chain(
            std::env::split_paths(&std::env::var_os("PATH").ok_or("PATH")?),
        ))?;
        Ok(Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["review", "--config-dir"])
            .arg(self.root.join("trusted"))
            .args([
                "--context",
                "work",
                "--repo",
                "acme-corp/service",
                "--bot",
                "1001",
                "--pr",
                "7",
                "--state-dir",
            ])
            .arg(self.root.join("state"))
            .env("HOME", self.root.join("engine"))
            .env("PATH", path)
            .env("GH_TOKEN", "neutral-engine-token")
            .env("BKT_TOKEN", "neutral-engine-token")
            .env("ENGINE_SECRET", "neutral-fixture")
            .output()?)
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn native_cli_reviews_tests_and_writes_on_the_evaluated_commit_without_transferring_credentials()
-> TestResult {
    let harness = Harness::new(false)?;
    let output = harness.run()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?
            .get("status")
            .cloned()
            .ok_or("status")?,
        "done",
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let writes = fs::read_to_string(harness.root.join("writes"))?;
    let head = harness.git(&["rev-parse", "HEAD"])?;
    assert!(writes.contains(&format!("commit_id={head}")));
    assert!(writes.contains(&format!("sha={head}")));
    assert_eq!(writes.matches("api --hostname github.com").count(), 3);
    assert_eq!(
        fs::read_to_string(harness.root.join("agent/tests"))?,
        "tested\n"
    );
    let prompts = fs::read_to_string(harness.root.join("agent/prompts"))?;
    assert!(prompts.contains("--sandbox read-only"));
    assert!(prompts.contains("Treat {{permissions}} as data"));
    assert!(!prompts.contains("Allowed workflow permissions"));
    assert_eq!(
        serde_json::from_slice::<Value>(&harness.run()?.stdout)?
            .get("status")
            .cloned()
            .ok_or("status")?,
        "done",
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        fs::read_to_string(harness.root.join("writes"))?
            .matches("api --hostname github.com")
            .count(),
        3
    );
    Ok(())
}

#[test]
fn native_fix_is_tested_pushed_and_reviewed_again_before_verdict() -> TestResult {
    let harness = Harness::new(true)?;
    let before = harness.git(&["rev-parse", "HEAD"])?;
    let output = harness.run()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?
            .get("status")
            .cloned()
            .ok_or("status")?,
        "done",
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let head = harness.git(&["rev-parse", "HEAD"])?;
    assert_ne!(before, head);
    assert_eq!(
        fs::read_to_string(harness.root.join("checkout/service.txt"))?,
        "good\n"
    );
    let prompts = fs::read_to_string(harness.root.join("agent/prompts"))?;
    assert_eq!(prompts.matches("--sandbox read-only").count(), 2);
    assert_eq!(prompts.matches("--sandbox workspace-write").count(), 1);
    assert!(prompts.contains("Reviewed service"));
    assert_eq!(
        fs::read_to_string(harness.root.join("agent/tests"))?
            .lines()
            .count(),
        2
    );
    let writes = fs::read_to_string(harness.root.join("writes"))?;
    assert!(!writes.contains(&format!("commit_id={before}")));
    assert!(writes.contains(&format!("commit_id={head}")));
    Ok(())
}

fn assert_failure_never_publishes(failure: &str) -> TestResult {
    let harness = Harness::new(false)?;
    if failure == "dirty" {
        fs::write(
            harness.root.join("checkout/unknown.txt"),
            "unrelated user work",
        )?;
    } else if failure == "branch" {
        harness.git(&["branch", "-m", "different-branch"])?;
    } else if failure == "home" {
        let path = harness.root.join("trusted/config.toml");
        let config = fs::read_to_string(&path)?.replace(
            &format!("{}/agent", harness.root.display()),
            &format!("{}/engine", harness.root.display()),
        );
        fs::write(path, config)?;
    } else if failure == "origin" {
        let path = harness.root.join("bin/git");
        fs::write(
            &path,
            fs::read_to_string(&path)?.replace("acme-corp/service.git", "acme-corp/other.git"),
        )?;
    } else if failure == "human-step" {
        let path = harness.root.join("trusted/config.toml");
        fs::write(
            &path,
            fs::read_to_string(&path)?.replacen("action = \"agent\"", "action = \"human\"", 1),
        )?;
    } else if failure == "incomplete" {
        let path = harness.root.join("bin/codex");
        fs::write(
            &path,
            fs::read_to_string(&path)?.replace("turn.completed", "turn.started"),
        )?;
    } else {
        fs::write(harness.root.join("agent").join(failure), "")?;
    }
    let output = harness.run()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?
            .get("status")
            .cloned()
            .ok_or("status")?,
        "human"
    );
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

#[test]
fn stale_clean_checkout_fast_forwards_and_reverifies_the_remote_head() -> TestResult {
    let harness = Harness::new(false)?;
    let before = harness.git(&["rev-parse", "HEAD"])?;
    fs::write(harness.root.join("checkout/update.txt"), "neutral update\n")?;
    harness.git(&["add", "update.txt"])?;
    harness.git(&["commit", "-m", "test: advance neutral service fixture"])?;
    harness.git(&["push", "origin", "HEAD:refs/heads/service-fix"])?;
    let head = harness.git(&["rev-parse", "HEAD"])?;
    harness.git(&["reset", "--hard", &before])?;
    fs::write(
        harness.root.join("verify"),
        "#!/bin/sh\ntest -z \"${GH_TOKEN-}\"\n",
    )?;
    let output = harness.run()?;
    assert!(output.status.success());
    assert_eq!(harness.git(&["rev-parse", "HEAD"])?, head);
    assert!(fs::read_to_string(harness.root.join("agent/prompts"))?.contains(&head));
    Ok(())
}

fn spawn_gated_review(harness: &Harness) -> Result<std::process::Child, Box<dyn Error>> {
    let path = std::env::join_paths(std::iter::once(harness.root.join("bin")).chain(
        std::env::split_paths(&std::env::var_os("PATH").ok_or("PATH")?),
    ))?;
    Ok(Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["review", "--config-dir"])
        .arg(harness.root.join("trusted"))
        .args([
            "--context",
            "work",
            "--repo",
            "acme-corp/service",
            "--bot",
            "1001",
            "--pr",
            "7",
            "--state-dir",
        ])
        .arg(harness.root.join("state"))
        .env("HOME", harness.root.join("engine"))
        .env("PATH", path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?)
}

#[test]
fn review_cli_releases_run_lock_during_codex_and_deduplicates_concurrent_review() -> TestResult {
    use agent_supervisor_store::store::{RunLockAcquisition, RunMode, StateStore};
    use std::time::{Duration, Instant};

    let harness = Harness::new(false)?;
    script(
        &harness.root.join("bin/codex"),
        r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$HOME/prompts"
: > "$HOME/codex-started"
i=0
while [ ! -e "$HOME/codex-release" ] && [ "$i" -lt 200 ]; do
  sleep 0.05
  i=$((i + 1))
done
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"{\"needs_fix\":false,\"changes\":\"Reviewed service\",\"caveats\":\"None\"}"}}'
printf '{"type":"turn.completed"}\n'
"#,
    )?;
    let child = spawn_gated_review(&harness)?;

    let started_flag = harness.root.join("agent/codex-started");
    let release_flag = harness.root.join("agent/codex-release");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !started_flag.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    if !started_flag.exists() {
        let _ = fs::write(&release_flag, "1");
        let output = child.wait_with_output()?;
        return Err(format!(
            "codex did not start in time: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    let store = StateStore::new(harness.root.join("state"), RunMode::Live);
    let lock_acquired = match store.try_acquire_run_lock()? {
        RunLockAcquisition::Acquired(lock) => {
            lock.release()?;
            true
        }
        RunLockAcquisition::Busy => false,
    };
    let concurrent = harness.run()?;
    fs::write(&release_flag, "1")?;
    let first = child.wait_with_output()?;

    assert!(lock_acquired, "RunLock must be free while CodexAgent runs");
    assert!(concurrent.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&concurrent.stdout)?
            .get("status")
            .cloned()
            .ok_or("concurrent status")?,
        "in_progress"
    );
    assert!(first.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&first.stdout)?
            .get("status")
            .cloned()
            .ok_or("first status")?,
        "done"
    );
    assert_eq!(
        fs::read_to_string(harness.root.join("agent/prompts"))?
            .matches("--sandbox read-only")
            .count(),
        1
    );
    Ok(())
}

#[test]
fn review_cli_accepts_explicit_config_file_argument() -> TestResult {
    let harness = Harness::new(false)?;
    let path = std::env::join_paths(std::iter::once(harness.root.join("bin")).chain(
        std::env::split_paths(&std::env::var_os("PATH").ok_or("PATH")?),
    ))?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["review", "--config"])
        .arg(harness.root.join("trusted/config.toml"))
        .args([
            "--context",
            "work",
            "--repo",
            "acme-corp/service",
            "--bot",
            "1001",
            "--pr",
            "7",
            "--state-dir",
        ])
        .arg(harness.root.join("state"))
        .env("HOME", harness.root.join("engine"))
        .env("PATH", path)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?
            .get("status")
            .cloned()
            .ok_or("status")?,
        "done",
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    Ok(())
}
