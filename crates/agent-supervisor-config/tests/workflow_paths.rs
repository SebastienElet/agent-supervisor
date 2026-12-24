mod workflow_support;

use std::{error::Error, fs};

use workflow_support::{BASE, Harness, SOURCES};

#[test]
fn rejects_config_in_normal_and_linked_worktrees() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    fs::create_dir(harness.0.join(".git"))?;
    harness.rejects("outside worktrees")?;
    fs::remove_dir(harness.0.join(".git"))?;
    fs::write(harness.0.join(".git"), "gitdir: /nonexistent-git-directory")?;
    harness.rejects("outside worktrees")?;
    Ok(())
}

#[test]
fn rejects_config_in_declared_analyzed_tree_without_git_marker() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let replaced = SOURCES.replace(
        "[contexts.work.github]\nrepos = [\"acme-corp/api\", \"acme-corp/web\"]\nbots = [\"work-bot\"]",
        &format!(
            "[contexts.work.github]\nrepos = [\"acme-corp/api\", \"acme-corp/web\"]\nbots = [\"work-bot\"]\nworktrees = [\"{}\"]",
            harness.0.display()
        ),
    );
    fs::write(harness.0.join("sources.toml"), replaced)?;
    harness.rejects("outside analyzed worktrees")?;
    Ok(())
}

#[test]
fn rejects_prompt_inside_declared_nested_analyzed_tree() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let replaced = SOURCES.replace(
        "[contexts.work.github]\nrepos = [\"acme-corp/api\", \"acme-corp/web\"]\nbots = [\"work-bot\"]",
        &format!(
            "[contexts.work.github]\nrepos = [\"acme-corp/api\", \"acme-corp/web\"]\nbots = [\"work-bot\"]\nworktrees = [\"{}\"]",
            harness.0.join("prompts").display()
        ),
    );
    fs::write(harness.0.join("sources.toml"), replaced)?;
    harness.rejects("inside analyzed worktree")?;
    Ok(())
}

#[test]
fn rejects_absolute_parent_and_non_markdown_prompt_paths() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    for (path, message) in [
        ("../start.md", "invalid trusted relative path"),
        ("/start.md", "invalid trusted relative path"),
        ("prompts/start.txt", "Markdown"),
    ] {
        harness.write(&BASE.replace("prompts/start.md", path))?;
        harness.rejects(message)?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_leaf_and_ancestor_symlink_escapes() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::symlink;
    let harness = Harness::new()?;
    let outside = Harness::new()?;
    fs::remove_file(harness.0.join("prompts/start.md"))?;
    symlink(
        outside.0.join("prompts/start.md"),
        harness.0.join("prompts/start.md"),
    )?;
    harness.rejects("escapes trusted config directory")?;
    fs::remove_file(harness.0.join("prompts/start.md"))?;
    fs::remove_dir_all(harness.0.join("prompts"))?;
    symlink(outside.0.join("prompts"), harness.0.join("prompts"))?;
    harness.rejects("escapes trusted config directory")?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn resolves_config_symlink_before_checking_worktree_boundary() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::symlink;
    let harness = Harness::new()?;
    let worktree = Harness::new()?;
    fs::write(
        worktree.0.join(".git"),
        "gitdir: /nonexistent-git-directory",
    )?;
    let link = harness.0.join("linked-config");
    symlink(&worktree.0, &link)?;
    assert!(agent_supervisor_config::WorkflowConfig::load(&link).is_err());
    Ok(())
}

#[test]
fn rejects_missing_unreadable_legacy_json_or_malformed_files() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    fs::write(harness.0.join("sources.toml"), "[broken")?;
    harness.rejects("sources.toml")?;
    fs::write(harness.0.join("sources.toml"), SOURCES)?;
    harness.write("version = [")?;
    harness.rejects("workflows.toml")?;
    harness.write(BASE)?;
    fs::remove_file(harness.0.join("sources.toml"))?;
    harness.rejects("cannot read")?;
    fs::write(harness.0.join("sources.json"), "{}")?;
    harness.rejects("legacy sources.json")?;
    fs::remove_file(harness.0.join("sources.json"))?;
    fs::write(harness.0.join("sources.toml"), SOURCES)?;
    fs::remove_file(harness.0.join("workflows.toml"))?;
    harness.rejects("cannot read")?;
    fs::create_dir(harness.0.join("workflows.toml"))?;
    harness.rejects("cannot read")?;
    Ok(())
}
