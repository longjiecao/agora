//! Git Worktree engine for Agora.
//!
//! Responsibilities:
//! - Create isolated worktrees under `<repo>/.worktrees/<agent-handle>` on branch `agora/<handle>/<slug>`
//! - Automatically copy ignored environment files (e.g. `.env`, `.env.local`) from the main checkout
//! - Inspect changed files and unified diffs (lightweight, no heavy editor needed)
//! - Run side-effect-free conflict precheck using `git merge-tree --write-tree`
//! - Perform safe `git merge --no-ff` with automatic `git merge --abort` on conflict
//! - Clean up merged/abandoned worktrees and branches

use crate::proc::hidden_command;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatedWorktree {
    pub branch_name: String,
    pub worktree_path: String,
    pub base_commit: String,
    pub copied_env_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffFileStat {
    pub path: String,
    pub status: String,
    pub additions: i64,
    pub deletions: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeDiff {
    pub branch_name: String,
    pub base_branch: String,
    pub files: Vec<DiffFileStat>,
    pub unified_diff: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergePrecheck {
    pub can_merge: bool,
    pub conflicted_files: Vec<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeOutcome {
    pub merged: bool,
    pub merge_commit: Option<String>,
    pub conflicted_files: Vec<String>,
    pub message: String,
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<(bool, String, String)> {
    let out = hidden_command("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .with_context(|| format!("failed to run git {:?} in {}", args, cwd.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    Ok((out.status.success(), stdout, stderr))
}

fn sanitize_slug(raw: &str) -> String {
    let mut s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    let trimmed = s.trim_matches(['-', '_']);
    if trimmed.is_empty() {
        "task".to_string()
    } else {
        trimmed.chars().take(32).collect()
    }
}

/// Detect the repository's current branch name (falls back to `main`).
pub fn current_branch(repo_path: impl AsRef<Path>) -> Result<String> {
    let (ok, out, _) = run_git(repo_path.as_ref(), &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if ok {
        let b = out.trim();
        if !b.is_empty() && b != "HEAD" {
            return Ok(b.to_string());
        }
    }
    Ok("main".to_string())
}

/// Return true if the working tree has no uncommitted or untracked changes
/// (ignoring `.worktrees/`).
pub fn is_clean(repo_path: impl AsRef<Path>) -> Result<bool> {
    let (ok, out, err) = run_git(repo_path.as_ref(), &["status", "--porcelain"])?;
    if !ok {
        bail!("git status failed: {}", err.trim());
    }
    let has_dirty = out.lines().any(|l| {
        let t = l.trim();
        !t.is_empty() && !t.ends_with(".worktrees/") && !t.contains(".worktrees/")
    });
    Ok(!has_dirty)
}

/// Create an isolated git worktree and copy configured ignored `.env` files.
pub fn create_worktree(
    repo_path: impl AsRef<Path>,
    base_branch: &str,
    agent_handle: &str,
    task_slug: &str,
    env_files: &[String],
) -> Result<CreatedWorktree> {
    let repo = repo_path.as_ref();
    let (ok, rev_out, rev_err) = run_git(repo, &["rev-parse", base_branch])?;
    if !ok {
        bail!("cannot resolve base branch '{base_branch}': {}", rev_err.trim());
    }
    let base_commit = rev_out.trim().to_string();

    let safe_handle = sanitize_slug(agent_handle);
    let safe_slug = sanitize_slug(task_slug);
    let suffix = &uuid::Uuid::new_v4().to_string()[..6];
    let branch_name = format!("agora/{safe_handle}/{safe_slug}-{suffix}");

    let wt_root = repo.join(".worktrees");
    std::fs::create_dir_all(&wt_root)
        .with_context(|| format!("create .worktrees dir at {}", wt_root.display()))?;
    let wt_path: PathBuf = wt_root.join(format!("{safe_handle}-{suffix}"));
    let wt_str = wt_path.to_string_lossy().to_string();

    let (ok, _, err) = run_git(
        repo,
        &["worktree", "add", "-b", &branch_name, &wt_str, base_branch],
    )?;
    if !ok {
        bail!("git worktree add failed: {}", err.trim());
    }

    // Auto-copy configured ignored env files (e.g. .env, .env.local)
    let mut copied_env_files = Vec::new();
    for rel in env_files {
        let rel_trimmed = rel.trim();
        if rel_trimmed.is_empty() || rel_trimmed.contains("..") {
            continue;
        }
        let src = repo.join(rel_trimmed);
        if src.is_file() {
            let dst = wt_path.join(rel_trimmed);
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::copy(&src, &dst).is_ok() {
                copied_env_files.push(rel_trimmed.to_string());
            }
        }
    }

    Ok(CreatedWorktree {
        branch_name,
        worktree_path: wt_str,
        base_commit,
        copied_env_files,
    })
}

/// Inspect file stats + unified diff for a worktree relative to `base_branch`.
/// Includes both committed changes on the branch and uncommitted changes in the worktree.
pub fn inspect_worktree_diff(
    worktree_path: impl AsRef<Path>,
    base_branch: &str,
    branch_name: &str,
) -> Result<WorktreeDiff> {
    let wt = worktree_path.as_ref();

    let (ok_stat, stat_out, stat_err) = run_git(wt, &["diff", "--numstat", base_branch])?;
    if !ok_stat {
        bail!("git diff --numstat failed: {}", stat_err.trim());
    }
    let (_, name_status_out, _) = run_git(wt, &["diff", "--name-status", base_branch])?;
    let mut status_map = std::collections::HashMap::new();
    for line in name_status_out.lines() {
        let mut parts = line.split('\t');
        if let (Some(st), Some(path)) = (parts.next(), parts.next()) {
            status_map.insert(path.to_string(), st.to_string());
        }
    }

    let mut files = Vec::new();
    for line in stat_out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 3 {
            let additions = parts[0].parse::<i64>().unwrap_or(0);
            let deletions = parts[1].parse::<i64>().unwrap_or(0);
            let path = parts[2].to_string();
            let status = status_map
                .get(&path)
                .cloned()
                .unwrap_or_else(|| "M".to_string());
            files.push(DiffFileStat {
                path,
                status,
                additions,
                deletions,
            });
        }
    }

    let (ok_diff, diff_out, diff_err) = run_git(wt, &["diff", "--unified=3", base_branch])?;
    if !ok_diff {
        bail!("git diff failed: {}", diff_err.trim());
    }

    Ok(WorktreeDiff {
        branch_name: branch_name.to_string(),
        base_branch: base_branch.to_string(),
        files,
        unified_diff: diff_out,
    })
}

/// Side-effect-free conflict precheck using `git merge-tree --write-tree`.
pub fn precheck_merge(
    repo_path: impl AsRef<Path>,
    base_branch: &str,
    agent_branch: &str,
) -> Result<MergePrecheck> {
    let (ok, out, err) = run_git(
        repo_path.as_ref(),
        &["merge-tree", "--write-tree", "--name-only", base_branch, agent_branch],
    )?;

    if ok {
        return Ok(MergePrecheck {
            can_merge: true,
            conflicted_files: Vec::new(),
            message: format!("Clean merge preview into {base_branch}"),
        });
    }

    // Parse conflicted file paths from merge-tree output (lines after the tree OID
    // until blank line or CONFLICT markers).
    let mut conflicted = Vec::new();
    for line in out.lines().skip(1) {
        let l = line.trim();
        if l.is_empty() {
            break;
        }
        if !l.starts_with("CONFLICT") && !l.starts_with("Auto-merging") {
            conflicted.push(l.to_string());
        }
    }
    Ok(MergePrecheck {
        can_merge: false,
        conflicted_files: conflicted,
        message: if !err.trim().is_empty() {
            err.trim().to_string()
        } else {
            "Merge conflicts detected by git merge-tree".to_string()
        },
    })
}

/// Safely merge `agent_branch` into `base_branch` with `--no-ff`.
/// Guarantees:
/// 1. Refuses if the main checkout has uncommitted tracked changes.
/// 2. Runs `git merge --no-ff`; on conflict immediately runs `git merge --abort`
///    so the base branch is never left in a dirty/half-merged state.
pub fn safe_merge(
    repo_path: impl AsRef<Path>,
    base_branch: &str,
    agent_branch: &str,
    commit_msg: Option<&str>,
) -> Result<MergeOutcome> {
    let repo = repo_path.as_ref();
    if !is_clean(repo)? {
        return Ok(MergeOutcome {
            merged: false,
            merge_commit: None,
            conflicted_files: Vec::new(),
            message: "主仓库存在未提交改动，已中止合并以保护现场。".to_string(),
        });
    }

    // Precheck first so we never even touch HEAD on conflict
    let pre = precheck_merge(repo, base_branch, agent_branch)?;
    if !pre.can_merge {
        return Ok(MergeOutcome {
            merged: false,
            merge_commit: None,
            conflicted_files: pre.conflicted_files,
            message: format!("合并预检发现冲突，未修改 {base_branch}：{}", pre.message),
        });
    }

    let (ok_co, _, err_co) = run_git(repo, &["checkout", base_branch])?;
    if !ok_co {
        bail!("git checkout {base_branch} failed: {}", err_co.trim());
    }

    let msg = commit_msg
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("chore(agora): merge {agent_branch} into {base_branch}"));

    let (ok_merge, _, err_merge) =
        run_git(repo, &["merge", "--no-ff", "-m", &msg, agent_branch])?;

    if !ok_merge {
        let (_, conf_out, _) = run_git(repo, &["diff", "--name-only", "--diff-filter=U"])?;
        let conflicted: Vec<String> = conf_out
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        let _ = run_git(repo, &["merge", "--abort"]);
        return Ok(MergeOutcome {
            merged: false,
            merge_commit: None,
            conflicted_files: conflicted,
            message: format!(
                "合并冲突已自动回滚 (git merge --abort): {}",
                err_merge.trim()
            ),
        });
    }

    let (_, sha_out, _) = run_git(repo, &["rev-parse", "HEAD"])?;
    Ok(MergeOutcome {
        merged: true,
        merge_commit: Some(sha_out.trim().to_string()),
        conflicted_files: Vec::new(),
        message: format!("已安全合并 {agent_branch} 至 {base_branch}"),
    })
}

/// Remove a worktree directory and optionally delete its local branch.
pub fn cleanup_worktree(
    repo_path: impl AsRef<Path>,
    worktree_path: &str,
    branch_name: Option<&str>,
    delete_branch: bool,
) -> Result<()> {
    let repo = repo_path.as_ref();
    let _ = run_git(repo, &["worktree", "remove", "--force", worktree_path]);
    let _ = run_git(repo, &["worktree", "prune"]);
    if delete_branch {
        if let Some(b) = branch_name {
            let _ = run_git(repo, &["branch", "-D", b]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn init_temp_repo() -> (TempDir, String) {
        let dir = TempDir::new().unwrap();
        let p = dir.path();
        assert!(run_git(p, &["init", "-b", "main"]).unwrap().0);
        assert!(run_git(p, &["config", "user.name", "Test"]).unwrap().0);
        assert!(run_git(p, &["config", "user.email", "t@local"]).unwrap().0);
        std::fs::write(p.join("README.md"), "hello\n").unwrap();
        std::fs::write(p.join(".gitignore"), ".env\n.worktrees/\n").unwrap();
        std::fs::write(p.join(".env"), "SECRET=demo\n").unwrap();
        assert!(run_git(p, &["add", "README.md", ".gitignore"]).unwrap().0);
        assert!(run_git(p, &["commit", "-m", "init"]).unwrap().0);
        (dir, "main".to_string())
    }

    #[test]
    fn worktree_create_copies_env_and_merges_cleanly() {
        let (dir, base) = init_temp_repo();
        let created = create_worktree(
            dir.path(),
            &base,
            "hermes-coder",
            "feat auth",
            &[".env".to_string()],
        )
        .unwrap();

        assert_eq!(created.copied_env_files, vec![".env".to_string()]);
        let wt = PathBuf::from(&created.worktree_path);
        assert_eq!(
            std::fs::read_to_string(wt.join(".env")).unwrap(),
            "SECRET=demo\n"
        );

        std::fs::write(wt.join("auth.rs"), "pub fn ok() -> bool { true }\n").unwrap();
        assert!(run_git(&wt, &["add", "auth.rs"]).unwrap().0);
        assert!(run_git(&wt, &["commit", "-m", "add auth"]).unwrap().0);

        let diff = inspect_worktree_diff(&wt, &base, &created.branch_name).unwrap();
        assert_eq!(diff.files.len(), 1);
        assert!(diff.unified_diff.contains("pub fn ok"));

        let pre = precheck_merge(dir.path(), &base, &created.branch_name).unwrap();
        assert!(pre.can_merge);

        let res = safe_merge(dir.path(), &base, &created.branch_name, None).unwrap();
        assert!(res.merged);
        assert!(dir.path().join("auth.rs").exists());

        cleanup_worktree(
            dir.path(),
            &created.worktree_path,
            Some(&created.branch_name),
            true,
        )
        .unwrap();
    }

    #[test]
    fn conflict_precheck_detects_conflict_without_touching_main() {
        let (dir, base) = init_temp_repo();
        let created =
            create_worktree(dir.path(), &base, "coder", "edit-readme", &[]).unwrap();
        let wt = PathBuf::from(&created.worktree_path);

        // Diverging edits on same line
        std::fs::write(wt.join("README.md"), "from agent\n").unwrap();
        assert!(run_git(&wt, &["add", "README.md"]).unwrap().0);
        assert!(run_git(&wt, &["commit", "-m", "agent edit"]).unwrap().0);

        std::fs::write(dir.path().join("README.md"), "from main\n").unwrap();
        assert!(run_git(dir.path(), &["add", "README.md"]).unwrap().0);
        assert!(run_git(dir.path(), &["commit", "-m", "main edit"]).unwrap().0);

        let pre = precheck_merge(dir.path(), &base, &created.branch_name).unwrap();
        assert!(!pre.can_merge);
        assert!(pre.conflicted_files.iter().any(|f| f == "README.md"));

        let res = safe_merge(dir.path(), &base, &created.branch_name, None).unwrap();
        assert!(!res.merged);
        assert!(is_clean(dir.path()).unwrap());
    }
}
