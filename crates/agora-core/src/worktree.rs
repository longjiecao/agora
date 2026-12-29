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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStrategy {
    CleanOnly,
    AutoStash,
    ApplyPatch,
}

impl MergeStrategy {
    pub fn parse(s: Option<&str>) -> Self {
        match s.unwrap_or("clean_only") {
            "auto_stash" => MergeStrategy::AutoStash,
            "apply_patch" => MergeStrategy::ApplyPatch,
            _ => MergeStrategy::CleanOnly,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeOutcome {
    pub merged: bool,
    pub merge_commit: Option<String>,
    pub conflicted_files: Vec<String>,
    pub message: String,
    #[serde(default)]
    pub main_dirty: bool,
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
    cmd.current_dir(cwd)
        .arg("-c")
        .arg("core.quotepath=false")
        .args(args);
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

fn validate_ref_arg(name: &str, label: &str) -> Result<()> {
    let t = name.trim();
    if t.is_empty() || t.starts_with('-') {
        bail!("invalid {label}: '{name}'");
    }
    Ok(())
}

fn checkpoint_slug(raw: &str) -> String {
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
        "wt".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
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

/// True only if `repo_path` is inside an actual Git working tree.
pub fn is_git_repo(repo_path: impl AsRef<Path>) -> bool {
    let p = repo_path.as_ref();
    if !p.is_dir() {
        return false;
    }
    matches!(
        run_git(p, &["rev-parse", "--is-inside-work-tree"]),
        Ok((true, ref out, _)) if out.trim() == "true"
    )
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
    validate_ref_arg(base_branch, "base branch")?;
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

    // Auto-copy configured ignored env files (e.g. .env, .env.local), guarding against
    // absolute paths, drive-relative paths, or `..` traversal components.
    let mut copied_env_files = Vec::new();
    for rel in env_files {
        let rel_trimmed = rel.trim();
        let rel_path = Path::new(rel_trimmed);
        let has_parent_dir = rel_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::Prefix(_) | std::path::Component::RootDir));
        let has_drive = rel_trimmed.as_bytes().get(1) == Some(&b':');
        if rel_trimmed.is_empty() || rel_path.is_absolute() || has_parent_dir || has_drive {
            continue;
        }
        let src = repo.join(rel_path);
        if src.is_file() {
            let dst = wt_path.join(rel_path);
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
    validate_ref_arg(base_branch, "base branch")?;
    let wt = worktree_path.as_ref();

    // Use merge-base when available so newer commits on `base_branch` aren't shown as reverse diffs.
    let diff_base = match run_git(wt, &["merge-base", base_branch, "HEAD"]) {
        Ok((true, mb, _)) if !mb.trim().is_empty() => mb.trim().to_string(),
        _ => base_branch.to_string(),
    };

    let (ok_stat, stat_out, stat_err) =
        run_git(wt, &["diff", "--no-renames", "--numstat", &diff_base])?;
    if !ok_stat {
        bail!("git diff --numstat failed: {}", stat_err.trim());
    }
    let (_, name_status_out, _) =
        run_git(wt, &["diff", "--no-renames", "--name-status", &diff_base])?;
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

    let (ok_diff, mut diff_out, diff_err) =
        run_git(wt, &["diff", "--no-renames", "--unified=3", &diff_base])?;
    if !ok_diff {
        bail!("git diff failed: {}", diff_err.trim());
    }

    // Include untracked newly created files (excluding `.worktrees/`) so newly authored
    // modules appear in Inspector Diff and can be reviewed/commented on.
    if let Ok((true, untracked_out, _)) =
        run_git(wt, &["ls-files", "--others", "--exclude-standard"])
    {
        for rel in untracked_out
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && *l != ".worktrees" && !l.starts_with(".worktrees/"))
        {
            let full = wt.join(rel);
            if !full.is_file() {
                continue;
            }
            let text_opt = std::fs::read(&full)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok());
            let additions = text_opt
                .as_ref()
                .map(|s| s.lines().count() as i64)
                .unwrap_or(0);
            if !files.iter().any(|f| f.path == rel) {
                files.push(DiffFileStat {
                    path: rel.to_string(),
                    status: "A".to_string(),
                    additions,
                    deletions: 0,
                });
            }
            if let Some(txt) = text_opt {
                if !diff_out.is_empty() && !diff_out.ends_with('\n') {
                    diff_out.push('\n');
                }
                let line_cnt = txt.lines().count().max(1);
                diff_out.push_str(&format!(
                    "diff --git a/{rel} b/{rel}\nnew file mode 100644\n--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{line_cnt} @@\n"
                ));
                for l in txt.lines() {
                    diff_out.push('+');
                    diff_out.push_str(l);
                    diff_out.push('\n');
                }
            }
        }
    }

    Ok(WorktreeDiff {
        branch_name: branch_name.to_string(),
        base_branch: base_branch.to_string(),
        files,
        unified_diff: diff_out,
    })
}

/// Inspect uncommitted working-tree changes in the main repository checkout
/// (used in `WriteMode::Direct` so the Inspector still shows live diffs & checkpoints).
pub fn inspect_main_repo_diff(repo_path: impl AsRef<Path>) -> Result<WorktreeDiff> {
    let repo = repo_path.as_ref();
    let branch = current_branch(repo)?;
    inspect_worktree_diff(repo, "HEAD", &branch)
}

/// Zero-intrusion hot sync from the main repository checkout into an isolated Worktree:
/// - Never modifies the main checkout working tree.
/// - Refuses to overwrite if the Worktree itself has uncommitted edits.
/// - Fast-forwards/resets the clean Worktree to main's latest `HEAD`, then mirrors
///   main's uncommitted tracked diff via `git apply --3way` so the isolated agent
///   sees the exact latest live state (including edits made in Antigravity / Cursor).
pub fn sync_worktree_from_main(
    repo_path: impl AsRef<Path>,
    worktree_path: impl AsRef<Path>,
    base_branch: &str,
) -> Result<String> {
    let repo = repo_path.as_ref();
    let wt = worktree_path.as_ref();
    if !is_clean(wt)? {
        bail!("当前 Worktree 存在未提交改动，为避免覆盖，请先合并或提交后再同步主目录");
    }

    let (ok_head, head_out, head_err) = run_git(repo, &["rev-parse", "HEAD"])?;
    if !ok_head {
        bail!("无法读取主仓库 HEAD: {}", head_err.trim());
    }
    let main_head = head_out.trim();

    // Preserve committed work on the worktree branch: rebase onto `main_head` when ahead,
    // only fast-forward/reset when the worktree branch has 0 unique commits.
    let ahead_range = format!("{main_head}..HEAD");
    let (ok_cnt, cnt_out, _) = run_git(wt, &["rev-list", "--count", &ahead_range])?;
    let ahead_count: usize = if ok_cnt {
        cnt_out.trim().parse().unwrap_or(0)
    } else {
        0
    };
    if ahead_count > 0 {
        let (ok_rb, _, err_rb) = run_git(wt, &["rebase", main_head])?;
        if !ok_rb {
            let _ = run_git(wt, &["rebase", "--abort"]);
            bail!(
                "Worktree 分支有 {ahead_count} 个已提交改动且与主目录存在冲突（已安全中止 rebase，未丢失任何提交）：{}",
                err_rb.trim()
            );
        }
    } else {
        let (ok_reset, _, reset_err) = run_git(wt, &["reset", "--hard", main_head])?;
        if !ok_reset {
            bail!("重置 Worktree 基线失败: {}", reset_err.trim());
        }
    }

    // Read main repo's uncommitted tracked diff without touching main working tree
    let (ok_diff, patch_text, _) = run_git(repo, &["diff", "--binary", "HEAD"])?;
    if ok_diff && !patch_text.trim().is_empty() {
        let tmp_patch = std::env::temp_dir().join(format!(
            "agora-hot-sync-{}.patch",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&tmp_patch, patch_text.as_bytes())
            .with_context(|| format!("write hot-sync patch {}", tmp_patch.display()))?;
        let patch_str = tmp_patch.to_string_lossy().to_string();
        let (ok_apply, _, apply_err) = run_git(wt, &["apply", "--3way", &patch_str])?;
        let _ = std::fs::remove_file(&tmp_patch);
        if !ok_apply {
            bail!(
                "已同步主仓库最新提交 ({base_branch})，但应用未提交补丁时冲突: {}",
                apply_err.trim()
            );
        }
        return Ok(format!(
            "已将主仓库 {base_branch} 最新提交与未提交改动同步至 Worktree"
        ));
    }

    Ok(format!("已将 Worktree 同步至主仓库 {base_branch} 最新提交"))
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
    safe_merge_with_strategy(
        repo_path,
        base_branch,
        agent_branch,
        None,
        commit_msg,
        MergeStrategy::CleanOnly,
    )
}

/// Closed-loop merge supporting three strategies:
/// - `CleanOnly`: safe guard refusing if main repo has uncommitted edits (sets `main_dirty = true`).
/// - `AutoStash`: stashes main repo edits (`git stash push -u`), runs safe merge, then pops stash.
/// - `ApplyPatch`: extracts worktree diff and applies it cleanly onto main repo working tree via `git apply --3way` without forcing a commit.
pub fn safe_merge_with_strategy(
    repo_path: impl AsRef<Path>,
    base_branch: &str,
    agent_branch: &str,
    worktree_path: Option<&Path>,
    commit_msg: Option<&str>,
    strategy: MergeStrategy,
) -> Result<MergeOutcome> {
    validate_ref_arg(base_branch, "base branch")?;
    validate_ref_arg(agent_branch, "agent branch")?;
    let repo = repo_path.as_ref();

    if strategy == MergeStrategy::ApplyPatch {
        let diff_cwd = worktree_path.unwrap_or(repo);
        // Use merge-base so commits added to `base_branch` after branching are never reverted.
        let diff_base = match run_git(diff_cwd, &["merge-base", base_branch, agent_branch]) {
            Ok((true, mb, _)) if !mb.trim().is_empty() => mb.trim().to_string(),
            _ => base_branch.to_string(),
        };

        let patch_bytes = if worktree_path.is_some() {
            // Stage tracked + untracked files into a temporary index so untracked new files
            // are included in the binary patch without touching the worktree's real index.
            let tmp_idx = std::env::temp_dir().join(format!(
                "agora-patch-idx-{}.idx",
                uuid::Uuid::new_v4()
            ));
            let tmp_idx_str = tmp_idx.to_string_lossy().to_string();
            let envs = [("GIT_INDEX_FILE", tmp_idx_str.as_str())];
            let add_ok = run_git_env(diff_cwd, &["add", "-A", "--", ".", ":(exclude).worktrees"], &envs)
                .map(|(ok, _, _)| ok)
                .unwrap_or(false);
            let out_bytes = if add_ok {
                let mut cmd = hidden_command("git");
                cmd.current_dir(diff_cwd)
                    .env("GIT_INDEX_FILE", &tmp_idx_str)
                    .args(["diff", "--cached", "--binary", &diff_base]);
                cmd.output()
                    .with_context(|| "generate patch from temp index")?
            } else {
                let mut cmd = hidden_command("git");
                cmd.current_dir(diff_cwd)
                    .args(["diff", "--binary", &diff_base]);
                cmd.output().with_context(|| "generate patch")?
            };
            let _ = std::fs::remove_file(&tmp_idx);
            if !out_bytes.status.success() {
                bail!(
                    "生成补丁失败: {}",
                    String::from_utf8_lossy(&out_bytes.stderr).trim()
                );
            }
            out_bytes.stdout
        } else {
            let mut cmd = hidden_command("git");
            cmd.current_dir(diff_cwd)
                .args(["diff", "--binary", &diff_base, agent_branch]);
            let out_bytes = cmd.output().with_context(|| "generate branch patch")?;
            if !out_bytes.status.success() {
                bail!(
                    "生成补丁失败: {}",
                    String::from_utf8_lossy(&out_bytes.stderr).trim()
                );
            }
            out_bytes.stdout
        };

        if patch_bytes.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(MergeOutcome {
                merged: true,
                merge_commit: None,
                conflicted_files: Vec::new(),
                message: "Worktree 相对主分支无文件变更，无需应用补丁".to_string(),
                main_dirty: !is_clean(repo).unwrap_or(true),
            });
        }
        let tmp_patch = std::env::temp_dir().join(format!(
            "agora-apply-patch-{}.patch",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&tmp_patch, &patch_bytes)?;
        let patch_str = tmp_patch.to_string_lossy().to_string();
        let (ok_apply, _, apply_err) = run_git(repo, &["apply", "--3way", &patch_str])?;
        let _ = std::fs::remove_file(&tmp_patch);
        if !ok_apply {
            return Ok(MergeOutcome {
                merged: false,
                merge_commit: None,
                conflicted_files: Vec::new(),
                message: format!("补丁合入主目录冲突: {}", apply_err.trim()),
                main_dirty: !is_clean(repo).unwrap_or(true),
            });
        }
        return Ok(MergeOutcome {
            merged: true,
            merge_commit: None,
            conflicted_files: Vec::new(),
            message: format!("已将 {agent_branch} 的变更以补丁方式合入主目录工作区（未自动提交）"),
            main_dirty: true,
        });
    }

    let dirty = !is_clean(repo)?;
    let mut stashed = false;
    if dirty {
        match strategy {
            MergeStrategy::CleanOnly => {
                return Ok(MergeOutcome {
                    merged: false,
                    merge_commit: None,
                    conflicted_files: Vec::new(),
                    message: "主仓库存在未提交改动，已中止合并以保护现场。可选择「暂存并合并」或「以补丁合入主目录」。".to_string(),
                    main_dirty: true,
                });
            }
            MergeStrategy::AutoStash => {
                let prev_stash = run_git(repo, &["rev-parse", "--verify", "-q", "refs/stash"])
                    .ok()
                    .filter(|(ok, _, _)| *ok)
                    .map(|(_, o, _)| o.trim().to_string());
                // Only add `:(exclude).worktrees` when `.worktrees` is not already gitignored
                // (passing `:(exclude)` on an ignored path causes `git stash push` to abort).
                let wt_is_unignored_untracked = run_git(
                    repo,
                    &["ls-files", "--others", "--exclude-standard"],
                )
                .ok()
                .map(|(ok, out, _)| {
                    ok && out
                        .lines()
                        .any(|l| l.trim() == ".worktrees" || l.trim().starts_with(".worktrees/"))
                })
                .unwrap_or(false);
                let (ok_st, out_st, err_st) = if wt_is_unignored_untracked {
                    run_git(
                        repo,
                        &[
                            "stash",
                            "push",
                            "-u",
                            "-m",
                            "agora-auto-stash-before-merge",
                            "--",
                            ".",
                            ":(exclude).worktrees",
                        ],
                    )?
                } else {
                    run_git(
                        repo,
                        &["stash", "push", "-u", "-m", "agora-auto-stash-before-merge"],
                    )?
                };
                if !ok_st {
                    bail!("自动暂存主目录改动失败: {}", err_st.trim());
                }
                let next_stash = run_git(repo, &["rev-parse", "--verify", "-q", "refs/stash"])
                    .ok()
                    .filter(|(ok, _, _)| *ok)
                    .map(|(_, o, _)| o.trim().to_string());
                stashed = !out_st.contains("No local changes to save") && next_stash != prev_stash;
            }
            MergeStrategy::ApplyPatch => unreachable!(),
        }
    }

    let restore_stash = |repo: &Path, stashed: bool| -> Option<String> {
        if !stashed {
            return None;
        }
        match run_git(repo, &["stash", "pop"]) {
            Ok((true, _, _)) => None,
            Ok((false, _, err)) => Some(format!(
                "（注意：恢复主目录暂存时有冲突，原始暂存已保留在 git stash list：{}）",
                err.trim()
            )),
            Err(e) => Some(format!("（恢复暂存异常：{e}）")),
        }
    };

    // Precheck first so we never even touch HEAD on conflict
    let pre = precheck_merge(repo, base_branch, agent_branch)?;
    if !pre.can_merge {
        let extra = restore_stash(repo, stashed).unwrap_or_default();
        return Ok(MergeOutcome {
            merged: false,
            merge_commit: None,
            conflicted_files: pre.conflicted_files,
            message: format!("合并预检发现冲突，未修改 {base_branch}：{}{extra}", pre.message),
            main_dirty: false,
        });
    }

    let (ok_co, _, err_co) = run_git(repo, &["checkout", base_branch])?;
    if !ok_co {
        let _ = restore_stash(repo, stashed);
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
        let extra = restore_stash(repo, stashed).unwrap_or_default();
        return Ok(MergeOutcome {
            merged: false,
            merge_commit: None,
            conflicted_files: conflicted,
            message: format!(
                "合并冲突已自动回滚 (git merge --abort): {}{extra}",
                err_merge.trim()
            ),
            main_dirty: false,
        });
    }

    let (_, sha_out, _) = run_git(repo, &["rev-parse", "HEAD"])?;
    let extra = restore_stash(repo, stashed).unwrap_or_default();
    Ok(MergeOutcome {
        merged: true,
        merge_commit: Some(sha_out.trim().to_string()),
        conflicted_files: Vec::new(),
        message: format!("已安全合并 {agent_branch} 至 {base_branch}{extra}"),
        main_dirty: false,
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
    let (ok_rm, _, err_rm) = run_git(repo, &["worktree", "remove", "--force", worktree_path])?;
    let _ = run_git(repo, &["worktree", "prune"]);
    if delete_branch {
        if let Some(b) = branch_name {
            if validate_ref_arg(b, "branch").is_ok() {
                let _ = run_git(repo, &["branch", "-D", b]);
            }
        }
    }
    if !ok_rm && Path::new(worktree_path).exists() {
        bail!("git worktree remove failed: {}", err_rm.trim());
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
    let safe_wt = checkpoint_slug(wt_id);
    let ts_ms = next_checkpoint_ts_ms();
    let ref_name = format!("refs/agora/checkpoints/{safe_wt}/{ts_ms}");

    let tmp_idx = std::env::temp_dir().join(format!(
        "agora-cp-idx-{}-{}.idx",
        safe_wt,
        uuid::Uuid::new_v4()
    ));
    let tmp_idx_str = tmp_idx.to_string_lossy().to_string();
    let envs = [("GIT_INDEX_FILE", tmp_idx_str.as_str())];

    // Stage entire working tree into the temporary index (excluding nested `.worktrees/`).
    let add_res = run_git_env(wt, &["add", "-A", "--", ".", ":(exclude).worktrees"], &envs);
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

/// R-24: Compute a read-only unified diff & per-file stats strictly between two Git refs
/// (e.g., an agent turn's `before_ref` and `after_ref` checkpoints).
pub fn diff_between_refs(
    repo_path: impl AsRef<Path>,
    before_ref: &str,
    after_ref: &str,
) -> Result<WorktreeDiff> {
    validate_ref_arg(before_ref, "before_ref")?;
    validate_ref_arg(after_ref, "after_ref")?;
    let repo = repo_path.as_ref();

    let (ok_ns, ns_out, ns_err) =
        run_git(repo, &["diff", "--numstat", "--no-renames", before_ref, after_ref])?;
    if !ok_ns {
        bail!("git diff --numstat failed: {}", ns_err.trim());
    }
    let (ok_st, st_out, _) =
        run_git(repo, &["diff", "--name-status", "--no-renames", before_ref, after_ref])?;
    let mut status_map = std::collections::HashMap::<String, String>::new();
    if ok_st {
        for line in st_out.lines() {
            let mut parts = line.split('\t');
            if let (Some(st), Some(path)) = (parts.next(), parts.next()) {
                status_map.insert(path.trim().to_string(), st.trim().to_string());
            }
        }
    }

    let mut files = Vec::new();
    for line in ns_out.lines() {
        let mut parts = line.split('\t');
        let Some(add_s) = parts.next() else { continue };
        let Some(del_s) = parts.next() else { continue };
        let Some(path) = parts.next() else { continue };
        let p = path.trim().to_string();
        if p.is_empty() {
            continue;
        }
        let additions = add_s.trim().parse::<i64>().unwrap_or(0);
        let deletions = del_s.trim().parse::<i64>().unwrap_or(0);
        let status = status_map
            .get(&p)
            .cloned()
            .unwrap_or_else(|| "M".to_string());
        files.push(DiffFileStat {
            path: p,
            status,
            additions,
            deletions,
        });
    }

    let (ok_ud, mut unified_diff, ud_err) =
        run_git(repo, &["diff", "--no-renames", before_ref, after_ref])?;
    if !ok_ud {
        bail!("git diff failed: {}", ud_err.trim());
    }
    const MAX_DIFF_BYTES: usize = 256 * 1024;
    if unified_diff.len() > MAX_DIFF_BYTES {
        let mut cut = MAX_DIFF_BYTES;
        while cut > 0 && !unified_diff.is_char_boundary(cut) {
            cut -= 1;
        }
        unified_diff.truncate(cut);
        unified_diff.push_str("\n... [diff truncated at 256KB] ...\n");
    }

    Ok(WorktreeDiff {
        branch_name: after_ref.to_string(),
        base_branch: before_ref.to_string(),
        files,
        unified_diff,
    })
}

/// List local checkpoints for a worktree (newest first).
pub fn list_checkpoints(
    worktree_path: impl AsRef<Path>,
    wt_id: &str,
) -> Result<Vec<CheckpointInfo>> {
    let wt = worktree_path.as_ref();
    let safe_wt = checkpoint_slug(wt_id);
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

/// Restore the entire worktree to a saved local checkpoint snapshot, preserving
/// `.env`, `.env.local`, and any custom `preserve_files` while keeping `.git/index` aligned to `HEAD`.
pub fn rollback_checkpoint_preserving(
    worktree_path: impl AsRef<Path>,
    ref_name: &str,
    preserve_files: &[String],
) -> Result<String> {
    if !ref_name.starts_with("refs/agora/checkpoints/") {
        bail!("invalid checkpoint ref: {ref_name}");
    }
    let wt = worktree_path.as_ref();
    let (ok_rt, _, err_rt) = run_git(wt, &["read-tree", "--reset", "-u", ref_name])?;
    if !ok_rt {
        bail!("git read-tree --reset -u failed: {}", err_rt.trim());
    }
    // Restore `.git/index` to `HEAD` (without touching working tree) so files aren't left staged.
    let _ = run_git(wt, &["reset", "--quiet"]);

    let mut clean_args: Vec<String> = vec![
        "clean".to_string(),
        "-fd".to_string(),
        "-e".to_string(),
        ".env".to_string(),
        "-e".to_string(),
        ".env.local".to_string(),
        "-e".to_string(),
        ".worktrees".to_string(),
    ];
    for p in preserve_files {
        let trimmed = p.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with('-')
            && trimmed != ".env"
            && trimmed != ".env.local"
        {
            clean_args.push("-e".to_string());
            clean_args.push(trimmed.to_string());
        }
    }
    let clean_refs: Vec<&str> = clean_args.iter().map(|s| s.as_str()).collect();
    let (ok_clean, _, err_clean) = run_git(wt, &clean_refs)?;
    if !ok_clean {
        bail!("git clean failed: {}", err_clean.trim());
    }
    Ok(format!("已将 Worktree 完整回滚至快照 {ref_name}"))
}

pub fn rollback_checkpoint(worktree_path: impl AsRef<Path>, ref_name: &str) -> Result<String> {
    rollback_checkpoint_preserving(worktree_path, ref_name, &[])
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
    // `git checkout <ref> -- <path>` stages the file in `.git/index`; unstage it so the
    // working tree reflects the restored file cleanly without unexpected staged diffs.
    let (reset_ok, _, _) = run_git(wt, &["reset", "--quiet", "HEAD", "--", trimmed])?;
    if !reset_ok {
        let _ = run_git(wt, &["rm", "--cached", "--quiet", "--", trimmed]);
    }
    Ok(format!("已从快照 {ref_name} 恢复单文件 {trimmed}"))
}

/// Delete all local checkpoint refs belonging to a worktree.
pub fn prune_checkpoints(repo_path: impl AsRef<Path>, wt_id: &str) -> Result<()> {
    let repo = repo_path.as_ref();
    let safe_wt = checkpoint_slug(wt_id);
    let prefix = format!("refs/agora/checkpoints/{safe_wt}");
    let (ok, out, _) = run_git(repo, &["for-each-ref", "--format=%(refname)", &prefix])?;
    if ok {
        for r in out.lines().map(|l| l.trim()).filter(|l| !l.is_empty()) {
            let _ = run_git(repo, &["update-ref", "-d", r]);
        }
    }
    Ok(())
}

/// Auto-detect a sensible default verification command for a local repository (R-17).
pub fn detect_default_verify_command(repo_dir: impl AsRef<Path>) -> Option<String> {
    let dir = repo_dir.as_ref();
    if !dir.is_dir() {
        return None;
    }
    if dir.join("Cargo.toml").is_file() {
        return Some("cargo test".to_string());
    }
    let pkg = dir.join("package.json");
    if pkg.is_file() {
        if let Ok(raw) = std::fs::read_to_string(&pkg) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(scripts) = val.get("scripts").and_then(|s| s.as_object()) {
                    if let Some(test_cmd) = scripts.get("test").and_then(|v| v.as_str()) {
                        if !test_cmd.contains("no test specified") {
                            return Some("npm test".to_string());
                        }
                    }
                    if scripts.contains_key("build") {
                        return Some("npm run build".to_string());
                    }
                }
            }
        }
        return Some("npm run build".to_string());
    }
    if dir.join("go.mod").is_file() {
        return Some("go test ./...".to_string());
    }
    if dir.join("pyproject.toml").is_file()
        || dir.join("pytest.ini").is_file()
        || dir.join("requirements.txt").is_file()
    {
        return Some("pytest".to_string());
    }
    None
}

/// Execute a room verification command inside `work_dir` with timeout, cancellation, and tree kill (R-17).
pub async fn run_verify_command(
    work_dir: PathBuf,
    command: String,
    timeout_secs: u64,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<crate::models::VerifyResult> {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let cmd_str = command.trim().to_string();
    if cmd_str.is_empty() {
        bail!("verification command cannot be empty");
    }
    if !work_dir.is_dir() {
        bail!("working directory does not exist: {}", work_dir.display());
    }

    let started = std::time::Instant::now();
    let mut cmd = {
        #[cfg(windows)]
        {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", &cmd_str]);
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NO_WINDOW);
            c
        }
        #[cfg(not(windows))]
        {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", &cmd_str]);
            c.process_group(0);
            c
        }
    };

    cmd.current_dir(&work_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn verification command: {cmd_str}"))?;

    #[cfg(windows)]
    let _job_guard = {
        let guard = crate::runner::WindowsJobGuard::new().ok();
        if let (Some(g), Some(pid)) = (guard.as_ref(), child.id()) {
            let _ = g.assign_pid(pid);
        }
        guard
    };
    #[cfg(unix)]
    let _pg_guard = child.id().map(crate::runner::UnixProcessGroupGuard::new);

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let out_task = tokio::spawn(async move {
        let mut buf = String::new();
        if let Some(s) = stdout {
            let mut reader = BufReader::new(s);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                match reader.read_until(b'\n', &mut raw).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&raw);
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        crate::runner::append_rolling_tail(&mut buf, trimmed, 8192);
                    }
                }
            }
        }
        buf
    });

    let err_task = tokio::spawn(async move {
        let mut buf = String::new();
        if let Some(s) = stderr {
            let mut reader = BufReader::new(s);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                match reader.read_until(b'\n', &mut raw).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&raw);
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        crate::runner::append_rolling_tail(&mut buf, trimmed, 8192);
                    }
                }
            }
        }
        buf
    });

    let deadline = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs.clamp(10, 900)));
    tokio::pin!(deadline);

    async fn kill_verify_tree(child: &mut tokio::process::Child) {
        if let Some(pid) = child.id() {
            #[cfg(windows)]
            {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                let mut tk = tokio::process::Command::new("taskkill");
                tk.args(["/F", "/T", "/PID", &pid.to_string()]);
                tk.creation_flags(CREATE_NO_WINDOW);
                tk.stdin(std::process::Stdio::null());
                let _ = tk.output().await;
            }
            #[cfg(unix)]
            {
                let pid_copy = pid;
                let _ = tokio::task::spawn_blocking(move || {
                    crate::runner::terminate_child_tree(pid_copy);
                })
                .await;
            }
        }
        let _ = child.kill().await;
    }

    let (exit_code, timed_out, cancelled) = tokio::select! {
        biased;
        _ = crate::runner::wait_for_cancel(&mut cancel_rx) => {
            kill_verify_tree(&mut child).await;
            (-1, false, true)
        }
        _ = &mut deadline => {
            kill_verify_tree(&mut child).await;
            (-1, true, false)
        }
        res = child.wait() => {
            match res {
                Ok(status) => (status.code().unwrap_or(-1), false, false),
                Err(_) => (-1, false, false),
            }
        }
    };

    if timed_out || cancelled {
        out_task.abort();
        err_task.abort();
    }

    let out_str = tokio::time::timeout(std::time::Duration::from_secs(2), out_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let err_str = tokio::time::timeout(std::time::Duration::from_secs(2), err_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();

    let mut combined = String::new();
    if !out_str.trim().is_empty() {
        combined.push_str(out_str.trim());
    }
    if !err_str.trim().is_empty() {
        if !combined.is_empty() {
            combined.push_str("\n--- stderr ---\n");
        }
        combined.push_str(err_str.trim());
    }
    let mut final_tail = String::new();
    crate::runner::append_rolling_tail(&mut final_tail, &combined, 8192);

    Ok(crate::models::VerifyResult {
        passed: !timed_out && !cancelled && exit_code == 0,
        exit_code,
        duration_ms: started.elapsed().as_millis() as u64,
        command: cmd_str,
        output_tail: final_tail,
        timed_out,
        cancelled,
    })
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

    #[test]
    fn hot_sync_and_closed_loop_merge_strategies() {
        let (dir, base) = init_temp_repo();
        let created = create_worktree(
            dir.path(),
            &base,
            "hermes",
            "sync-test",
            &[".env".to_string()],
        )
        .unwrap();
        let wt = PathBuf::from(&created.worktree_path);

        // User edits README.md in main repo WITHOUT committing
        std::fs::write(dir.path().join("README.md"), "hello from main uncommitted\n").unwrap();
        assert!(!is_clean(dir.path()).unwrap());

        // 1. Hot-sync mirrors main's uncommitted change into clean worktree without touching main
        let msg = sync_worktree_from_main(dir.path(), &wt, &base).unwrap();
        assert!(msg.contains("未提交改动"));
        assert_eq!(
            std::fs::read_to_string(wt.join("README.md"))
                .unwrap()
                .replace("\r\n", "\n"),
            "hello from main uncommitted\n"
        );
        // Main repo still untouched with its uncommitted edit
        assert_eq!(
            std::fs::read_to_string(dir.path().join("README.md"))
                .unwrap()
                .replace("\r\n", "\n"),
            "hello from main uncommitted\n"
        );

        // 2. Worktree creates a separate committed file `feat.txt`, while main stays dirty
        run_git(&wt, &["checkout", "--", "README.md"]).unwrap();
        std::fs::write(wt.join("feat.txt"), "feature from worktree\n").unwrap();
        run_git(&wt, &["add", "feat.txt"]).unwrap();
        run_git(&wt, &["commit", "-m", "feat: add feat.txt"]).unwrap();

        // CleanOnly refuses and sets main_dirty = true
        let clean_res = safe_merge_with_strategy(
            dir.path(),
            &base,
            &created.branch_name,
            Some(&wt),
            None,
            MergeStrategy::CleanOnly,
        )
        .unwrap();
        assert!(!clean_res.merged);
        assert!(clean_res.main_dirty);

        // AutoStash succeeds AND preserves main's uncommitted edit on README.md!
        let stash_res = safe_merge_with_strategy(
            dir.path(),
            &base,
            &created.branch_name,
            Some(&wt),
            None,
            MergeStrategy::AutoStash,
        )
        .unwrap();
        assert!(stash_res.merged, "AutoStash failed: {}", stash_res.message);
        assert!(dir.path().join("feat.txt").is_file());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("README.md"))
                .unwrap()
                .replace("\r\n", "\n"),
            "hello from main uncommitted\n"
        );
    }

    #[test]
    fn sync_preserves_commits_apply_patch_includes_untracked_and_rollback_preserves_custom_env() {
        let (dir, base) = init_temp_repo();
        std::fs::write(dir.path().join(".gitignore"), ".env*\n.worktrees/\n").unwrap();
        assert!(run_git(dir.path(), &["add", ".gitignore"]).unwrap().0);
        assert!(run_git(dir.path(), &["commit", "-m", "ignore env*"]).unwrap().0);
        std::fs::write(dir.path().join(".env.test"), "TEST_KEY=1\n").unwrap();
        let created = create_worktree(
            dir.path(),
            &base,
            "coder",
            "b21-safety",
            &[".env.test".to_string()],
        )
        .unwrap();
        let wt = PathBuf::from(&created.worktree_path);

        // Worktree makes a committed file `wt_commit.txt`
        std::fs::write(wt.join("wt_commit.txt"), "committed in wt\n").unwrap();
        assert!(run_git(&wt, &["add", "wt_commit.txt"]).unwrap().0);
        assert!(run_git(&wt, &["commit", "-m", "wt commit"]).unwrap().0);

        // Main advances with a separate non-conflicting commit `main_extra.txt`
        std::fs::write(dir.path().join("main_extra.txt"), "extra on main\n").unwrap();
        assert!(run_git(dir.path(), &["add", "main_extra.txt"]).unwrap().0);
        assert!(run_git(dir.path(), &["commit", "-m", "main extra"]).unwrap().0);

        // sync_worktree_from_main must preserve wt_commit.txt via rebase!
        sync_worktree_from_main(dir.path(), &wt, &base).unwrap();
        assert!(wt.join("wt_commit.txt").is_file());
        assert!(wt.join("main_extra.txt").is_file());

        // Add untracked file in worktree -> inspect_worktree_diff & ApplyPatch must include it
        std::fs::write(wt.join("new_untracked.rs"), "pub fn added() {}\n").unwrap();
        let diff = inspect_worktree_diff(&wt, &base, &created.branch_name).unwrap();
        assert!(diff.files.iter().any(|f| f.path == "new_untracked.rs"));
        assert!(diff.unified_diff.contains("pub fn added()"));

        // ApplyPatch to main: includes both committed + untracked, sets main_dirty = true, keeps main_extra.txt!
        let apply_res = safe_merge_with_strategy(
            dir.path(),
            &base,
            &created.branch_name,
            Some(&wt),
            None,
            MergeStrategy::ApplyPatch,
        )
        .unwrap();
        assert!(apply_res.merged, "ApplyPatch failed: {}", apply_res.message);
        assert!(apply_res.main_dirty);
        assert!(dir.path().join("wt_commit.txt").is_file());
        assert!(dir.path().join("new_untracked.rs").is_file());
        assert!(dir.path().join("main_extra.txt").is_file());

        // Checkpoint & rollback_checkpoint_preserving keeps .env.test & leaves index clean
        let cp = create_checkpoint(&wt, "wt-123456789012345678901234567890-abcd", "cp").unwrap();
        std::fs::write(wt.join("stray.txt"), "junk\n").unwrap();
        let cp_after = create_checkpoint(&wt, "wt-123456789012345678901234567890-abcd", "cp-after").unwrap();
        let turn_diff = diff_between_refs(&wt, &cp.ref_name, &cp_after.ref_name).unwrap();
        assert_eq!(turn_diff.files.len(), 1);
        assert_eq!(turn_diff.files[0].path, "stray.txt");
        assert!(turn_diff.unified_diff.contains("+junk"));

        rollback_checkpoint_preserving(&wt, &cp.ref_name, &[".env.test".to_string()]).unwrap();
        assert!(!wt.join("stray.txt").exists());
        assert!(wt.join(".env.test").is_file());
        assert!(run_git(&wt, &["diff", "--cached", "--quiet"]).unwrap().0);
    }
}
