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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointInfo {
    pub ref_name: String,
    pub commit_sha: String,
    pub label: String,
    pub created_at: i64,
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<(bool, String, String)> {
    run_git_env(cwd, args, &[])
}

fn run_git_env(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<(bool, String, String)> {
    let mut cmd = hidden_command("git");
    cmd.current_dir(cwd).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd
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
            // Prune local checkpoints belonging to this agent's worktree. Branch
            // names are `agora/<handle>/<slug>-<suffix>`; the handle is the wt_id.
            if let Some(handle) = b.strip_prefix("agora/").and_then(|r| r.split('/').next()) {
                let _ = prune_checkpoints(repo, handle);
            }
        }
    }
    Ok(())
}

/// Monotonic millisecond timestamp so back-to-back checkpoints never collide on ref name.
fn next_checkpoint_ts_ms() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static LAST_TS: AtomicI64 = AtomicI64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    loop {
        let prev = LAST_TS.load(Ordering::SeqCst);
        let next = if now > prev { now } else { prev + 1 };
        if LAST_TS
            .compare_exchange(prev, next, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return next;
        }
    }
}

/// Capture a universal local Git-Ref checkpoint of the entire worktree state
/// (tracked + modified + untracked non-ignored files) without touching the real
/// git index, HEAD, or normal git log/branches.
pub fn create_checkpoint(
    worktree_path: impl AsRef<Path>,
    wt_id: &str,
    label: &str,
) -> Result<CheckpointInfo> {
    let wt = worktree_path.as_ref();
    let safe_wt = sanitize_slug(wt_id);
    let ts_ms = next_checkpoint_ts_ms();
    let ref_name = format!("refs/agora/checkpoints/{safe_wt}/{ts_ms}");

    let tmp_idx = std::env::temp_dir().join(format!(
        "agora-cp-idx-{}-{}.idx",
        safe_wt,
        uuid::Uuid::new_v4()
    ));
    let tmp_idx_str = tmp_idx.to_string_lossy().to_string();
    let envs = [("GIT_INDEX_FILE", tmp_idx_str.as_str())];

    // Stage entire working tree into the temporary index
    let add_res = run_git_env(wt, &["add", "-A"], &envs);
    let tree_res = match add_res {
        Ok((true, _, _)) => run_git_env(wt, &["write-tree"], &envs),
        Ok((false, _, err)) => {
            let _ = std::fs::remove_file(&tmp_idx);
            bail!("checkpoint git add -A failed: {}", err.trim());
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_idx);
            return Err(e);
        }
    };
    let _ = std::fs::remove_file(&tmp_idx);

    let (ok_tree, tree_out, tree_err) = tree_res?;
    if !ok_tree {
        bail!("checkpoint git write-tree failed: {}", tree_err.trim());
    }
    let tree_sha = tree_out.trim().to_string();

    let clean_label = label.replace(['\r', '\n'], " ").trim().to_string();
    let msg = if clean_label.is_empty() {
        format!("agora checkpoint {ts_ms}")
    } else {
        clean_label
    };

    // Attach HEAD as parent if resolvable (helps git diff / gc), otherwise orphan commit
    let (has_head, head_out, _) = run_git(wt, &["rev-parse", "--verify", "HEAD"])?;
    let head_sha = head_out.trim().to_string();
    let (ok_commit, commit_out, commit_err) = if has_head && !head_sha.is_empty() {
        run_git(wt, &["commit-tree", &tree_sha, "-p", &head_sha, "-m", &msg])?
    } else {
        run_git(wt, &["commit-tree", &tree_sha, "-m", &msg])?
    };
    if !ok_commit {
        bail!("checkpoint git commit-tree failed: {}", commit_err.trim());
    }
    let commit_sha = commit_out.trim().to_string();

    let (ok_ref, _, ref_err) = run_git(wt, &["update-ref", &ref_name, &commit_sha])?;
    if !ok_ref {
        bail!("checkpoint git update-ref failed: {}", ref_err.trim());
    }

    Ok(CheckpointInfo {
        ref_name,
        commit_sha,
        label: msg,
        created_at: ts_ms,
    })
}

/// List local checkpoints for a worktree (newest first).
pub fn list_checkpoints(
    worktree_path: impl AsRef<Path>,
    wt_id: &str,
) -> Result<Vec<CheckpointInfo>> {
    let wt = worktree_path.as_ref();
    let safe_wt = sanitize_slug(wt_id);
    let prefix = format!("refs/agora/checkpoints/{safe_wt}");
    let (ok, out, err) = run_git(
        wt,
        &[
            "for-each-ref",
            "--sort=-creatordate",
            "--format=%(refname)%09%(objectname)%09%(subject)",
            &prefix,
        ],
    )?;
    if !ok {
        bail!("list_checkpoints failed: {}", err.trim());
    }

    let mut list = Vec::new();
    for line in out.lines() {
        let mut parts = line.splitn(3, '\t');
        if let (Some(ref_name), Some(commit_sha), Some(subject)) =
            (parts.next(), parts.next(), parts.next())
        {
            let created_at = ref_name
                .rsplit('/')
                .next()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            list.push(CheckpointInfo {
                ref_name: ref_name.to_string(),
                commit_sha: commit_sha.to_string(),
                label: subject.to_string(),
                created_at,
            });
        }
    }
    // Guarantee newest first by monotonic timestamp even if creatordate is same second
    list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(list)
}

/// Restore the entire worktree to a saved local checkpoint snapshot.
/// Preserves `.env` and `.env.local` while removing post-checkpoint untracked files.
pub fn rollback_checkpoint(worktree_path: impl AsRef<Path>, ref_name: &str) -> Result<String> {
    if !ref_name.starts_with("refs/agora/checkpoints/") {
        bail!("invalid checkpoint ref: {ref_name}");
    }
    let wt = worktree_path.as_ref();
    let (ok_rt, _, err_rt) = run_git(wt, &["read-tree", "--reset", "-u", ref_name])?;
    if !ok_rt {
        bail!("git read-tree --reset -u failed: {}", err_rt.trim());
    }
    let (ok_clean, _, err_clean) =
        run_git(wt, &["clean", "-fd", "-e", ".env", "-e", ".env.local"])?;
    if !ok_clean {
        bail!("git clean failed: {}", err_clean.trim());
    }
    Ok(format!("已将 Worktree 完整回滚至快照 {ref_name}"))
}

/// Restore a single file from a saved local checkpoint snapshot.
pub fn rollback_file_from_checkpoint(
    worktree_path: impl AsRef<Path>,
    ref_name: &str,
    rel_path: &str,
) -> Result<String> {
    if !ref_name.starts_with("refs/agora/checkpoints/") {
        bail!("invalid checkpoint ref: {ref_name}");
    }
    let trimmed = rel_path.trim();
    if trimmed.is_empty() || trimmed.contains("..") {
        bail!("invalid relative path: {rel_path}");
    }
    let wt = worktree_path.as_ref();
    let (ok, _, err) = run_git(wt, &["checkout", ref_name, "--", trimmed])?;
    if !ok {
        bail!("git checkout {ref_name} -- {trimmed} failed: {}", err.trim());
    }
    Ok(format!("已从快照 {ref_name} 恢复单文件 {trimmed}"))
}

/// Delete all local checkpoint refs belonging to a worktree.
pub fn prune_checkpoints(repo_path: impl AsRef<Path>, wt_id: &str) -> Result<()> {
    let repo = repo_path.as_ref();
    let safe_wt = sanitize_slug(wt_id);
    let prefix = format!("refs/agora/checkpoints/{safe_wt}");
    let (ok, out, _) = run_git(repo, &["for-each-ref", "--format=%(refname)", &prefix])?;
    if ok {
        for r in out.lines().map(|l| l.trim()).filter(|l| !l.is_empty()) {
            let _ = run_git(repo, &["update-ref", "-d", r]);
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

    #[test]
    fn universal_checkpoints_create_rollback_and_single_file_undo() {
        let (dir, base) = init_temp_repo();
        let created = create_worktree(
            dir.path(),
            &base,
            "any-agent",
            "cp-test",
            &[".env".to_string()],
        )
        .unwrap();
        let wt = PathBuf::from(&created.worktree_path);
        let wt_id = "wt-cp-001";

        // Checkpoint 1: clean initial state (README.md = "hello\n", .env present)
        let cp1 = create_checkpoint(&wt, wt_id, "before edit").unwrap();
        assert!(cp1.ref_name.starts_with("refs/agora/checkpoints/wt-cp-001/"));

        // Modify existing tracked file + create untracked new file
        std::fs::write(wt.join("README.md"), "v2 from agent\n").unwrap();
        std::fs::write(wt.join("new_feature.rs"), "pub fn v2() {}\n").unwrap();

        // Checkpoint 2: captures both modified tracked file & untracked new file
        let cp2 = create_checkpoint(&wt, wt_id, "after v2").unwrap();
        assert!(cp2.created_at > cp1.created_at);

        let list = list_checkpoints(&wt, wt_id).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].ref_name, cp2.ref_name);
        assert_eq!(list[1].ref_name, cp1.ref_name);

        // Mutate both files again
        std::fs::write(wt.join("README.md"), "v3 broken\n").unwrap();
        std::fs::write(wt.join("new_feature.rs"), "pub fn v3_broken() {}\n").unwrap();
        std::fs::write(wt.join("stray.tmp"), "junk\n").unwrap();

        // Single-file rollback of new_feature.rs to cp2
        rollback_file_from_checkpoint(&wt, &cp2.ref_name, "new_feature.rs").unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.join("new_feature.rs"))
                .unwrap()
                .replace("\r\n", "\n"),
            "pub fn v2() {}\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("README.md"))
                .unwrap()
                .replace("\r\n", "\n"),
            "v3 broken\n"
        );

        // Full rollback to cp1: README restored to "hello\n", new_feature.rs & stray.tmp removed, .env preserved!
        rollback_checkpoint(&wt, &cp1.ref_name).unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.join("README.md"))
                .unwrap()
                .replace("\r\n", "\n"),
            "hello\n"
        );
        assert!(!wt.join("new_feature.rs").exists());
        assert!(!wt.join("stray.tmp").exists());
        assert_eq!(
            std::fs::read_to_string(wt.join(".env"))
                .unwrap()
                .replace("\r\n", "\n"),
            "SECRET=demo\n"
        );

        // Prune checkpoints
        prune_checkpoints(dir.path(), wt_id).unwrap();
        assert!(list_checkpoints(&wt, wt_id).unwrap().is_empty());
    }
}
