//! dead 目录与过期模板清理（规格 §3.5）。
//!
//! [`plan`] 产出确定性的 [`GcPlan`](crate::types::GcPlan)（按路径排序），
//! [`run_gc`] 在 `locks/gc.lock` 排他锁内执行计划：
//!
//! - 仅清理 `.tower/worktrees/` 下 `wt-` 前缀的 dead 目录（无 `.git` 文件或
//!   未注册，**绝不碰任何非 `wt-` 前缀的目录或文件**）；
//! - 模板保护：被任一活跃 worktree `HEAD` 钉扎、或被 `templates/latest`
//!   指向的模板即使超龄也绝不删除（latest 是热基线）；
//! - 清理超期（`max_age`，取 `READY` mtime，无 `READY` 时取目录 mtime）且
//!   未被引用的模板，以及不在构建中的 `templates/.tmp-*` 残留（用
//!   `template-<commit>.lock` 试锁探测，锁被占用说明正在构建则跳过）；
//! - `dry_run = true` 只报告计划、绝不删除任何文件；实删时单项失败记入
//!   [`GcReport::errors`](crate::types::GcReport) 并继续其余项，删除过
//!   dead 目录后执行一次 `git worktree prune`。

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::error::{Result, WtfsError};
use crate::fs_ops::FileLock;
use crate::git;
use crate::types::{
    GcPlan, GcReport, LATEST_FILE, LOCKS_DIR, READY_FILE, SANDBOX_DIR, TEMPLATES_DIR,
};

/// GC 上下文：仓库与 store 布局路径 + 模板超期阈值。
#[derive(Clone, Copy, Debug)]
pub struct GcContext<'a> {
    /// 主仓库工作树根。
    pub repo_root: &'a Path,
    /// `git rev-parse --git-common-dir` 的归一绝对路径（常规仓库即 `<repo>/.git`）。
    pub git_common_dir: &'a Path,
    /// wtfs store 根（默认 `<git_common_dir>/wtfs/`）。
    pub store_root: &'a Path,
    /// Tower worktree 挂载点（`<repo>/.tower/worktrees`）。
    pub mount_point: &'a Path,
    /// 模板超期阈值：`READY`（或目录）mtime 距今超过该时长且未被引用则清理。
    pub max_age: Duration,
}

/// 产出清理计划（不删除任何文件，仅对 `.tmp-*` 短暂试锁探测是否在构建中）。
///
/// 步骤（规格 §3.5）：
/// 1. 扫描 `mount_point`（不存在视为空）：仅检查 `wt-` 前缀的一级条目，
///    无 `.git` 文件或未注册的加入 `dead_worktrees`；
/// 2. 经 `git::list_worktrees` 采集活跃 worktree `HEAD` 的 `pinned` 集合
///    （一次受控调用，同时供第 1 步的注册校验复用）；
/// 3. 读取 `templates/latest`（trim 后）得到热基线 `latest_commit`；
/// 4. 扫描 `templates/`：`40` 位 hex 目录按钉扎/超期判定，`.tmp-*` 目录按
///    单飞锁探测判定是否正在构建。
///
/// 各列表按路径排序，保证结果确定性。
pub fn plan(ctx: &GcContext<'_>) -> Result<GcPlan> {
    let registered = git::list_worktrees(ctx.repo_root)?;
    let mut gc_plan = GcPlan::default();

    // 1) mount_point 下仅 wt- 前缀一级条目；非 wt- 前缀绝不进计划。
    let mut dead_worktrees = Vec::new();
    if let Some(read) = optional_read_dir(ctx.mount_point)? {
        for entry in read {
            let entry = entry.map_err(WtfsError::Io)?;
            let name = entry.file_name();
            if !name.as_encoded_bytes().starts_with(b"wt-") {
                continue;
            }
            let path = entry.path();
            let has_git_file = path.join(".git").is_file();
            if !has_git_file || !is_registered(&registered, &path) {
                dead_worktrees.push(path);
            }
        }
    }
    dead_worktrees.sort();
    gc_plan.dead_worktrees = dead_worktrees;

    // 2) 活跃 worktree HEAD 钉扎集合（统一小写比较，git 输出恒为小写 hex）。
    let pinned: HashSet<String> = registered
        .iter()
        .filter_map(|entry| entry.head.as_deref())
        .map(str::to_ascii_lowercase)
        .collect();

    // 3) templates/latest 热基线（缺失/空白视为无）。
    let latest = fs::read_to_string(ctx.store_root.join(TEMPLATES_DIR).join(LATEST_FILE))
        .ok()
        .map(|raw| raw.trim().to_ascii_lowercase())
        .filter(|raw| !raw.is_empty());

    // 4) templates/ 扫描（不存在则跳过）。
    let mut stale_templates = Vec::new();
    let mut stale_tmp_dirs = Vec::new();
    if let Some(read) = optional_read_dir(&ctx.store_root.join(TEMPLATES_DIR))? {
        for entry in read {
            let entry = entry.map_err(WtfsError::Io)?;
            if !entry.file_type().map_err(WtfsError::Io)?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if is_hex_name(&name) {
                let lower = name.as_encoded_bytes().to_ascii_lowercase();
                let name_str = String::from_utf8_lossy(&lower).into_owned();
                let is_protected =
                    pinned.contains(&name_str) || latest.as_deref() == Some(name_str.as_str());
                if !is_protected && template_is_stale(&entry.path(), ctx.max_age) {
                    stale_templates.push(entry.path());
                }
            } else if name.as_encoded_bytes().starts_with(b".tmp-")
                && !tmp_dir_is_building(ctx.store_root, &name)
            {
                stale_tmp_dirs.push(entry.path());
            }
        }
    }
    stale_templates.sort();
    stale_tmp_dirs.sort();
    gc_plan.stale_templates = stale_templates;
    gc_plan.stale_tmp_dirs = stale_tmp_dirs;

    // 5) sandbox/ 扫描：清理未持有 `locks/exec-<name>.lock` 的崩溃遗留隔离目录。
    let mut stale_sandbox_dirs = Vec::new();
    if let Some(read) = optional_read_dir(&ctx.store_root.join(SANDBOX_DIR))? {
        for entry in read {
            let entry = entry.map_err(WtfsError::Io)?;
            let name = entry.file_name();
            if !sandbox_dir_is_running(ctx.store_root, &name) {
                stale_sandbox_dirs.push(entry.path());
            }
        }
    }
    stale_sandbox_dirs.sort();
    gc_plan.stale_sandbox_dirs = stale_sandbox_dirs;
    Ok(gc_plan)
}

/// 在 `locks/gc.lock` 排他锁内执行 [`plan`] 并按 `dry_run` 决定是否实删。
///
/// 返回 `(计划, 报告)`：dry-run 只统计（`removed_*` 恒 0）；实删逐项执行，
/// 单项失败记入 `report.errors` 并继续其余项。删除过 dead worktree 时执行
/// 一次 `git worktree prune`（失败同样只记入 errors，不丢弃报告）。
pub fn run_gc(ctx: &GcContext<'_>, dry_run: bool) -> Result<(GcPlan, GcReport)> {
    let lock_path = ctx.store_root.join(LOCKS_DIR).join("gc.lock");
    let _gc_lock = FileLock::acquire_exclusive(&lock_path).map_err(WtfsError::Io)?;
    let gc_plan = plan(ctx)?;
    let total_templates = count_template_dirs(ctx.store_root)?;
    let mut report = GcReport {
        dry_run,
        kept_templates: total_templates.saturating_sub(gc_plan.stale_templates.len() as u64),
        ..GcReport::default()
    };
    if dry_run {
        return Ok((gc_plan, report));
    }

    for path in &gc_plan.dead_worktrees {
        match remove_path(path) {
            Ok(()) => report.removed_worktrees += 1,
            Err(err) => report
                .errors
                .push(format!("删除 dead worktree {} 失败: {err}", path.display())),
        }
    }
    if report.removed_worktrees > 0 {
        if let Err(err) = git::git_run(
            &["worktree", "prune"],
            Some(ctx.repo_root),
            git::DEFAULT_GIT_TIMEOUT,
        ) {
            report
                .errors
                .push(format!("git worktree prune 失败: {err}"));
        }
    }
    for path in &gc_plan.stale_templates {
        match remove_path(path) {
            Ok(()) => report.removed_templates += 1,
            Err(err) => report
                .errors
                .push(format!("删除过期模板 {} 失败: {err}", path.display())),
        }
    }
    for path in &gc_plan.stale_tmp_dirs {
        match remove_path(path) {
            Ok(()) => report.removed_tmp_dirs += 1,
            Err(err) => report
                .errors
                .push(format!("删除构建残留 {} 失败: {err}", path.display())),
        }
    }
    for path in &gc_plan.stale_sandbox_dirs {
        match remove_path(path) {
            Ok(()) => report.removed_sandbox_dirs += 1,
            Err(err) => report
                .errors
                .push(format!("删除沙箱残留 {} 失败: {err}", path.display())),
        }
    }
    report.kept_templates = total_templates.saturating_sub(report.removed_templates);
    Ok((gc_plan, report))
}

/// 目录不存在返回 `None`（视为空），其余错误上抛。
fn optional_read_dir(dir: &Path) -> std::io::Result<Option<fs::ReadDir>> {
    match fs::read_dir(dir) {
        Ok(read) => Ok(Some(read)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// 名称为 `40` 位 hex（git sha1 宽度）判定，按原始字节比较。
fn is_hex_name(name: &OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    bytes.len() == 40 && bytes.iter().all(u8::is_ascii_hexdigit)
}

/// 从 `.tmp-` 目录名尾部解析 `40` 位 hex commit（解析不出返回 `None`）。
fn trailing_hex_commit(name: &OsStr) -> Option<String> {
    let bytes = name.as_encoded_bytes();
    let tail = bytes.len().checked_sub(40)?;
    let tail = &bytes[tail..];
    if !tail.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    String::from_utf8(tail.to_vec()).ok()
}

/// 注册校验：先按未解引用的归一路径精确比对（与 `git::is_registered_worktree`
/// 同语义），再以 canonicalize 双方兜底——repo_root 路径含符号链接时，
/// git 登记路径与 `mount_point` 拼接路径可能文本不同（M1 审查提示）。
fn is_registered(registered: &[git::WorktreeEntry], path: &Path) -> bool {
    let target = crate::fs_ops::normalize_path(path);
    if registered.iter().any(|entry| entry.path == target) {
        return true;
    }
    let Ok(canon) = path.canonicalize() else {
        return false;
    };
    registered.iter().any(|entry| {
        entry
            .path
            .canonicalize()
            .is_ok_and(|canon_entry| canon_entry == canon)
    })
}

/// 模板超期判定：取 `READY` mtime（无 `READY` 或不可读时回落目录 mtime），
/// mtime 距今超过 `max_age` 即超期；mtime 不可读或位于未来时保守保留。
fn template_is_stale(dir: &Path, max_age: Duration) -> bool {
    let Some(mtime) = fs::symlink_metadata(dir.join(READY_FILE))
        .or_else(|_| fs::symlink_metadata(dir))
        .ok()
        .and_then(|meta| meta.modified().ok())
    else {
        return false;
    };
    SystemTime::now()
        .duration_since(mtime)
        .map(|age| age >= max_age)
        .unwrap_or(false)
}

/// `.tmp-*` 是否正在构建：能从目录名尾部解析出 commit 时，试锁
/// `locks/template-<commit>.lock`——锁被占用（或探测失败）即视为正在构建。
fn tmp_dir_is_building(store_root: &Path, name: &OsStr) -> bool {
    let Some(commit) = trailing_hex_commit(name) else {
        return false;
    };
    let lock_path = store_root
        .join(LOCKS_DIR)
        .join(format!("template-{commit}.lock"));
    match FileLock::try_acquire_exclusive(&lock_path) {
        // 我们抢到了锁 → 无人构建（guard 随即释放）；探测失败（如锁路径异常）
        // 保守视为正在构建，绝不误删。
        Ok(Some(_guard)) => false,
        Ok(None) => true,
        Err(_) => true,
    }
}

/// `sandbox/<name>` 是否正在被 `wtfs exec` 使用：试锁 `locks/exec-<name>.lock`，
/// 锁被占用或探测失败一律保守保留。
fn sandbox_dir_is_running(store_root: &Path, name: &OsStr) -> bool {
    let Some(name_str) = name.to_str() else {
        return true;
    };
    let lock_path = store_root
        .join(LOCKS_DIR)
        .join(format!("exec-{name_str}.lock"));
    match FileLock::try_acquire_exclusive(&lock_path) {
        Ok(Some(_guard)) => false,
        Ok(None) => true,
        Err(_) => true,
    }
}

/// 统计 `templates/` 下 `40` 位 hex 模板目录数（即 [`plan`] 的候选全集）。
fn count_template_dirs(store_root: &Path) -> Result<u64> {
    let read = match fs::read_dir(store_root.join(TEMPLATES_DIR)) {
        Ok(read) => read,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err.into()),
    };
    let mut count = 0u64;
    for entry in read {
        let entry = entry.map_err(WtfsError::Io)?;
        if is_hex_name(&entry.file_name()) && entry.file_type().map_err(WtfsError::Io)?.is_dir() {
            count += 1;
        }
    }
    Ok(count)
}

/// 删除单个计划项：目录 `remove_dir_all`、其余 `remove_file`；已被并发删除
/// （`ENOENT`）视为成功（幂等）。
fn remove_path(path: &Path) -> std::io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::fs_ops;

    const DAY_SECS: i64 = 24 * 3600;

    /// 建最小仓库 + `.tower/worktrees` 挂载点 + `.git/wtfs` store 布局。
    /// GC 不做 FICLONE，临时目录直接用 tmpfs 即可。
    fn init_gc_repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        git::git_run(
            &["init", "-q", "-b", "main", repo.to_str().unwrap()],
            None,
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        git::git_run(
            &[
                "-c",
                "user.email=wtfs-test@example.invalid",
                "-c",
                "user.name=wtfs-test",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
            Some(&repo),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        fs::create_dir_all(repo.join(".tower/worktrees")).unwrap();
        fs::create_dir_all(repo.join(".git/wtfs/templates")).unwrap();
        (dir, repo)
    }

    struct CtxPaths {
        git_common_dir: PathBuf,
        mount_point: PathBuf,
        store_root: PathBuf,
    }

    fn ctx_paths(repo: &Path) -> CtxPaths {
        CtxPaths {
            git_common_dir: repo.join(".git"),
            mount_point: repo.join(".tower/worktrees"),
            store_root: repo.join(".git/wtfs"),
        }
    }

    fn gc_ctx<'a>(repo: &'a Path, paths: &'a CtxPaths, max_age: Duration) -> GcContext<'a> {
        GcContext {
            repo_root: repo,
            git_common_dir: &paths.git_common_dir,
            store_root: &paths.store_root,
            mount_point: &paths.mount_point,
            max_age,
        }
    }

    fn fake_sha(tag: u8) -> String {
        format!("{tag:02x}").repeat(20)
    }

    fn mk_template(store_root: &Path, sha: &str) -> PathBuf {
        let dir = store_root.join("templates").join(sha);
        fs::create_dir_all(dir.join("tree")).unwrap();
        fs::write(dir.join("READY"), "ready").unwrap();
        dir
    }

    fn backdate(path: &Path, days_ago: i64) {
        let file = File::open(path).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        fs_ops::set_mtime_fd(&file, now - days_ago * DAY_SECS, 0).unwrap();
    }

    #[test]
    fn dead_wt_dirs_removed_and_non_wt_prefix_untouched() {
        let (_guard, repo) = init_gc_repo();
        let paths = ctx_paths(&repo);
        let wt = &paths.mount_point;
        fs::create_dir_all(wt.join("wt-dead-nogit/deep")).unwrap();
        fs::write(wt.join("wt-dead-nogit/deep/data"), b"x").unwrap();
        fs::create_dir(wt.join("wt-unregistered")).unwrap();
        fs::write(wt.join("wt-unregistered/.git"), "gitdir: /nonexistent").unwrap();
        fs::write(wt.join("wt-loose-file"), b"loose").unwrap();
        fs::create_dir(wt.join("keep-me")).unwrap();
        fs::write(wt.join("keep-me/data"), b"keep").unwrap();
        fs::write(wt.join("manual"), b"manual entry").unwrap();

        let ctx = gc_ctx(&repo, &paths, Duration::from_secs(7 * DAY_SECS as u64));
        let (gc_plan, report) = run_gc(&ctx, false).unwrap();

        assert_eq!(gc_plan.dead_worktrees.len(), 3);
        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
        assert_eq!(report.removed_worktrees, 3);
        assert!(!wt.join("wt-dead-nogit").exists());
        assert!(!wt.join("wt-unregistered").exists());
        assert!(!wt.join("wt-loose-file").exists());
        assert!(wt.join("keep-me").exists(), "非 wt- 前缀目录绝不触碰");
        assert!(wt.join("manual").exists(), "非 wt- 前缀文件绝不触碰");
    }

    #[test]
    fn registered_worktree_is_protected() {
        let (_guard, repo) = init_gc_repo();
        let paths = ctx_paths(&repo);
        let live = paths.mount_point.join("wt-live");
        git::git_run(
            &[
                "worktree",
                "add",
                "--detach",
                live.to_str().unwrap(),
                "HEAD",
            ],
            Some(&repo),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();

        let ctx = gc_ctx(&repo, &paths, Duration::from_secs(7 * DAY_SECS as u64));
        let (gc_plan, report) = run_gc(&ctx, false).unwrap();
        assert!(gc_plan.dead_worktrees.is_empty());
        assert_eq!(report.removed_worktrees, 0);
        assert!(live.join(".git").is_file(), "活跃注册 worktree 必须保留");
    }

    #[test]
    fn head_pinned_and_latest_templates_are_protected_even_if_expired() {
        let (_guard, repo) = init_gc_repo();
        let paths = ctx_paths(&repo);
        let head = git::resolve_commit(&repo, "HEAD").unwrap();
        let latest_sha = fake_sha(0x5e);
        fs::write(paths.store_root.join("templates/latest"), &latest_sha).unwrap();
        mk_template(&paths.store_root, &head);
        mk_template(&paths.store_root, &latest_sha);
        // 即使超龄（READY mtime 30 天前）也被 HEAD/latest 钉扎保护。
        backdate(
            &paths.store_root.join("templates").join(&head).join("READY"),
            30,
        );
        backdate(
            &paths
                .store_root
                .join("templates")
                .join(&latest_sha)
                .join("READY"),
            30,
        );

        let ctx = gc_ctx(&repo, &paths, Duration::from_secs(DAY_SECS as u64));
        let (gc_plan, report) = run_gc(&ctx, false).unwrap();
        assert!(gc_plan.stale_templates.is_empty(), "钉扎模板不应进入计划");
        assert_eq!(report.removed_templates, 0);
        assert_eq!(report.kept_templates, 2);
        assert!(paths.store_root.join("templates").join(&head).exists());
        assert!(
            paths
                .store_root
                .join("templates")
                .join(&latest_sha)
                .exists()
        );
        assert_eq!(
            fs::read_to_string(paths.store_root.join("templates/latest"))
                .unwrap()
                .trim(),
            latest_sha,
            "latest 基线文件绝不触碰"
        );
    }

    #[test]
    fn stale_template_and_tmp_residue_are_removed() {
        let (_guard, repo) = init_gc_repo();
        let paths = ctx_paths(&repo);
        let head = git::resolve_commit(&repo, "HEAD").unwrap();
        let stale_sha = fake_sha(0xd3);
        let tmp_sha = fake_sha(0x7f);
        mk_template(&paths.store_root, &head); // 主 worktree HEAD 钉扎 → 保留
        let stale_dir = mk_template(&paths.store_root, &stale_sha);
        backdate(&stale_dir.join("READY"), 30);
        let tmp_dir = paths
            .store_root
            .join("templates")
            .join(format!(".tmp-42-{tmp_sha}"));
        fs::create_dir_all(tmp_dir.join("tree")).unwrap();

        let ctx = gc_ctx(&repo, &paths, Duration::from_secs(DAY_SECS as u64));
        let (gc_plan, report) = run_gc(&ctx, false).unwrap();

        assert_eq!(gc_plan.stale_templates, vec![stale_dir.clone()]);
        assert_eq!(gc_plan.stale_tmp_dirs, vec![tmp_dir.clone()]);
        assert_eq!(report.removed_templates, 1);
        assert_eq!(report.removed_tmp_dirs, 1);
        assert_eq!(report.kept_templates, 1, "只剩 HEAD 钉扎模板");
        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
        assert!(!stale_dir.exists());
        assert!(!tmp_dir.exists());
        assert!(paths.store_root.join("templates").join(&head).exists());
    }

    #[test]
    fn dry_run_reports_plan_without_deleting_anything() {
        let (_guard, repo) = init_gc_repo();
        let paths = ctx_paths(&repo);
        let head = git::resolve_commit(&repo, "HEAD").unwrap();
        let stale_sha = fake_sha(0xa1);
        let tmp_sha = fake_sha(0xb2);
        mk_template(&paths.store_root, &head);
        let stale_dir = mk_template(&paths.store_root, &stale_sha);
        backdate(&stale_dir.join("READY"), 30);
        let dead = paths.mount_point.join("wt-dead");
        fs::create_dir_all(&dead).unwrap();
        let tmp_dir = paths
            .store_root
            .join("templates")
            .join(format!(".tmp-7-{tmp_sha}"));
        fs::create_dir_all(&tmp_dir).unwrap();

        let ctx = gc_ctx(&repo, &paths, Duration::from_secs(DAY_SECS as u64));
        let (gc_plan, report) = run_gc(&ctx, true).unwrap();

        assert!(report.dry_run);
        assert_eq!(gc_plan.dead_worktrees, vec![dead.clone()]);
        assert_eq!(gc_plan.stale_templates, vec![stale_dir.clone()]);
        assert_eq!(gc_plan.stale_tmp_dirs, vec![tmp_dir.clone()]);
        assert_eq!(report.removed_worktrees, 0);
        assert_eq!(report.removed_templates, 0);
        assert_eq!(report.removed_tmp_dirs, 0);
        assert_eq!(report.kept_templates, 1, "dry-run 按 计划数 报告保留数");
        // 绝不删除任何目录。
        assert!(dead.exists());
        assert!(stale_dir.exists());
        assert!(tmp_dir.exists());
    }

    #[test]
    fn locked_tmp_dir_is_not_removed() {
        let (_guard, repo) = init_gc_repo();
        let paths = ctx_paths(&repo);
        let tmp_sha = fake_sha(0x11);
        let tmp_dir = paths
            .store_root
            .join("templates")
            .join(format!(".tmp-99-{tmp_sha}"));
        fs::create_dir_all(&tmp_dir).unwrap();
        // 持锁方在测试内存活：锁被占用 → GC 必须跳过该 .tmp-* 目录。
        let _lock = FileLock::acquire_exclusive(
            &paths
                .store_root
                .join("locks")
                .join(format!("template-{tmp_sha}.lock")),
        )
        .unwrap();

        let ctx = gc_ctx(&repo, &paths, Duration::from_secs(DAY_SECS as u64));
        let (gc_plan, report) = run_gc(&ctx, false).unwrap();
        assert!(
            gc_plan.stale_tmp_dirs.is_empty(),
            "持锁 .tmp-* 不得进入计划"
        );
        assert_eq!(report.removed_tmp_dirs, 0);
        assert!(tmp_dir.exists(), "正在构建的 .tmp-* 必须保留");
    }

    #[test]
    fn lock_probe_error_keeps_tmp_dir() {
        let (_guard, repo) = init_gc_repo();
        let paths = ctx_paths(&repo);
        let tmp_sha = fake_sha(0x3c);
        let tmp_dir = paths
            .store_root
            .join("templates")
            .join(format!(".tmp-5-{tmp_sha}"));
        fs::create_dir_all(&tmp_dir).unwrap();
        // 将 template-<commit>.lock 占为目录：open(O_CREAT|O_RDWR) 对目录返回
        // EISDIR，使 try_acquire_exclusive 探测失败 → 必须保守视为正在构建，
        // 绝不把该 .tmp-* 划入清理计划（gc.lock 本身在 locks/ 目录下不受影响）。
        let lock_as_dir = paths
            .store_root
            .join("locks")
            .join(format!("template-{tmp_sha}.lock"));
        fs::create_dir_all(&lock_as_dir).unwrap();

        let ctx = gc_ctx(&repo, &paths, Duration::from_secs(DAY_SECS as u64));
        let (gc_plan, report) = run_gc(&ctx, false).unwrap();
        assert!(
            gc_plan.stale_tmp_dirs.is_empty(),
            "探测失败不得划入清理计划: {:?}",
            gc_plan.stale_tmp_dirs
        );
        assert_eq!(report.removed_tmp_dirs, 0);
        assert!(tmp_dir.exists(), "探测失败的 .tmp-* 必须保守保留");
    }

    #[test]
    fn missing_mount_point_and_templates_yield_empty_plan() {
        let (_guard, repo) = init_gc_repo();
        let paths = CtxPaths {
            git_common_dir: repo.join(".git"),
            mount_point: repo.join(".tower/no-such-worktrees"),
            store_root: repo.join(".git/wtfs"),
        };
        let ctx = gc_ctx(&repo, &paths, Duration::from_secs(1));
        let gc_plan = plan(&ctx).unwrap();
        assert!(gc_plan.is_empty(), "缺失挂载点/模板池视为空: {gc_plan:?}");
    }

    #[test]
    fn hex_name_and_trailing_commit_parsing() {
        assert!(is_hex_name(OsStr::new(&fake_sha(0x0a))));
        assert!(is_hex_name(OsStr::new(&"0123456789".repeat(4))));
        assert!(!is_hex_name(OsStr::new(&"a".repeat(39))));
        assert!(!is_hex_name(OsStr::new(&format!("{}g", "a".repeat(39)))));
        assert!(!is_hex_name(OsStr::new("latest")));

        assert_eq!(
            trailing_hex_commit(OsStr::new(&format!(".tmp-42-{}", fake_sha(0x7f)))),
            Some(fake_sha(0x7f))
        );
        assert_eq!(trailing_hex_commit(OsStr::new(".tmp-no-commit")), None);
        assert_eq!(trailing_hex_commit(OsStr::new(".tmp-short-abc")), None);
    }
}
