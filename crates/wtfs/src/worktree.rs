//! worktree-add / worktree-remove / worktree-status 流水线（规格 §3.4/§3.5）。
//!
//! [`worktree_add`] 五步流水线（严格原子回滚）：
//! 1. 校验名称与目标路径（已存在立即报错，绝不触发回滚误删既有目录）；
//! 2. 解析 commit → 模板池 `ensure_template`（flock 单飞 + 增量演进）；
//! 3. 确保 `<repo>/.tower/worktrees` 存在并 `git worktree prune` 后，按
//!    `<store_root>/locks/worktree-<name>.lock` 同名互斥锁串行化（不同名
//!    100% 并发零阻塞），拿锁后二次检查目标路径；随后注册空 worktree
//!    （`git worktree add --no-checkout [-b <branch> | --detach]`），成功返回
//!    后才 armed [`RollbackGuard`]——命令自身失败仅补一次 `prune`，绝不删除
//!    非本次创建的目录；armed 后任何步骤失败，`Drop` 自动 `git worktree
//!    remove --force`（重试 3 次）兜底 `remove_dir_all` + `prune`，
//!    `--create-branch` 本次新建的分支一并删除（只有 `-b` 命令成功返回后才
//!    标记，绝不误删用户原有分支）；
//! 4. reflink 克隆 + 单遍 `fstat` → DIRC v2 直写 `<wt_gitdir>/index`；
//! 5. best-effort 产物预热 → 干净度自检（`git status --porcelain
//!    --untracked-files=no` 非空即回滚）→ 解除守卫返回 [`WorktreeAddResult`]。
//!
//! [`worktree_remove`]（规格 §3.5）：`git worktree remove --force` 最多重试 3 次
//! （间隔 100ms），兜底 `remove_dir_all`/`remove_file` + `git worktree prune`；
//! 目录彻底不存在才返回成功，残留则以非零错误上报，绝不虚报成功。
//!
//! [`worktree_status`]（规格 §3.5）：校验 `<wt>/.git` 指针与 `git rev-parse
//! --git-dir` 解析结果，规范化后严格位于 `<git_common_dir>/worktrees/` 下才算
//! 已注册（`source: "cow"`），供 Kimi Code 补丁 `isRegisteredWorktree` 使用。

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use crate::clone::clone_tree_and_stat;
use crate::dirc::{build_dirc_v2, write_index_atomic};
use crate::error::{Result, WtfsError};
use crate::fs_ops;
use crate::git;
use crate::template::{TemplatePool, read_manifest};
use crate::types::{LOCKS_DIR, WorktreeAddResult, WorktreeStatusResult};
use crate::warmup;

/// 回滚 / remove 的 `git worktree remove --force` 重试次数（规格 §3.5）。
const REMOVE_RETRY_TIMES: usize = 3;

/// 回滚 / remove 的重试间隔。
const REMOVE_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// `wtfs worktree-add` 的输入参数（字段与规格 §3.4 一致）。
#[derive(Clone, Copy, Debug)]
pub struct WorktreeAddOptions<'a> {
    /// 主仓库工作树根。
    pub repo_root: &'a Path,
    /// `git rev-parse --git-common-dir` 的归一绝对路径。
    pub git_common_dir: &'a Path,
    /// wtfs store 根（模板池所在，必须与 `repo_root` 同分区）。
    pub store_root: &'a Path,
    /// worktree 名（挂载内一级目录名，如 `wt-3`）。
    pub name: &'a str,
    /// base commit / ref。
    pub base: &'a str,
    /// 分支名；配合 `create_branch` 创建新分支，否则检出已有分支。
    pub branch: Option<&'a str>,
    /// 用 `-b` 创建新分支（缺省检出已有 branch）。
    pub create_branch: bool,
}

/// 故障注入钩子（`#[doc(hidden)]`，仅供原子回滚确定性测试使用）。
///
/// 在流水线对应步骤成功完成后返回注入错误，驱动 [`RollbackGuard`] 回滚，
/// 验证失败路径零目录 / 零注册 / 零新建分支残留。
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailInjection {
    /// 不注入（生产路径）。
    None,
    /// 空 worktree 注册（`git worktree add`）成功后。
    AfterGitWorktreeAdd,
    /// reflink 克隆 + 单遍 fstat 成功后。
    AfterClone,
    /// DIRC v2 index 原子直写成功后。
    AfterWriteIndex,
    /// 产物预热成功后（干净度自检之前）。
    AfterWarmup,
}

/// RAII 原子回滚守卫：armed 状态下 `Drop` 时清除一切残留。
///
/// 仅在 `git worktree add` 成功返回后才 armed——回滚绝不删除非本次创建的
/// 目录（R1 P2-1）；且整条流水线在 `worktree-<name>.lock` 同名互斥锁内执行，
/// 并发同名请求严格串行，失败方回滚不可能波及成功方。
struct RollbackGuard {
    repo_root: PathBuf,
    wt_path: PathBuf,
    branch: Option<String>,
    /// 仅当 `-b` 命令成功返回后才置 `true`——待建分支原本已存在而失败时
    /// 保持 `false`，绝不误删用户原有分支。
    branch_created: bool,
    armed: bool,
}

impl RollbackGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RollbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        force_remove_worktree(&self.repo_root, &self.wt_path);
        if self.branch_created {
            if let Some(branch) = &self.branch {
                let _ = git::git_run(
                    &["branch", "-D", branch.as_str()],
                    Some(&self.repo_root),
                    git::DEFAULT_GIT_TIMEOUT,
                );
            }
        }
    }
}

/// `wtfs worktree-add` 生产入口（无故障注入）。
pub fn worktree_add(options: &WorktreeAddOptions<'_>) -> Result<WorktreeAddResult> {
    worktree_add_with_injection(options, FailInjection::None)
}

/// [`worktree_add`] 的全量实现，带故障注入钩子供回滚测试使用。
pub fn worktree_add_with_injection(
    options: &WorktreeAddOptions<'_>,
    injection: FailInjection,
) -> Result<WorktreeAddResult> {
    // 1. 前置校验：名称合法单级目录名；--create-branch 必须配套 --branch。
    fs_ops::ensure_valid_worktree_name(options.name)?;
    if options.create_branch && options.branch.is_none() {
        return Err(WtfsError::Other(
            "--create-branch 需要同时提供 --branch <b>".into(),
        ));
    }
    // 2. 目标路径检查：存在（含悬空 symlink）立即报错，此时绝不触发回滚，
    //    防止误删调用方既有目录。
    let wt_path = options
        .repo_root
        .join(".tower")
        .join("worktrees")
        .join(options.name);
    if fs::symlink_metadata(&wt_path).is_ok() {
        return Err(WtfsError::Other(format!(
            "worktree 目标路径已存在: {}",
            wt_path.display()
        )));
    }
    // 3. 确定目标 commit：检出已有分支时以 branch 为准（其 HEAD 即该分支
    //    当前 commit），否则从 base 解析。
    let commit_ref = match options.branch {
        Some(branch) if !options.create_branch => branch,
        _ => options.base,
    };
    let commit = git::resolve_commit(options.repo_root, commit_ref)?;
    // 4. 确保就绪模板（flock 单飞 + 增量演进），读取固化清单。
    let pool = TemplatePool::new(
        options.repo_root,
        options.git_common_dir,
        options.store_root,
    );
    let ready = pool.ensure_template(&commit)?;
    let manifest = read_manifest(&ready.manifest_path)?;

    // 5. 确保 worktrees 挂载点存在，先 prune 回收既有悬空注册。
    let mount_point = options.repo_root.join(".tower").join("worktrees");
    fs::create_dir_all(&mount_point)?;
    let _ = git::git_run(
        &["worktree", "prune"],
        Some(options.repo_root),
        git::DEFAULT_GIT_TIMEOUT,
    );

    // 6. 同名互斥锁：仅按 name 粒度加锁（不同 worktree 名 100% 并发零阻塞，
    //    同名请求严格串行），杜绝并发同名时失败方的回滚误删成功方已完成的
    //    worktree（R1 P2-1）。
    let name_lock = fs_ops::FileLock::acquire_exclusive(
        &options
            .store_root
            .join(LOCKS_DIR)
            .join(format!("worktree-{}.lock", options.name)),
    )?;
    // 拿锁后二次检查目标路径：同名前序请求可能已在锁内完成创建——立即报错
    // 且绝不触发回滚。
    if fs::symlink_metadata(&wt_path).is_ok() {
        return Err(WtfsError::Other(format!(
            "worktree 目标路径已存在: {}",
            wt_path.display()
        )));
    }

    // 7. 注册空 worktree（--no-checkout）：回滚守卫只在命令成功返回后才
    //    armed——命令自身失败（如 -b 分支已存在）绝不动任何既有目录，仅补
    //    一次 prune 回收注册半途残骸（守卫绝不删除非本次创建的目录）。
    let mut guard = RollbackGuard {
        repo_root: options.repo_root.to_path_buf(),
        wt_path: wt_path.clone(),
        branch: options.branch.map(str::to_owned),
        branch_created: false,
        armed: false,
    };
    let mut args: Vec<OsString> = vec![
        OsStr::new("worktree").to_os_string(),
        OsStr::new("add").to_os_string(),
        OsStr::new("--no-checkout").to_os_string(),
    ];
    match options.branch {
        Some(branch) if options.create_branch => {
            args.push(OsStr::new("-b").to_os_string());
            args.push(OsStr::new(branch).to_os_string());
            args.push(wt_path.as_os_str().to_os_string());
            args.push(OsStr::new(options.base).to_os_string());
        }
        Some(branch) => {
            args.push(wt_path.as_os_str().to_os_string());
            args.push(OsStr::new(branch).to_os_string());
        }
        None => {
            args.push(OsStr::new("--detach").to_os_string());
            args.push(wt_path.as_os_str().to_os_string());
            args.push(OsStr::new(options.base).to_os_string());
        }
    }
    if let Err(err) = git::git_run(&args, Some(options.repo_root), git::DEFAULT_GIT_TIMEOUT) {
        let _ = git::git_run(
            &["worktree", "prune"],
            Some(options.repo_root),
            git::DEFAULT_GIT_TIMEOUT,
        );
        return Err(err);
    }
    guard.armed = true;
    if options.create_branch {
        // 只有 -b 命令成功返回后才标记：失败回滚绝不误删用户原有分支。
        guard.branch_created = true;
    }

    // 8. 起注入点：注册成功后失败即由守卫在同名锁保护下回滚
    //    （目录 + 注册 + 新建分支）。
    inject_failure(FailInjection::AfterGitWorktreeAdd, injection)?;

    // 9. 解析新 worktree 的实际 gitdir（`rev-parse --git-dir`；相对路径按
    //    wt_path 转绝对）。
    let raw_gitdir = git::git_output(
        &["rev-parse", "--git-dir"],
        Some(&wt_path),
        git::DEFAULT_GIT_TIMEOUT,
    )?;
    let mut wt_gitdir = PathBuf::from(raw_gitdir);
    if !wt_gitdir.is_absolute() {
        wt_gitdir = wt_path.join(wt_gitdir);
    }

    // 10. reflink 克隆模板树 + 单遍 fstat。
    let stats = clone_tree_and_stat(&ready.tree_path, &wt_path, &manifest)?;
    inject_failure(FailInjection::AfterClone, injection)?;

    // 11. DIRC v2 合成 + 原子直写 index。
    let dirc_bytes = build_dirc_v2(&manifest, &stats)?;
    write_index_atomic(&wt_gitdir, &dirc_bytes)?;
    inject_failure(FailInjection::AfterWriteIndex, injection)?;

    // 12. 未跟踪构建产物预热（best-effort，绝不阻断主流程）。
    let (warmed_dirs, warmup) = warmup::warmup_artifacts(options.repo_root, &wt_path);
    inject_failure(FailInjection::AfterWarmup, injection)?;

    // 13. 干净度自检：跟踪树必须 100% 干净（预热目录是未跟踪文件，被
    //     --untracked-files=no 排除），非空说明克隆/index 有错，回滚重来。
    let status = git::git_output(
        &["status", "--porcelain", "--untracked-files=no"],
        Some(&wt_path),
        git::DEFAULT_GIT_TIMEOUT,
    )?;
    if !status.is_empty() {
        return Err(WtfsError::Other(format!(
            "worktree 跟踪树不干净（克隆或 index 与 HEAD 不一致）:\n{status}"
        )));
    }

    // 14. 解除守卫，返回结果（name_lock 随作用域释放）。
    guard.disarm();
    let _ = name_lock;
    Ok(WorktreeAddResult {
        name: options.name.to_owned(),
        path: wt_path,
        branch: options.branch.map(str::to_owned),
        commit,
        template_reused: ready.reused,
        warmed_dirs,
        warmup,
    })
}

/// 触发故障注入：请求点命中时返回注入错误（守卫 Drop 完成回滚）。
fn inject_failure(point: FailInjection, requested: FailInjection) -> Result<()> {
    if point == requested {
        return Err(WtfsError::Other(format!(
            "fail-injection: {point:?}（触发原子回滚）"
        )));
    }
    Ok(())
}

/// `wtfs worktree-remove`（规格 §3.5）：注销并删除 worktree，零残留才返回成功。
///
/// 返回被删除的 `<wt>` 路径；重试 3 次 `git worktree remove --force` 后仍存在
/// 则兜底 `remove_dir_all`（文件/软链 `remove_file`）+ `git worktree prune`；
/// 最终仍存在返回 [`WtfsError`]（非零退出码，绝不虚报成功）。
pub fn worktree_remove(repo_root: &Path, name: &str) -> Result<PathBuf> {
    fs_ops::ensure_valid_worktree_name(name)?;
    let wt_path = repo_root.join(".tower").join("worktrees").join(name);
    for _ in 0..REMOVE_RETRY_TIMES {
        if fs::symlink_metadata(&wt_path).is_err() {
            break;
        }
        let removed = git::git_run(
            &[
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--force"),
                wt_path.as_os_str(),
            ],
            Some(repo_root),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .is_ok();
        if removed && fs::symlink_metadata(&wt_path).is_err() {
            break;
        }
        thread::sleep(REMOVE_RETRY_INTERVAL);
    }
    if let Ok(meta) = fs::symlink_metadata(&wt_path) {
        if meta.is_dir() {
            fs::remove_dir_all(&wt_path)?;
        } else {
            fs::remove_file(&wt_path)?;
        }
    }
    if fs::symlink_metadata(&wt_path).is_err() {
        // 目录已彻底不存在：再 prune 一次确保零注册残留。
        let _ = git::git_run(
            &["worktree", "prune"],
            Some(repo_root),
            git::DEFAULT_GIT_TIMEOUT,
        );
        return Ok(wt_path);
    }
    Err(WtfsError::Other(format!(
        "worktree 删除后仍存在: {}",
        wt_path.display()
    )))
}

/// `wtfs worktree-status`（规格 §3.5）：`ok` 恒为 `true`，`registered` 反映
/// `<wt>/.git` 是否指向 `<git_common_dir>/worktrees/` 下的有效管理目录。
pub fn worktree_status(
    repo_root: &Path,
    git_common_dir: &Path,
    name: &str,
) -> Result<WorktreeStatusResult> {
    fs_ops::ensure_valid_worktree_name(name)?;
    let wt_path = repo_root.join(".tower").join("worktrees").join(name);
    let registered = is_registered_cow_worktree(&wt_path, git_common_dir);
    Ok(WorktreeStatusResult {
        ok: true,
        name: name.to_owned(),
        registered,
        source: "cow".to_owned(),
    })
}

/// 注册判定（对齐 Windows `master` `is_registered_git_worktree` 与规格 §3.5，
/// 并引入主力档沙箱零信任加固）：在调用任何 `git -C <wt>` 之前，先在纯 Rust 中完成
/// `<wt>/.git` 常规文件与双向 `gitdir` 指针校验（杜绝工作区 `.git` 调包触发宿主机
/// `git` RCE），再做 `git rev-parse --git-dir` 二次确认。
fn is_registered_cow_worktree(wt_path: &Path, git_common_dir: &Path) -> bool {
    if crate::sandbox::quarantine::verify_worktree_dot_git(wt_path, git_common_dir).is_err() {
        return false;
    }
    let Ok(raw) = git::git_output(
        &["rev-parse", "--git-dir"],
        Some(wt_path),
        git::DEFAULT_GIT_TIMEOUT,
    ) else {
        return false;
    };
    let mut resolved = PathBuf::from(raw);
    if !resolved.is_absolute() {
        resolved = wt_path.join(resolved);
    }
    if !resolved.is_dir() {
        return false;
    }
    let (Ok(canon_dir), Ok(canon_common)) =
        (resolved.canonicalize(), git_common_dir.canonicalize())
    else {
        return false;
    };
    // 严格位于 `<git_common_dir>/worktrees/` **之下**：`.git` 指针若错误直接
    // 指向 worktrees 管理目录本身，绝不能误判为已注册。
    let admin_root = canon_common.join("worktrees");
    canon_dir != admin_root && canon_dir.starts_with(&admin_root)
}

/// `git worktree remove --force` 重试 + `remove_dir_all` 兜底 + `prune`
/// （回滚守卫与 [`worktree_remove`] 共用，任何失败路径零残留）。
fn force_remove_worktree(repo_root: &Path, wt_path: &Path) {
    for _ in 0..REMOVE_RETRY_TIMES {
        if fs::symlink_metadata(wt_path).is_err() {
            break;
        }
        let removed = git::git_run(
            &[
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--force"),
                wt_path.as_os_str(),
            ],
            Some(repo_root),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .is_ok();
        if removed && fs::symlink_metadata(wt_path).is_err() {
            break;
        }
        thread::sleep(REMOVE_RETRY_INTERVAL);
    }
    if let Ok(meta) = fs::symlink_metadata(wt_path) {
        if meta.is_dir() {
            let _ = fs::remove_dir_all(wt_path);
        } else {
            let _ = fs::remove_file(wt_path);
        }
    }
    let _ = git::git_run(
        &["worktree", "prune"],
        Some(repo_root),
        git::DEFAULT_GIT_TIMEOUT,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TEMPLATES_DIR;
    use std::sync::Arc;
    use std::sync::Barrier;

    /// XFS（支持 FICLONE）测试临时根：workspace 的 `target/test-tmp`。
    /// `normalize_path` 消除 `../..`——git 子进程输出的是规范化路径，
    /// 测试中的正向路径断言必须与其逐字一致。
    fn cow_tempdir(label: &str) -> tempfile::TempDir {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        std::fs::create_dir_all(&root).unwrap();
        let root = fs_ops::normalize_path(&root);
        tempfile::Builder::new()
            .prefix(&format!("wtfs-worktree-{label}-"))
            .tempdir_in(root)
            .unwrap()
    }

    fn git_run(args: &[&str], cwd: Option<&Path>) {
        git::git_run(args, cwd, git::DEFAULT_GIT_TIMEOUT).unwrap();
    }

    fn commit_all(repo: &Path, message: &str) -> String {
        git_run(&["add", "-A"], Some(repo));
        git_run(
            &[
                "-c",
                "user.email=wtfs-test@example.invalid",
                "-c",
                "user.name=wtfs-test",
                "commit",
                "-q",
                "-m",
                message,
            ],
            Some(repo),
        );
        git::resolve_commit(repo, "HEAD").unwrap()
    }

    /// 建最小测试仓库（两个跟踪文件）+ `.tower/comms` 工作区。
    fn init_repo(dir: &Path, name: &str) -> PathBuf {
        let repo = dir.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        git_run(&["init", "-q", "-b", "main", repo.to_str().unwrap()], None);
        std::fs::write(repo.join("a.txt"), "alpha\n").unwrap();
        std::fs::write(repo.join("b.txt"), "beta\n").unwrap();
        let commit = commit_all(&repo, "init");
        std::fs::create_dir_all(repo.join(".tower/comms")).unwrap();
        let _ = commit;
        repo
    }

    fn layout(repo: &Path) -> (PathBuf, PathBuf) {
        (
            fs_ops::normalize_path(&repo.join(".git")),
            fs_ops::normalize_path(&repo.join(".git")).join("wtfs"),
        )
    }

    fn add_options<'a>(
        repo: &'a Path,
        git_common_dir: &'a Path,
        store_root: &'a Path,
        name: &'a str,
        branch: Option<&'a str>,
        create_branch: bool,
    ) -> WorktreeAddOptions<'a> {
        WorktreeAddOptions {
            repo_root: repo,
            git_common_dir,
            store_root,
            name,
            base: "HEAD",
            branch,
            create_branch,
        }
    }

    /// 断言 worktree 完全不存在：目录零残留 + 注册零残留。
    fn assert_gone(repo: &Path, name: &str) {
        let wt_path = repo.join(".tower").join("worktrees").join(name);
        assert!(
            fs::symlink_metadata(&wt_path).is_err(),
            "{name} 目录应已删除"
        );
        let list = git::git_output(
            &["worktree", "list", "--porcelain"],
            Some(repo),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert!(
            !list.contains(&wt_path.display().to_string()),
            "{name} 注册应已清除: {list}"
        );
    }

    fn branch_exists(repo: &Path, branch: &str) -> bool {
        let spec = format!("refs/heads/{branch}");
        git::git_run(
            &["rev-parse", "--verify", &spec],
            Some(repo),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .is_ok()
    }

    #[test]
    fn worktree_add_detached_full_pipeline_is_clean() {
        let dir = cow_tempdir("add-detached");
        let repo = init_repo(dir.path(), "repo");
        let (common, store) = layout(&repo);

        let options = add_options(&repo, &common, &store, "wt-a", None, false);
        let result = worktree_add(&options).unwrap();
        assert_eq!(result.name, "wt-a");
        assert_eq!(result.branch, None);
        assert_eq!(result.commit.len(), 40);
        assert!(!result.template_reused, "首建应新建模板");
        let wt = repo.join(".tower/worktrees/wt-a");
        assert_eq!(result.path, wt);
        assert_eq!(
            std::fs::read_to_string(wt.join("a.txt")).unwrap(),
            "alpha\n",
            "克隆内容应与 HEAD 一致"
        );
        // git 全链路干净。
        let status = git::git_output(
            &["status", "--porcelain"],
            Some(&wt),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert!(status.is_empty(), "status 应为空: {status:?}");
        // worktree-status 报告已注册。
        let status = worktree_status(&repo, &common, "wt-a").unwrap();
        assert!(status.ok);
        assert!(status.registered);
        assert_eq!(status.source, "cow");
        // 模板已就位（后续复用）。
        assert!(store.join(TEMPLATES_DIR).join(&result.commit).is_dir());
    }

    #[test]
    fn worktree_add_branch_modes() {
        let dir = cow_tempdir("add-branch");
        let repo = init_repo(dir.path(), "repo");
        let (common, store) = layout(&repo);

        // --create-branch 新建分支。
        let options = add_options(&repo, &common, &store, "wt-b1", Some("task-1"), true);
        let result = worktree_add(&options).unwrap();
        assert_eq!(result.branch.as_deref(), Some("task-1"));
        let head = git::git_output(
            &["rev-parse", "--abbrev-ref", "HEAD"],
            Some(&repo.join(".tower/worktrees/wt-b1")),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert_eq!(head, "task-1");

        // 检出已有分支。
        git_run(&["branch", "feature"], Some(&repo));
        let options = add_options(&repo, &common, &store, "wt-b2", Some("feature"), false);
        let result = worktree_add(&options).unwrap();
        assert_eq!(result.branch.as_deref(), Some("feature"));
        let head = git::git_output(
            &["rev-parse", "--abbrev-ref", "HEAD"],
            Some(&repo.join(".tower/worktrees/wt-b2")),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert_eq!(head, "feature");

        // 二次建同 commit worktree 应命中模板缓存。
        let options = add_options(&repo, &common, &store, "wt-b3", None, false);
        let result = worktree_add(&options).unwrap();
        assert!(result.template_reused, "同 commit 二次建应复用模板");
    }

    #[test]
    fn worktree_add_rejects_invalid_input_without_side_effects() {
        let dir = cow_tempdir("add-invalid");
        let repo = init_repo(dir.path(), "repo");
        let (common, store) = layout(&repo);

        // create_branch 缺 branch。
        let options = add_options(&repo, &common, &store, "wt-x", None, true);
        let err = worktree_add(&options).unwrap_err();
        assert!(err.to_string().contains("--create-branch"), "实际: {err:?}");
        // 非法名称。
        for name in ["", "a/b", ".."] {
            let options = add_options(&repo, &common, &store, name, None, false);
            assert!(
                matches!(
                    worktree_add(&options),
                    Err(WtfsError::InvalidWorktreeName(_))
                ),
                "{name:?} 应报 InvalidWorktreeName"
            );
        }
        // base 无法解析。
        let options = add_options(&repo, &common, &store, "wt-x", None, false);
        let mut bad = options;
        bad.base = "no-such-ref";
        assert!(worktree_add(&bad).is_err());
        assert!(!repo.join(".tower/worktrees/wt-x").exists());

        // 目标路径已存在（普通目录）：立即报错且绝不回滚误删。
        let occupied = repo.join(".tower/worktrees/wt-x");
        std::fs::create_dir_all(&occupied).unwrap();
        std::fs::write(occupied.join("precious.txt"), "do-not-delete").unwrap();
        let err = worktree_add(&options).unwrap_err();
        assert!(err.to_string().contains("已存在"), "实际: {err:?}");
        assert_eq!(
            std::fs::read_to_string(occupied.join("precious.txt")).unwrap(),
            "do-not-delete",
            "既有目录绝不被回滚误删"
        );

        // 目标路径已存在（悬空 symlink）：同样报错不误删。
        let dangling = repo.join(".tower/worktrees/wt-dangling");
        std::os::unix::fs::symlink("nowhere-target", &dangling).unwrap();
        let options = add_options(&repo, &common, &store, "wt-dangling", None, false);
        let err = worktree_add(&options).unwrap_err();
        assert!(err.to_string().contains("已存在"), "实际: {err:?}");
        assert!(fs::symlink_metadata(&dangling).is_ok(), "悬空 symlink 保留");
    }

    #[test]
    fn fail_injection_rollback_leaves_zero_residue() {
        let dir = cow_tempdir("rollback");
        let repo = init_repo(dir.path(), "repo");
        let (common, store) = layout(&repo);

        for (index, injection) in [
            FailInjection::AfterGitWorktreeAdd,
            FailInjection::AfterClone,
            FailInjection::AfterWriteIndex,
            FailInjection::AfterWarmup,
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("wt-fail-{index}");
            let branch = format!("task-fail-{index}");
            let options = add_options(&repo, &common, &store, &name, Some(&branch), true);
            let err = worktree_add_with_injection(&options, injection).unwrap_err();
            assert!(
                err.to_string().contains("fail-injection"),
                "{injection:?} 应触发注入错误: {err:?}"
            );
            // 目录、注册、新建分支全部回滚。
            assert_gone(&repo, &name);
            assert!(!branch_exists(&repo, &branch), "新建分支 {branch} 应已删除");
        }
    }

    #[test]
    fn create_branch_already_exists_never_deletes_existing_branch() {
        let dir = cow_tempdir("branch-exists");
        let repo = init_repo(dir.path(), "repo");
        let (common, store) = layout(&repo);
        git_run(&["branch", "dup"], Some(&repo));
        // 给原分支一个独立 commit，证明绝不会被误删。
        let wt_keep = repo.join(".tower/worktrees/wt-keep");
        std::fs::create_dir_all(repo.join(".tower/worktrees")).unwrap();
        git_run(
            &[
                "worktree",
                "add",
                "--no-checkout",
                "-b",
                "precious",
                wt_keep.to_str().unwrap(),
                "HEAD",
            ],
            Some(&repo),
        );

        // 库 API：--create-branch 但分支已存在 → 失败且原分支完好。
        let options = add_options(&repo, &common, &store, "wt-dup", Some("dup"), true);
        assert!(worktree_add(&options).is_err());
        assert!(branch_exists(&repo, "dup"), "原有分支 dup 绝不被误删");
        assert_gone(&repo, "wt-dup");
        assert!(branch_exists(&repo, "precious"), "precious 分支完好");
        // 钉住 precious 的真实 worktree 同样完好（回滚绝不波及无关 worktree）。
        let status = worktree_status(&repo, &common, "wt-keep").unwrap();
        assert!(status.registered, "wt-keep 应保持注册");
    }

    /// 并发同名 worktree-add：失败方绝不回滚误删成功方已完成的 worktree。
    ///
    /// 快路径（模板已预热）与慢路径（冷建模板）两个线程同时创建同名
    /// `wt-race`：同名互斥锁保证恰好一个成功、另一个报"已存在"，且成功方的
    /// 目录 / 注册 / 分支始终完好（R1 P2-1 核心回归点）。
    #[test]
    fn concurrent_same_name_add_loser_never_deletes_winner() {
        let dir = cow_tempdir("name-race");
        let repo = init_repo(dir.path(), "repo");
        let (common, store) = layout(&repo);

        // 预热 commit_a 模板（快路径）；commit_b 留作冷建（慢路径）。
        let commit_a = git::resolve_commit(&repo, "HEAD").unwrap();
        TemplatePool::new(&repo, &common, &store)
            .ensure_template(&commit_a)
            .unwrap();
        std::fs::write(repo.join("slow.txt"), "slow\n").unwrap();
        let commit_b = commit_all(&repo, "second");

        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for (index, commit) in [commit_a.clone(), commit_b.clone()].into_iter().enumerate() {
            let barrier = Arc::clone(&barrier);
            let repo = repo.clone();
            let common = common.clone();
            let store = store.clone();
            handles.push(std::thread::spawn(move || {
                let branch = format!("task-race-{index}");
                let options = WorktreeAddOptions {
                    repo_root: &repo,
                    git_common_dir: &common,
                    store_root: &store,
                    name: "wt-race",
                    base: &commit,
                    branch: Some(&branch),
                    create_branch: true,
                };
                barrier.wait();
                let result = worktree_add(&options);
                (branch, result)
            }));
        }

        let mut outcomes = Vec::new();
        for handle in handles {
            outcomes.push(handle.join().unwrap());
        }
        let winners: Vec<_> = outcomes.iter().filter(|(_, r)| r.is_ok()).collect();
        let losers: Vec<_> = outcomes.iter().filter(|(_, r)| r.is_err()).collect();
        assert_eq!(winners.len(), 1, "同名并发应恰好一个成功");
        assert_eq!(losers.len(), 1, "同名并发应恰好一个失败");
        let loser_error = losers[0].1.as_ref().unwrap_err().to_string();
        assert!(
            loser_error.contains("已存在"),
            "失败方应报目标路径已存在: {loser_error}"
        );

        // 成功方完好：目录 / 注册 / 分支 / 内容。
        let (winner_branch, winner) = (&winners[0].0, winners[0].1.as_ref().unwrap());
        assert_eq!(winner.name, "wt-race");
        let wt = repo.join(".tower/worktrees/wt-race");
        assert!(wt.is_dir(), "成功方 worktree 目录必须完好");
        let list = git::git_output(
            &["worktree", "list", "--porcelain"],
            Some(&repo),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert!(list.contains(&wt.display().to_string()), "成功方注册完好");
        assert!(branch_exists(&repo, winner_branch), "成功方分支应存在");
        // 内容与成功方的 base commit 一致（含或不含 slow.txt）。
        assert_eq!(
            wt.join("slow.txt").is_file(),
            winner.commit == commit_b,
            "成功方内容应与所选 commit 一致"
        );

        // 失败方零残留：其分支从未创建。
        let loser_branch = &losers[0].0;
        assert!(!branch_exists(&repo, loser_branch), "失败方分支不应存在");
        // 双方都结束后成功方依然完好（误删回归点）。
        let status = worktree_status(&repo, &common, "wt-race").unwrap();
        assert!(status.registered, "双方结束后成功方必须保持注册");
    }

    #[test]
    fn worktree_remove_and_status_contract() {
        let dir = cow_tempdir("remove-status");
        let repo = init_repo(dir.path(), "repo");
        let (common, store) = layout(&repo);

        let options = add_options(&repo, &common, &store, "wt-r", None, false);
        worktree_add(&options).unwrap();
        let wt = repo.join(".tower/worktrees/wt-r");

        // 已注册 / 假目录 / 未注册。
        let status = worktree_status(&repo, &common, "wt-r").unwrap();
        assert!(status.registered);

        std::fs::create_dir_all(repo.join(".tower/worktrees/wt-fake")).unwrap();
        std::fs::write(
            repo.join(".tower/worktrees/wt-fake/.git"),
            format!("gitdir: {}", common.display()),
        )
        .unwrap();
        let status = worktree_status(&repo, &common, "wt-fake").unwrap();
        assert!(!status.registered, "指向主 .git 的假目录不算注册");
        assert_eq!(status.source, "cow");

        let status = worktree_status(&repo, &common, "wt-absent").unwrap();
        assert!(status.ok);
        assert!(!status.registered);

        // remove：目录与注册同时清除；重复 remove 幂等成功。
        let removed = worktree_remove(&repo, "wt-r").unwrap();
        assert_eq!(removed, wt);
        assert_gone(&repo, "wt-r");
        let status = worktree_status(&repo, &common, "wt-r").unwrap();
        assert!(!status.registered);
        worktree_remove(&repo, "wt-r").unwrap();
        // 非法名称。
        assert!(matches!(
            worktree_remove(&repo, "../escape"),
            Err(WtfsError::InvalidWorktreeName(_))
        ));
    }

    #[test]
    fn worktree_remove_fallback_cleans_unregistered_dir() {
        let dir = cow_tempdir("remove-orphan");
        let repo = init_repo(dir.path(), "repo");
        // 未注册的死目录（GC 场景）：remove 兜底删除并返回成功。
        let orphan = repo.join(".tower/worktrees/wt-orphan");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("data"), b"x").unwrap();
        worktree_remove(&repo, "wt-orphan").unwrap();
        assert_gone(&repo, "wt-orphan");
    }

    /// `.git` 指针错误直接指向 `<git_common_dir>/worktrees` 管理目录本身时，
    /// 绝不能因路径前缀恰好相等而误判为已注册（严格子目录校验的边界）。
    #[test]
    fn is_registered_rejects_gitdir_equal_to_admin_root() {
        let dir = cow_tempdir("admin-root-boundary");
        let repo = init_repo(dir.path(), "repo");
        let (common, _store) = layout(&repo);
        let mount = repo.join(".tower/worktrees");
        std::fs::create_dir_all(&mount).unwrap();

        // 正向对照：真实 linked worktree（gitdir 为 <common>/worktrees/<id>）仍注册。
        let real = mount.join("wt-real");
        git_run(
            &[
                "worktree",
                "add",
                "--detach",
                real.to_str().unwrap(),
                "HEAD",
            ],
            Some(&repo),
        );
        let status = worktree_status(&repo, &common, "wt-real").unwrap();
        assert!(status.registered);

        // 边界：把 <common>/worktrees 本身构造成完整 gitdir（HEAD + objects/refs
        // 复用主仓），并让 wt-boundary/.git 指针直接指向它。
        let admin_root = common.join("worktrees");
        std::os::unix::fs::symlink(common.join("objects"), admin_root.join("objects")).unwrap();
        std::os::unix::fs::symlink(common.join("refs"), admin_root.join("refs")).unwrap();
        std::fs::write(admin_root.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let boundary = mount.join("wt-boundary");
        std::fs::create_dir_all(&boundary).unwrap();
        std::fs::write(
            boundary.join(".git"),
            format!("gitdir: {}", admin_root.display()),
        )
        .unwrap();
        // 测试前提：git 确实接受该指针，且把 gitdir 解析为管理目录本身
        //（若 git 拒绝该指针，rev-parse 失败即自然未注册，本测试无从验证边界）。
        let resolved = git::git_output(
            &["rev-parse", "--git-dir"],
            Some(&boundary),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .expect("git 必须接受指向 <common>/worktrees 本身的 .git 指针");
        let mut resolved = PathBuf::from(resolved);
        if !resolved.is_absolute() {
            resolved = boundary.join(resolved);
        }
        assert_eq!(
            resolved.canonicalize().unwrap(),
            admin_root.canonicalize().unwrap(),
            "git 应把 .git 指针解析为 <common>/worktrees 本身"
        );
        let status = worktree_status(&repo, &common, "wt-boundary").unwrap();
        assert!(
            !status.registered,
            "gitdir 恰为 <common>/worktrees 本身绝不能误判为已注册"
        );
    }
}
