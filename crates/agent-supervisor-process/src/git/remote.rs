const FORGE_HOSTS: [(&str, bool); 2] = [("github.com", true), ("bitbucket.org", false)];

#[must_use]
pub fn github_repository(remote: &str) -> Option<&str> {
    let remote = remote.trim();
    let repository = remote
        .strip_prefix("git@github.com:")
        .or_else(|| remote.strip_prefix("https://github.com/"))
        .or_else(|| remote.strip_prefix("ssh://git@github.com/"))?;
    Some(repository.strip_suffix(".git").unwrap_or(repository))
}

#[must_use]
pub fn bitbucket_repository(remote: &str) -> Option<&str> {
    let remote = remote.trim();
    let repository = strip_forge_remote(remote, "bitbucket.org")?;
    let repository = normalize_two_segment_repo(repository)?;
    repository
        .split('/')
        .all(|segment| !segment.is_empty())
        .then_some(repository)
}

pub(crate) fn parse_forge_remote(remote: &str) -> Option<(&str, bool)> {
    let remote = remote.trim();
    let (path, is_github) = FORGE_HOSTS
        .into_iter()
        .find_map(|(host, is_github)| Some((strip_forge_remote(remote, host)?, is_github)))?;
    Some((normalize_two_segment_repo(path)?, is_github))
}

fn normalize_two_segment_repo(path: &str) -> Option<&str> {
    let repo = path.trim_end_matches('/');
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    (repo.split('/').count() == 2).then_some(repo)
}

fn strip_forge_remote<'a>(remote: &'a str, host: &str) -> Option<&'a str> {
    if let Some(rest) = remote.strip_prefix("git@") {
        let (found_host, path) = rest.split_once(':')?;
        return (found_host == host).then_some(path);
    }
    if let Some(rest) = remote.strip_prefix("ssh://git@") {
        let (found_host, path) = rest.split_once('/')?;
        return (found_host == host).then_some(path);
    }
    strip_https_host(remote, host)
}

fn strip_https_host<'a>(remote: &'a str, host: &str) -> Option<&'a str> {
    let rest = remote.strip_prefix("https://")?;
    let (authority, path) = rest.split_once('/')?;
    if authority == host {
        return Some(path);
    }
    let (userinfo, actual_host) = authority.rsplit_once('@')?;
    (!userinfo.is_empty() && actual_host == host).then_some(path)
}

pub(super) fn parse_porcelain_worktree_entries(
    raw: &str,
) -> impl Iterator<Item = Option<(&str, std::str::Split<'_, char>)>> {
    raw.split("\0\0")
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let mut fields = entry.split('\0');
            let path = fields.next()?.strip_prefix("worktree ")?;
            Some((path, fields))
        })
}
