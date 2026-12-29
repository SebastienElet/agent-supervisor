use std::{
    env,
    error::Error,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use crate::support::write_executable;

pub(crate) fn bitbucket_cloud_discovery_responses() -> Result<Value, Box<dyn Error>> {
    let original: Value = serde_json::from_str(
        &include_str!("../fixtures/bitbucket_cloud.json").replace("acme/", "acme-corp/"),
    )?;
    let mut responses = original.as_object().ok_or("fixture object")?.clone();
    for (path, response) in original.as_object().ok_or("fixture object")? {
        responses.insert(path.replace("/service/", "/web/"), response.clone());
    }
    responses.insert("/user".into(), json!({"uuid":"{user-id}"}));
    responses.insert(
        "/user/workspaces?pagelen=100".into(),
        json!({"values":[{"workspace":{"slug":"acme-corp"}}]}),
    );
    responses.insert(
        "/workspaces/acme-corp/pullrequests/%7Buser-id%7D?state=OPEN&pagelen=50".into(),
        json!({"values":[
            {"state":"OPEN","author":{"uuid":"{user-id}"},"destination":{"repository":{"full_name":"acme-corp/service"}}},
            {"state":"OPEN","author":{"uuid":"{user-id}"},"destination":{"repository":{"full_name":"acme-corp/service"}}},
            {"state":"OPEN","author":{"uuid":"{user-id}"},"destination":{"repository":{"full_name":"acme-corp/web"}}}
        ]}),
    );
    Ok(Value::Object(responses))
}

pub(crate) struct StandardFakeTools {
    pub gh_file: PathBuf,
    pub cursor_usage_file: PathBuf,
    pub path_env: String,
}

pub(crate) fn prepended_path(bin_dir: &Path) -> String {
    format!(
        "{}:{}",
        bin_dir.display(),
        env::var("PATH").unwrap_or_default()
    )
}

pub(crate) fn write_executable_in(
    dir: &Path,
    name: &str,
    script: &str,
) -> Result<PathBuf, Box<dyn Error>> {
    let path = dir.join(name);
    write_executable(&path, script)?;
    Ok(path)
}

pub(crate) fn strip_github_issues(raw_fixture: &str) -> Result<String, Box<dyn Error>> {
    let mut gh: Value = serde_json::from_str(raw_fixture)?;
    for repository in gh
        .get_mut("data")
        .and_then(Value::as_object_mut)
        .ok_or("gh data")?
        .values_mut()
    {
        if let Some(repository) = repository.as_object_mut() {
            repository.remove("issues");
        }
    }
    Ok(serde_json::to_string(&gh)?)
}

pub(crate) fn write_fake_herdr(
    root: &Path,
    bin_dir: &Path,
    snapshot_json: &str,
) -> Result<PathBuf, Box<dyn Error>> {
    let herdr_file = root.join("herdr.json");
    fs::write(&herdr_file, snapshot_json)?;
    write_executable(
        &bin_dir.join("herdr"),
        &format!("#!/bin/sh\ncat '{}'\n", herdr_file.display()),
    )?;
    Ok(herdr_file)
}

pub(crate) fn write_fake_gh(
    root: &Path,
    bin_dir: &Path,
    graphql_json: &str,
    call_log: Option<&Path>,
) -> Result<PathBuf, Box<dyn Error>> {
    let gh_file = root.join("gh.json");
    fs::write(&gh_file, graphql_json)?;
    let log_line = call_log.map_or_else(String::new, |log| {
        format!("printf '%s\\n' \"$*\" >> '{}'\n", log.display())
    });
    write_executable(
        &bin_dir.join("gh"),
        &format!(
            "#!/bin/sh\n{log_line}cat > /dev/null\nprintf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\ncat '{}'\n",
            gh_file.display()
        ),
    )?;
    Ok(gh_file)
}

pub(crate) fn write_fake_codexbar(
    root: &Path,
    bin_dir: &Path,
    codex_usage: &str,
    codex_guard: &str,
    cursor_usage: Option<&str>,
) -> Result<PathBuf, Box<dyn Error>> {
    let codex_usage_file = root.join("codex_usage.json");
    let codex_guard_file = root.join("codex_guard.json");
    let cursor_usage_file = root.join("cursor_usage.json");
    fs::write(&codex_usage_file, codex_usage)?;
    fs::write(&codex_guard_file, codex_guard)?;
    if let Some(cursor) = cursor_usage {
        fs::write(&cursor_usage_file, cursor)?;
    }

    let cursor_branch = if cursor_usage.is_some() {
        format!(
            "if [ \"$1\" = \"usage\" ] && [ \"$3\" = \"cursor\" ]; then\n  if [ ! -f '{0}' ]; then exit 1; fi\n  cat '{0}'\n  exit 0\nfi\n",
            cursor_usage_file.display()
        )
    } else {
        String::new()
    };

    write_executable(
        &bin_dir.join("codexbar"),
        &format!(
            "#!/bin/sh\n{cursor_branch}if [ \"$1\" = \"usage\" ]; then cat '{}'; exit 0; fi\nif [ \"$1\" = \"guard\" ]; then cat '{}'; exit 0; fi\nexit 1\n",
            codex_usage_file.display(),
            codex_guard_file.display()
        ),
    )?;
    Ok(cursor_usage_file)
}

pub(crate) fn write_fake_linear(
    root: &Path,
    bin_dir: &Path,
    response_json: &str,
    record_vars: bool,
) -> Result<PathBuf, Box<dyn Error>> {
    let payload = root.join("linear.json");
    fs::write(&payload, response_json)?;
    let script = if record_vars {
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$4\" > '{}/linear-variables.json'\nprintf '%s\\n' \"$*\" > '{}/linear-call'\ncat '{}'\n",
            root.display(),
            root.display(),
            payload.display()
        )
    } else {
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}/linear-calls'\ncat '{}'\n",
            root.display(),
            payload.display()
        )
    };
    write_executable(&bin_dir.join("linear"), &script)?;
    Ok(payload)
}

pub(crate) fn write_fake_bkt(
    root: &Path,
    bin_dir: &Path,
    responses: &Value,
    call_log_name: &str,
) -> Result<(), Box<dyn Error>> {
    let mut script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}/{call_log_name}'\ncase \"$2\" in\n",
        root.display()
    );
    for (index, (path, response)) in responses
        .as_object()
        .ok_or("bitbucket responses object")?
        .iter()
        .enumerate()
    {
        let file = root.join(format!("bkt-response-{index}.json"));
        fs::write(&file, response.to_string())?;
        writeln!(script, "'{path}') cat '{}' ;;", file.display())?;
    }
    script.push_str("*) exit 1 ;;\nesac\n");
    write_executable(&bin_dir.join("bkt"), &script)?;
    Ok(())
}

pub(crate) fn write_standard_fake_tools(
    root: &Path,
    bin_dir: &Path,
    strip_issues: bool,
    cursor_usage: Option<&str>,
) -> Result<StandardFakeTools, Box<dyn Error>> {
    fs::create_dir_all(bin_dir)?;
    write_fake_herdr(
        root,
        bin_dir,
        include_str!("../fixtures/herdr/snapshot_no_agents.json"),
    )?;
    let raw_gh = include_str!("../fixtures/github_graphql_complete.json");
    let gh_payload = if strip_issues {
        strip_github_issues(raw_gh)?
    } else {
        raw_gh.to_owned()
    };
    let gh_file = write_fake_gh(root, bin_dir, &gh_payload, None)?;
    let cursor_usage_file = write_fake_codexbar(
        root,
        bin_dir,
        include_str!("../fixtures/codexbar/codex_usage_ok.json"),
        include_str!("../fixtures/codexbar/codex_guard_ok.json"),
        cursor_usage,
    )?;
    Ok(StandardFakeTools {
        gh_file,
        cursor_usage_file,
        path_env: prepended_path(bin_dir),
    })
}
