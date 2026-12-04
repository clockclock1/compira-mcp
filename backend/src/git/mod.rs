use git2::{DiffOptions, FetchOptions, ObjectType, Oid, Repository};
use std::path::Path;

pub fn clone_or_pull(repo_url: &str, branch: &str, local_path: &Path) -> anyhow::Result<()> {
    // create_library may mkdir an empty folder — only pull when it's a real git repo
    let is_repo = local_path.join(".git").is_dir() || Repository::open(local_path).is_ok();
    if is_repo {
        pull(local_path, branch)
    } else {
        if local_path.exists() {
            std::fs::remove_dir_all(local_path)?;
        }
        clone(repo_url, branch, local_path)
    }
}

/// Branches we fall back to when the requested branch does not exist upstream.
const FALLBACK_BRANCHES: &[&str] = &["main", "master", "dev", "develop", "next", "v4"];

/// List the remote's branch names without cloning, plus the remote default
/// branch (`HEAD` symbolic ref) when the server advertises it.
pub fn remote_branches(repo_url: &str) -> anyhow::Result<(Vec<String>, Option<String>)> {
    let mut callbacks = git2::RemoteCallbacks::new();
    callbacks.credentials(|_url, username, allowed| {
        if allowed.contains(git2::CredentialType::SSH_KEY) {
            git2::Cred::ssh_key_from_agent(username.unwrap_or("git"))
        } else {
            git2::Cred::default()
        }
    });
    let mut conn = git2::Remote::create_detached(repo_url)?;
    conn.connect_auth(git2::Direction::Fetch, Some(callbacks), None)?;
    let list = conn.list()?;
    let mut branches = Vec::new();
    for head in list.iter() {
        if let Some(branch) = head.name().strip_prefix("refs/heads/") {
            branches.push(branch.to_string());
        }
    }
    let default_branch = conn
        .default_branch()
        .ok()
        .and_then(|buf| buf.as_str().map(|s| s.to_string()))
        .and_then(|name| name.strip_prefix("refs/heads/").map(|s| s.to_string()))
        .filter(|name| branches.iter().any(|b| b == name));
    Ok((branches, default_branch))
}

/// Resolve the branch to clone: the requested one when it exists upstream,
/// otherwise the remote default, then well-known names, then the first
/// advertised branch so an unknown default (e.g. `trunk`) still works.
pub fn resolve_branch(repo_url: &str, requested: &str) -> Option<String> {
    let requested = requested.trim();
    let (branches, default_branch) = match remote_branches(repo_url) {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!("Could not list branches for {repo_url}: {e}");
            return None;
        }
    };
    if !requested.is_empty() && branches.iter().any(|b| b == requested) {
        return Some(requested.to_string());
    }
    if let Some(default_branch) = default_branch {
        return Some(default_branch);
    }
    for candidate in FALLBACK_BRANCHES {
        if branches.iter().any(|b| b == candidate) {
            return Some((*candidate).to_string());
        }
    }
    if requested.is_empty() {
        branches.into_iter().next()
    } else {
        tracing::warn!(
            "Branch {requested} not found for {repo_url}; available: [{}]",
            branches.join(",")
        );
        None
    }
}

/// Try the preferred branch, then validated fallbacks. Returns the branch that
/// actually matched so the caller can persist it.
pub fn clone_or_pull_try_branches(
    repo_url: &str,
    preferred_branch: &str,
    local_path: &Path,
) -> anyhow::Result<String> {
    let mut tried = Vec::new();
    let mut branches = Vec::new();
    match remote_branches(repo_url) {
        Ok((available, default_branch)) => {
            let preferred = preferred_branch.trim();
            if !preferred.is_empty() && available.iter().any(|b| b == preferred) {
                branches.push(preferred.to_string());
            }
            if let Some(default_branch) = default_branch {
                if !branches.contains(&default_branch) {
                    branches.push(default_branch);
                }
            }
            for candidate in FALLBACK_BRANCHES {
                if available.iter().any(|b| b == candidate)
                    && !branches.iter().any(|b| b == candidate)
                {
                    branches.push((*candidate).to_string());
                }
            }
        }
        Err(e) => {
            tracing::warn!("Could not list branches for {repo_url}: {e}; probing blindly");
            branches.push(preferred_branch.to_string());
            for candidate in FALLBACK_BRANCHES {
                if !branches.iter().any(|b| b == candidate) {
                    branches.push((*candidate).to_string());
                }
            }
        }
    }
    if branches.is_empty() {
        anyhow::bail!("no usable branch found for {repo_url}");
    }
    let mut last_err = None;
    for branch in branches {
        tried.push(branch.clone());
        match clone_or_pull(repo_url, &branch, local_path) {
            Ok(()) => return Ok(branch),
            Err(e) => {
                tracing::warn!("clone/pull {repo_url}@{branch} failed: {e}");
                last_err = Some(e);
                if local_path.exists() {
                    let _ = std::fs::remove_dir_all(local_path);
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("clone failed")))
        .map_err(|e| anyhow::anyhow!("clone failed for branches [{}]: {e}", tried.join(",")))
}

fn clone(repo_url: &str, branch: &str, local_path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = local_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut builder = git2::build::RepoBuilder::new();
    builder.branch(branch);
    builder.clone(repo_url, local_path)?;
    Ok(())
}

fn pull(local_path: &Path, branch: &str) -> anyhow::Result<()> {
    let repo = Repository::open(local_path)?;
    let mut remote = repo.find_remote("origin")?;

    let mut fo = FetchOptions::new();
    fo.remote_callbacks(git2::RemoteCallbacks::new());
    remote.fetch(&[branch], Some(&mut fo), None)?;

    let fetch_head = repo.find_reference("FETCH_HEAD")?;
    let annotated = repo.reference_to_annotated_commit(&fetch_head)?;
    let (analysis, _) = repo.merge_analysis(&[&annotated])?;

    if analysis.is_up_to_date() {
        return Ok(());
    }

    if analysis.is_fast_forward() {
        let refname = format!("refs/heads/{branch}");
        let mut reference = repo.find_reference(&refname)?;
        reference.set_target(annotated.id(), "Fast-forward")?;
        repo.set_head(&refname)?;
        repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))?;
    } else {
        repo.merge(&[&annotated], None, None)?;
        repo.cleanup_state()?;
    }

    Ok(())
}

pub fn head_commit(local_path: &Path) -> anyhow::Result<String> {
    let repo = Repository::open(local_path)?;
    let oid = repo.head()?.peel_to_commit().map(|c| c.id()).or_else(|_| {
        repo.revparse_single("HEAD")
            .and_then(|o| o.peel(ObjectType::Commit).map(|c| c.id()))
    })?;
    Ok(oid.to_string())
}

/// Diff `from_commit..HEAD` and return changed + deleted paths (repo-relative, `/` separators).
pub fn changed_paths_since(
    local_path: &Path,
    from_commit: &str,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let repo = Repository::open(local_path)?;
    let old_oid = Oid::from_str(from_commit)
        .map_err(|e| anyhow::anyhow!("invalid synced commit {from_commit}: {e}"))?;
    let old_tree = repo.find_commit(old_oid)?.tree()?;
    let new_tree = repo.head()?.peel_to_tree()?;

    let mut opts = DiffOptions::new();
    opts.include_untracked(false);
    let diff = repo.diff_tree_to_tree(Some(&old_tree), Some(&new_tree), Some(&mut opts))?;

    let mut changed = Vec::new();
    let mut deleted = Vec::new();
    diff.foreach(
        &mut |delta, _| {
            let status = delta.status();
            match status {
                git2::Delta::Deleted => {
                    if let Some(path) = delta.old_file().path() {
                        deleted.push(path.to_string_lossy().replace('\\', "/"));
                    }
                }
                git2::Delta::Added
                | git2::Delta::Modified
                | git2::Delta::Renamed
                | git2::Delta::Copied
                | git2::Delta::Typechange => {
                    if let Some(path) = delta.new_file().path().or_else(|| delta.old_file().path())
                    {
                        changed.push(path.to_string_lossy().replace('\\', "/"));
                    }
                    if status == git2::Delta::Renamed {
                        if let Some(old) = delta.old_file().path() {
                            deleted.push(old.to_string_lossy().replace('\\', "/"));
                        }
                    }
                }
                _ => {}
            }
            true
        },
        None,
        None,
        None,
    )?;

    changed.sort();
    changed.dedup();
    deleted.sort();
    deleted.dedup();
    Ok((changed, deleted))
}

pub fn remove_repo(local_path: &Path) -> anyhow::Result<()> {
    if local_path.exists() {
        std::fs::remove_dir_all(local_path)?;
    }
    Ok(())
}
