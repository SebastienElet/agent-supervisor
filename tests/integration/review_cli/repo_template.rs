use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

use super::harness::{TestResult, checked};

pub(super) struct CleanRepoTemplate {
    pub git: String,
    pub origin_placeholder: String,
    pub files: Vec<(PathBuf, Vec<u8>)>,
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

pub(super) fn init_service_repo(
    git: &str,
    root: &Path,
    content: &str,
) -> Result<String, Box<dyn Error>> {
    let checkout = root.join("checkout");
    let run_git = |args: &[&str]| checked(Command::new(git).arg("-C").arg(&checkout).args(args));
    run_git(&["init", "-b", "service-fix"])?;
    run_git(&["config", "user.name", "work-bot"])?;
    run_git(&["config", "user.email", "work-bot@example.invalid"])?;
    fs::write(checkout.join("service.txt"), content)?;
    run_git(&["add", "service.txt"])?;
    run_git(&["commit", "-m", "test: create neutral service fixture"])?;
    checked(
        Command::new(git)
            .args(["init", "--bare"])
            .arg(root.join("remote")),
    )?;
    let remote_url = root.join("remote").to_string_lossy().into_owned();
    run_git(&["remote", "add", "origin", &remote_url])?;
    run_git(&["push", "origin", "HEAD:refs/heads/service-fix"])?;
    Ok(remote_url)
}

pub(super) fn clean_repo_template() -> Result<&'static CleanRepoTemplate, Box<dyn Error>> {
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
            let remote_url = init_service_repo(&git, &root, "good\n")?;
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
