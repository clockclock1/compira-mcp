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

/// Try preferred branch then common defaults (main/master/dev).
pub fn clone_or_pull_try_branches(
    repo_url: &str,
    preferred_branch: &str,
    local_path: &Path,
) -> anyhow::Result<String> {
    let mut tried = Vec::new();
    let mut branches = vec![preferred_branch.to_string()];
    for b in ["main", "master", "dev"] {
        if !branches.iter().any(|x| x == b) {
            branches.push(b.to_string());
        }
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
    let oid = repo
        .head()?
        .peel_to_commit()
        .map(|c| c.id())
        .or_else(|_| {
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
