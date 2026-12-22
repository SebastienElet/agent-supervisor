mod git;

use std::{path::PathBuf, process::Command, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{
    state::{AdapterId, CommitSha, Forge, PullRequestNumber, RepositoryId, Timestamp},
    store::{MachineState, RunLock, RunMode},
};

use git::{Commands, github_repository};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupEvent {
    pub at: Timestamp,
    pub outcome: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupRecord {
    pub repository: RepositoryId,
    pub number: PullRequestNumber,
    target: Option<Target>,
    complete: bool,
    pub events: Vec<CleanupEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Target {
    root: PathBuf,
    remote: String,
    checkout: PathBuf,
    workspace: String,
    branch: String,
    head: CommitSha,
    merge: CommitSha,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    state: String,
    base_ref_name: String,
    head_ref_name: String,
    head_ref_oid: CommitSha,
    is_cross_repository: bool,
    merge_commit: Option<MergeCommit>,
}

#[derive(Deserialize)]
struct MergeCommit {
    oid: CommitSha,
}

#[derive(Deserialize)]
struct Workspace {
    #[serde(rename = "workspace_id")]
    id: crate::herdr::HerdrId,
    agent_status: crate::herdr::AgentStatus,
    worktree: Option<WorkspaceWorktree>,
}

#[derive(Deserialize)]
struct WorkspaceWorktree {
    checkout_path: PathBuf,
    is_linked_worktree: bool,
}

#[derive(Deserialize)]
struct WorkspaceResponse {
    result: WorkspaceList,
}

#[derive(Deserialize)]
struct WorkspaceList {
    workspaces: Vec<Workspace>,
}

pub struct CleanupConfig {
    pub repositories: Vec<String>,
    pub timeout: Duration,
}

pub fn track(state: &mut MachineState, config: &CleanupConfig) {
    let keys: Vec<_> = state
        .adapter_memory(AdapterId::Github)
        .into_iter()
        .flat_map(crate::store::AdapterMemory::pull_requests)
        .filter(|pr| {
            pr.forge() == Forge::Github
                && config
                    .repositories
                    .iter()
                    .any(|repo| repo.eq_ignore_ascii_case(pr.repository().as_str()))
        })
        .map(|pr| (pr.repository().clone(), pr.number()))
        .collect();
    for (repository, number) in keys {
        if !state
            .cleanups()
            .iter()
            .any(|record| record.repository == repository && record.number == number)
        {
            state.cleanups_mut().push(CleanupRecord {
                repository,
                number,
                target: None,
                complete: false,
                events: Vec::new(),
            });
        }
    }
}

pub fn run(
    lock: &RunLock,
    state: &mut MachineState,
    config: &CleanupConfig,
) -> Result<(), crate::run::RunError> {
    if state.mode() == RunMode::DryRun {
        return Ok(());
    }
    let commands = Commands {
        timeout: config.timeout,
    };
    for index in 0..state.cleanups().len() {
        let Some(mut record) = state.cleanups().get(index).cloned() else {
            continue;
        };
        if record.complete
            || !config
                .repositories
                .iter()
                .any(|repo| repo.eq_ignore_ascii_case(record.repository.as_str()))
        {
            continue;
        }
        if state.adapter(AdapterId::Github).is_some_and(|adapter| {
            adapter.pull_requests().iter().any(|pr| {
                pr.repository() == &record.repository
                    && pr.number() == record.number
                    && pr.state() == crate::state::PullRequestState::Open
            })
        }) {
            continue;
        }
        let now = state.updated_at().clone();
        let mut persist =
            |record: &CleanupRecord| {
                let slot = state.cleanups_mut().get_mut(index).ok_or(
                    crate::run::RunError::InvalidConfig {
                        reason: "cleanup record disappeared",
                    },
                )?;
                slot.clone_from(record);
                lock.save_state(state).map_err(crate::run::RunError::Store)
            };
        if let Err(reason) = attempt(&commands, &mut record, &now, &mut persist)? {
            record.event(&now, &format!("skipped:{reason}"));
        }
        persist(&record)?;
    }
    Ok(())
}

impl CleanupRecord {
    pub(crate) fn confirmed_merge(&self) -> Option<crate::state::PullRequestKey> {
        self.target.as_ref().map(|_| {
            crate::state::PullRequestKey::new(Forge::Github, self.repository.clone(), self.number)
        })
    }

    fn event(&mut self, now: &Timestamp, outcome: &str) {
        if !self.events.iter().any(|event| event.outcome == outcome) {
            self.events.push(CleanupEvent {
                at: now.clone(),
                outcome: outcome.to_owned(),
            });
        }
    }
}

fn workspaces(commands: &Commands) -> Result<Vec<Workspace>, String> {
    let raw = commands.checked(Command::new("herdr").args(["workspace", "list"]))?;
    let response: WorkspaceResponse =
        serde_json::from_str(&raw).map_err(|_| "invalid_workspace_list")?;
    Ok(response.result.workspaces)
}

fn discover(commands: &Commands, record: &CleanupRecord) -> Result<Option<Target>, String> {
    let raw = commands.checked(Command::new("gh").args([
        "pr",
        "view",
        &record.number.to_string(),
        "--repo",
        record.repository.as_str(),
        "--json",
        "state,baseRefName,headRefName,headRefOid,isCrossRepository,mergeCommit",
    ]))?;
    let pr: PullRequest = serde_json::from_str(&raw).map_err(|_| "invalid_pull_request")?;
    match pr.state.as_str() {
        "MERGED" => {}
        "OPEN" | "CLOSED" => return Ok(None),
        _ => return Err("invalid_pull_request".to_owned()),
    }
    if pr.base_ref_name != "main" || pr.is_cross_repository || pr.head_ref_name == "main" {
        return Err("unsupported_pull_request".to_owned());
    }
    let merge = pr.merge_commit.ok_or("missing_merge_commit")?.oid;
    let mut matches = Vec::new();
    for workspace in workspaces(commands)? {
        let Some(worktree) = workspace.worktree else {
            continue;
        };
        if !worktree.is_linked_worktree || !worktree.checkout_path.is_absolute() {
            continue;
        }
        let path = worktree
            .checkout_path
            .canonicalize()
            .map_err(|_| "checkout_unavailable")?;
        let remote = commands.read(&path, &["config", "--local", "--get", "remote.origin.url"])?;
        if !github_repository(&remote)
            .is_some_and(|repo| repo.eq_ignore_ascii_case(record.repository.as_str()))
        {
            continue;
        }
        let trees = commands.worktrees(&path)?;
        let Some(tree) = trees.iter().find(|tree| {
            tree.path.canonicalize().ok().as_ref() == Some(&path)
                && tree.branch.as_deref() == Some(&pr.head_ref_name)
        }) else {
            continue;
        };
        let root = trees
            .first()
            .ok_or("missing_primary_checkout")?
            .path
            .canonicalize()
            .map_err(|_| "primary_checkout_unavailable")?;
        if root == path {
            return Err("primary_checkout".to_owned());
        }
        matches.push(Target {
            root,
            remote: remote.trim().to_owned(),
            checkout: tree.path.clone(),
            workspace: workspace.id.to_string(),
            branch: pr.head_ref_name.clone(),
            head: pr.head_ref_oid.clone(),
            merge: merge.clone(),
        });
    }
    match matches.len() {
        1 => Ok(matches.pop()),
        0 => Err("workspace_not_found".to_owned()),
        _ => Err("ambiguous_workspace".to_owned()),
    }
}

fn attempt(
    commands: &Commands,
    record: &mut CleanupRecord,
    now: &Timestamp,
    persist: &mut impl FnMut(&CleanupRecord) -> Result<(), crate::run::RunError>,
) -> Result<Result<(), String>, crate::run::RunError> {
    if record.target.is_none() {
        match discover(commands, record) {
            Ok(Some(target)) => {
                record.target = Some(target);
                persist(record)?;
            }
            Ok(None) => return Ok(Ok(())),
            Err(reason) => return Ok(Err(reason)),
        }
    }
    let Some(target) = record.target.clone() else {
        return Ok(Err("missing_target".to_owned()));
    };
    let result = prepare(commands, record, &target);
    if let Err(reason) = result {
        return Ok(Err(reason));
    }
    if target.checkout.exists() {
        let output = commands.execute(Command::new("herdr").args([
            "worktree",
            "remove",
            "--workspace",
            &target.workspace,
        ]));
        match output {
            Ok(output)
                if output.exit_code == Some(0)
                    && serde_json::from_str::<serde_json::Value>(&output.stdout).is_ok_and(
                        |value| {
                            value
                                .pointer("/result/type")
                                .and_then(serde_json::Value::as_str)
                                == Some("worktree_removed")
                        },
                    ) => {}
            _ => return Ok(Err("worktree_removal_failed".to_owned())),
        }
    }
    match commands.worktrees(&target.root) {
        Ok(trees)
            if !target.checkout.exists()
                && !trees.iter().any(|tree| tree.path == target.checkout) => {}
        _ => return Ok(Err("worktree_removal_unconfirmed".to_owned())),
    }
    record.event(now, "workspace_worktree_removed");
    persist(record)?;
    match commands.branch_tip(&target.root, &target.branch) {
        Ok(Some(tip)) => {
            if tip != target.head.as_str() {
                return Ok(Err("branch_changed".to_owned()));
            }
            if let Err(reason) =
                commands.write(&target.root, &["branch", "-D", "--", &target.branch])
            {
                return Ok(Err(reason));
            }
        }
        Ok(None) => {}
        Err(reason) => return Ok(Err(reason)),
    }
    record.event(now, "local_branch_deleted");
    persist(record)?;
    if let Err(reason) = delete_remote(commands, &target) {
        return Ok(Err(reason));
    }
    record.event(now, "remote_branch_deleted");
    record.complete = true;
    Ok(Ok(()))
}

fn prepare(commands: &Commands, record: &CleanupRecord, target: &Target) -> Result<(), String> {
    let remote = commands.read(
        &target.root,
        &["config", "--local", "--get", "remote.origin.url"],
    )?;
    if remote.trim() != target.remote
        || !github_repository(&remote)
            .is_some_and(|repo| repo.eq_ignore_ascii_case(record.repository.as_str()))
    {
        return Err("repository_changed".to_owned());
    }
    commands.write(
        &target.root,
        &[
            "fetch",
            "--no-tags",
            "origin",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    )?;
    let main = commands.read(
        &target.root,
        &["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"],
    )?;
    let main = main.trim();
    if !commands.ancestor(&target.root, target.merge.as_str(), main)? {
        return Err("merge_not_on_main".to_owned());
    }
    if let Some(tip) = commands.branch_tip(&target.root, &target.branch)? {
        if tip != target.head.as_str() {
            return Err("branch_changed".to_owned());
        }
        if !commands.safe_to_delete(&target.root, &tip, main)? {
            return Err("branch_differs_from_main".to_owned());
        }
    }
    let trees = commands.worktrees(&target.root)?;
    if let Some(tree) = trees.iter().find(|tree| tree.path == target.checkout) {
        if tree.locked {
            return Err("worktree_locked".to_owned());
        }
        if tree.branch.as_deref() != Some(&target.branch) {
            return Err("checkout_branch_changed".to_owned());
        }
        let checkout = target
            .checkout
            .canonicalize()
            .map_err(|_| "checkout_unavailable")?;
        let common_args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        if commands.read(&target.checkout, &common_args)?
            != commands.read(&target.root, &common_args)?
        {
            return Err("foreign_checkout".to_owned());
        }
        let status = commands.read(
            &target.checkout,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
        )?;
        if !status.is_empty() {
            return Err("dirty_worktree".to_owned());
        }
        let matches: Vec<_> = workspaces(commands)?
            .into_iter()
            .filter(|workspace| {
                workspace.worktree.as_ref().is_some_and(|tree| {
                    tree.checkout_path.canonicalize().ok().as_ref() == Some(&checkout)
                })
            })
            .collect();
        let workspace = match matches.as_slice() {
            [workspace] if workspace.id.as_str() == target.workspace => workspace,
            _ => return Err("workspace_changed".to_owned()),
        };
        if workspace.agent_status == crate::herdr::AgentStatus::Working {
            return Err("agent_working".to_owned());
        }
    } else if target.checkout.exists() {
        return Err("foreign_checkout".to_owned());
    }
    Ok(())
}

fn delete_remote(commands: &Commands, target: &Target) -> Result<(), String> {
    let reference = format!("refs/heads/{}", target.branch);
    let raw = commands.read(
        &target.root,
        &["ls-remote", "--heads", "origin", &reference],
    )?;
    if raw.is_empty() {
        return Ok(());
    }
    if raw.trim() != format!("{}\t{reference}", target.head) {
        return Err("remote_branch_changed".to_owned());
    }
    commands.write(
        &target.root,
        &[
            "push",
            &format!("--force-with-lease={reference}:{}", target.head),
            &target.remote,
            &format!(":{reference}"),
        ],
    )
}
