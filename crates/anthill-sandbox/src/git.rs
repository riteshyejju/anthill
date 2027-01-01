use std::fs;
use std::path::{Path, PathBuf};

use anthill_core::{AnthillError, Result};
use tokio::process::Command;

/// Ensure a path/ref segment contains only safe ASCII identifier characters.
pub fn validate_segment(label: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(AnthillError::Sandbox(format!("{label} cannot be empty")));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(AnthillError::Sandbox(format!(
            "{label} '{value}' must contain only ASCII alphanumeric characters, '-', or '_'"
        )));
    }
    Ok(())
}

/// Compute the dedicated Git branch name for a chamber run.
pub fn branch_name(run_id: &str, chamber: &str) -> Result<String> {
    validate_segment("run_id", run_id)?;
    validate_segment("chamber", chamber)?;
    Ok(format!("anthill/{run_id}/{chamber}"))
}

/// Compute the worktree checkout path under `<repo_root>/.anthill/worktrees/<run_id>/<chamber>`.
pub fn worktree_path(repo_root: &Path, run_id: &str, chamber: &str) -> Result<PathBuf> {
    validate_segment("run_id", run_id)?;
    validate_segment("chamber", chamber)?;
    let canonical = fs::canonicalize(repo_root).map_err(|e| {
        AnthillError::Sandbox(format!(
            "failed to resolve repo root '{}': {e}",
            repo_root.display()
        ))
    })?;
    Ok(canonical
        .join(".anthill")
        .join("worktrees")
        .join(run_id)
        .join(chamber))
}

/// Create an isolated Git worktree and branch for a chamber.
///
/// Returns `(canonical_repo_root, worktree_path, branch_name)`.
pub async fn create_worktree(
    repo_root: &Path,
    run_id: &str,
    chamber: &str,
    base_ref: &str,
) -> Result<(PathBuf, PathBuf, String)> {
    let branch = branch_name(run_id, chamber)?;
    let canonical_root = fs::canonicalize(repo_root).map_err(|e| {
        AnthillError::Sandbox(format!(
            "failed to resolve repo root '{}': {e}",
            repo_root.display()
        ))
    })?;
    let wt_path = canonical_root
        .join(".anthill")
        .join("worktrees")
        .join(run_id)
        .join(chamber);

    if wt_path.exists() {
        return Err(AnthillError::Sandbox(format!(
            "worktree path already exists: {}",
            wt_path.display()
        )));
    }

    if let Some(parent) = wt_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let output = Command::new("git")
        .arg("-C")
        .arg(&canonical_root)
        .args(["worktree", "add", "-B", &branch])
        .arg(&wt_path)
        .arg(base_ref)
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AnthillError::Sandbox(format!(
            "git worktree add failed: {}",
            stderr.trim()
        )));
    }

    Ok((canonical_root, wt_path, branch))
}

/// Compute a unified diff of all tracked and untracked changes inside a worktree
/// without mutating the Git index.
pub async fn diff_worktree(worktree_path: &Path) -> Result<String> {
    let tracked = Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .args(["diff", "HEAD"])
        .output()
        .await?;

    if !tracked.status.success() {
        let stderr = String::from_utf8_lossy(&tracked.stderr);
        return Err(AnthillError::Sandbox(format!(
            "git diff HEAD failed: {}",
            stderr.trim()
        )));
    }

    let mut combined = String::from_utf8_lossy(&tracked.stdout).into_owned();

    let untracked = Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .args(["ls-files", "--others", "--exclude-standard"])
        .output()
        .await?;

    if !untracked.status.success() {
        let stderr = String::from_utf8_lossy(&untracked.stderr);
        return Err(AnthillError::Sandbox(format!(
            "git ls-files failed: {}",
            stderr.trim()
        )));
    }

    let files_stdout = String::from_utf8_lossy(&untracked.stdout);
    for rel_path in files_stdout.lines().filter(|l| !l.is_empty()) {
        let diff_out = Command::new("git")
            .arg("-C")
            .arg(worktree_path)
            .args(["diff", "--no-index", "--", "/dev/null", rel_path])
            .output()
            .await?;

        // `git diff --no-index` returns 0 when identical, 1 when diffs exist, >= 2 on error.
        let code = diff_out.status.code().unwrap_or(2);
        if code >= 2 {
            let stderr = String::from_utf8_lossy(&diff_out.stderr);
            return Err(AnthillError::Sandbox(format!(
                "git diff --no-index failed for '{rel_path}': {}",
                stderr.trim()
            )));
        }

        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(&diff_out.stdout));
    }

    Ok(combined)
}

/// Remove a chamber's Git worktree, prune stale worktree metadata, and optionally
/// delete its branch.
pub async fn remove_worktree(
    repo_root: &Path,
    worktree_path: &Path,
    branch: &str,
    delete_branch: bool,
) -> Result<()> {
    if worktree_path.exists() {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(worktree_path)
            .output()
            .await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(AnthillError::Sandbox(format!(
                "git worktree remove failed: {}",
                stderr.trim()
            )));
        }
    }

    let prune = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "prune"])
        .output()
        .await?;
    if !prune.status.success() {
        let stderr = String::from_utf8_lossy(&prune.stderr);
        return Err(AnthillError::Sandbox(format!(
            "git worktree prune failed: {}",
            stderr.trim()
        )));
    }

    if delete_branch {
        let del = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["branch", "-D", branch])
            .output()
            .await?;
        if !del.status.success() {
            let stderr = String::from_utf8_lossy(&del.stderr);
            if !stderr.contains("not found") {
                return Err(AnthillError::Sandbox(format!(
                    "git branch -D '{branch}' failed: {}",
                    stderr.trim()
                )));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::fs;
    use std::path::Path;
    use std::process::Command as StdCommand;

    pub fn init_temp_repo(dir: &Path) {
        run_git(dir, &["init", "-b", "main"]);
        run_git(dir, &["config", "user.name", "test"]);
        run_git(dir, &["config", "user.email", "test@example.com"]);
        fs::write(dir.join("README.md"), "hello anthill\n").unwrap();
        run_git(dir, &["add", "README.md"]);
        run_git(dir, &["commit", "-m", "chore: initial commit"]);
    }

    pub fn branch_exists(dir: &Path, branch: &str) -> bool {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(["branch", "--list", branch])
            .output()
            .unwrap();
        !String::from_utf8_lossy(&out.stdout).trim().is_empty()
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{branch_exists, init_temp_repo};
    use super::*;

    #[test]
    fn validates_segments() {
        assert!(validate_segment("chamber", "builder-1_ok").is_ok());
        assert!(validate_segment("chamber", "").is_err());
        assert!(validate_segment("chamber", "../escape").is_err());
        assert!(validate_segment("run_id", "a/b").is_err());
    }

    #[tokio::test]
    async fn worktree_lifecycle_diff_and_cleanup() {
        let repo = tempfile::tempdir().unwrap();
        init_temp_repo(repo.path());

        let (root, wt, branch) = create_worktree(repo.path(), "run-1", "builder", "HEAD")
            .await
            .unwrap();
        assert_eq!(branch, "anthill/run-1/builder");
        assert!(wt.exists());
        assert!(branch_exists(&root, &branch));

        // Modify tracked file and create untracked file.
        fs::write(wt.join("README.md"), "hello anthill updated\n").unwrap();
        fs::write(wt.join("new_file.txt"), "brand new content\n").unwrap();

        let diff = diff_worktree(&wt).await.unwrap();
        assert!(diff.contains("hello anthill updated"), "diff:\n{diff}");
        assert!(diff.contains("new_file.txt"), "diff:\n{diff}");
        assert!(diff.contains("brand new content"), "diff:\n{diff}");

        remove_worktree(&root, &wt, &branch, true).await.unwrap();
        assert!(!wt.exists());
        assert!(!branch_exists(&root, &branch));
    }

    #[tokio::test]
    async fn remove_worktree_preserves_branch_when_requested() {
        let repo = tempfile::tempdir().unwrap();
        init_temp_repo(repo.path());

        let (root, wt, branch) = create_worktree(repo.path(), "run-2", "scout", "HEAD")
            .await
            .unwrap();
        remove_worktree(&root, &wt, &branch, false).await.unwrap();
        assert!(!wt.exists());
        assert!(branch_exists(&root, &branch));
    }
}
