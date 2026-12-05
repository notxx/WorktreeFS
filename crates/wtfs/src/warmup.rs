//! 未跟踪构建产物 CoW 预热（规格 §3.4 第 5 步）。
//!
//! [`warmup_artifacts`]（生产入口，读取环境变量）与
//! [`warmup_artifacts_with_config`]（显式配置入口，不污染进程环境，便于单元测试）
//! 对白名单目录执行双重门控后，以 best-effort 模式递归 `ioctl(FICLONE)`
//! reflink 克隆到新 worktree：
//!
//! - 默认白名单 [`DEFAULT_WARMUP_DIRS`]；`WTFS_WARMUP_DIRS`（逗号分隔，过滤
//!   空串、绝对路径与含 `..` 的穿越路径）覆盖，`WTFS_WARMUP=0|false|no|off`
//!   （忽略大小写与前后空白）显式关闭；
//! - 门控：候选必须是主仓根下**真实目录**（`symlink_metadata`，拒绝符号链接
//!   防跳出仓库）、已被 `.gitignore` 忽略（`git check-ignore -q`，未忽略时
//!   绝不拷贝）、且目标路径尚不存在（绝不覆盖目标 worktree 的源码）；
//! - 克隆：常规文件 `ficlone` + 保留原权限位与原 mtime（确保 Cargo/tsc/webpack
//!   增量构建不会误判产物过期）；符号链接 `read_link` + `symlink` 原样重建；
//!   跳过 socket/FIFO/块设备/字符设备与 `*.lock`/`.cargo-lock` 锁文件；
//! - 容错：主仓并发编译删除临时文件造成的瞬时 `ENOENT` 计入跳过；其余单文件
//!   错误（如 `EACCES`/`EBUSY`）删除半成品目标文件后计入失败并继续——绝不
//!   panic 或向外抛错中断 `worktree-add` 主流程。

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use rayon::prelude::*;

use crate::fs_ops;
use crate::types::WarmupStats;

/// 默认预热白名单（相对主仓根的目录）。
pub const DEFAULT_WARMUP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    ".venv",
    ".pytest_cache",
    ".next/cache",
];

/// 预热开关环境变量：`0`/`false`/`no`/`off`（忽略大小写与前后空白）时关闭。
const WARMUP_FLAG_ENV: &str = "WTFS_WARMUP";

/// 白名单覆盖环境变量：设置且非空时按逗号拆分覆盖 [`DEFAULT_WARMUP_DIRS`]。
const WARMUP_DIRS_ENV: &str = "WTFS_WARMUP_DIRS";

/// 锁文件名后缀与特名：克隆时一律跳过，避免把主仓构建中持有的锁状态带坏。
const CARGO_LOCK_NAME: &[u8] = b".cargo-lock";
const LOCK_SUFFIX: &[u8] = b".lock";

/// 读取 `WTFS_WARMUP` / `WTFS_WARMUP_DIRS` 环境变量后执行预热。
///
/// 生产入口；单元测试请改用 [`warmup_artifacts_with_config`] 以免污染进程环境。
pub fn warmup_artifacts(repo_root: &Path, dst_worktree: &Path) -> (Vec<String>, WarmupStats) {
    let enabled = !env_flag_disabled(std::env::var(WARMUP_FLAG_ENV).ok().as_deref());
    let dirs = env_dirs_override(std::env::var(WARMUP_DIRS_ENV).ok().as_deref());
    warmup_artifacts_with_config(repo_root, dst_worktree, enabled, &dirs)
}

/// 按显式配置执行预热，返回 `(完成预热的目录, 统计)`。
///
/// 不读取进程环境变量，便于单元测试；`dirs` 为相对主仓根的候选目录列表
/// （内部仍会做安全相对路径校验）。任何失败都被 best-effort 吸收进统计，
/// 本函数绝不返回错误、绝不 panic 中断调用方。
pub fn warmup_artifacts_with_config(
    repo_root: &Path,
    dst_worktree: &Path,
    enabled: bool,
    dirs: &[String],
) -> (Vec<String>, WarmupStats) {
    let mut warmed_dirs = Vec::new();
    if !enabled {
        return (warmed_dirs, WarmupStats::default());
    }
    let stats = AtomicStats::default();
    let mut dirs_scanned = 0u64;
    for dir in dirs {
        if !is_safe_relative_dir(dir) {
            continue;
        }
        let src_dir = repo_root.join(dir);
        let dst_dir = dst_worktree.join(dir);
        // 门控 1：必须存在且是真实目录（符号链接一律拒绝，防跳出仓库）。
        let Ok(meta) = fs::symlink_metadata(&src_dir) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        // 门控 2：必须已被 .gitignore 忽略（check-ignore 非零/失败一律视为
        // 未忽略，绝不拷贝可能被跟踪的源码目录）。
        if !is_git_ignored(repo_root, dir) {
            continue;
        }
        // 门控 3：目标已存在则跳过，绝不覆盖目标 worktree 的源码。
        if fs::symlink_metadata(&dst_dir).is_ok() {
            continue;
        }
        dirs_scanned += 1;
        if clone_dir(&src_dir, &dst_dir, &stats) {
            warmed_dirs.push(dir.clone());
        }
    }
    (warmed_dirs, stats.finalize(dirs_scanned))
}

/// `WTFS_WARMUP` 解析：仅 `0`/`false`/`no`/`off`（忽略大小写与前后空白）
/// 视为关闭；未设置或其他任意值均视为开启。
fn env_flag_disabled(value: Option<&str>) -> bool {
    match value {
        Some(raw) => matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        None => false,
    }
}

/// `WTFS_WARMUP_DIRS` 解析：设置且非空时按逗号拆分并 `trim`，忽略空串，
/// 过滤绝对路径与含 `..` 的非法路径（防穿越）；未设置或为空白时回落默认白名单。
fn env_dirs_override(value: Option<&str>) -> Vec<String> {
    let Some(raw) = value else {
        return default_dirs();
    };
    if raw.trim().is_empty() {
        return default_dirs();
    }
    raw.split(',')
        .map(str::trim)
        .filter(|dir| !dir.is_empty() && is_safe_relative_dir(dir))
        .map(str::to_owned)
        .collect()
}

fn default_dirs() -> Vec<String> {
    DEFAULT_WARMUP_DIRS
        .iter()
        .map(|dir| (*dir).to_owned())
        .collect()
}

/// 校验候选为安全相对路径：非空、非绝对、不含 `..`/根/前缀组件（防穿越）。
fn is_safe_relative_dir(dir: &str) -> bool {
    if dir.is_empty() {
        return false;
    }
    let path = Path::new(dir);
    if path.is_absolute() {
        return false;
    }
    !path
        .components()
        .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
}

/// `git check-ignore -q` 门控：退出 0 = 已忽略；退出 1（未忽略）与其他任何
/// 失败一律按"未忽略"保守处理——宁可漏拷，绝不拷贝未被忽略的目录。
fn is_git_ignored(repo_root: &Path, dir: &str) -> bool {
    crate::git::git_run(
        &["check-ignore", "-q", "--", dir],
        Some(repo_root),
        crate::git::DEFAULT_GIT_TIMEOUT,
    )
    .is_ok()
}

/// 锁文件名判定：`*.lock` 后缀或特名 `.cargo-lock`（按原始字节比较，非 UTF-8
/// 文件名同样生效）。
fn is_lock_file_name(name: &OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    bytes == CARGO_LOCK_NAME || bytes.ends_with(LOCK_SUFFIX)
}

/// 递归克隆 `src_dir` → `dst_dir`（目录内条目经 rayon 并行加速）。
///
/// 返回 `true` 表示目录本身成功建立（目标目录创建 + 源目录读取均成功，
/// 条目级失败已 best-effort 吸收）；`false` 表示该目录未能预热。
fn clone_dir(src_dir: &Path, dst_dir: &Path, stats: &AtomicStats) -> bool {
    if let Err(err) = fs::create_dir_all(dst_dir) {
        record_io_error(&err, stats);
        return false;
    }
    let read = match fs::read_dir(src_dir) {
        Ok(read) => read,
        Err(err) => {
            record_io_error(&err, stats);
            return false;
        }
    };
    let mut entries = Vec::new();
    for entry in read {
        match entry {
            Ok(entry) => entries.push(entry),
            // 迭代中途读目录失败（并发构建扰动）：按错误类型计数后继续。
            Err(err) => record_io_error(&err, stats),
        }
    }
    entries.into_par_iter().for_each(|entry| {
        let name = entry.file_name();
        let src = src_dir.join(&name);
        let dst = dst_dir.join(&name);
        process_entry(&src, &dst, &name, stats);
    });
    true
}

/// 单条目分发：锁文件/特殊文件跳过，目录递归，符号链接重建，常规文件 FICLONE。
fn process_entry(src: &Path, dst: &Path, name: &OsStr, stats: &AtomicStats) {
    if is_lock_file_name(name) {
        stats.files_skipped.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // symlink_metadata 不跟随符号链接：目录内的链接按链接本体重建，防跟随跳出。
    let meta = match fs::symlink_metadata(src) {
        Ok(meta) => meta,
        Err(err) => {
            record_io_error(&err, stats);
            return;
        }
    };
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        clone_symlink(src, dst, stats);
    } else if file_type.is_dir() {
        clone_dir(src, dst, stats);
    } else if file_type.is_fifo()
        || file_type.is_socket()
        || file_type.is_block_device()
        || file_type.is_char_device()
    {
        // socket/FIFO/块设备/字符设备不克隆。
        stats.files_skipped.fetch_add(1, Ordering::Relaxed);
    } else if file_type.is_file() {
        clone_file(src, dst, &meta, stats);
    } else {
        // 未知文件类型兜底：保守跳过。
        stats.files_skipped.fetch_add(1, Ordering::Relaxed);
    }
}

/// 常规文件：`ficlone` reflink 克隆并保留原权限位与原 mtime。
fn clone_file(src: &Path, dst: &Path, meta: &fs::Metadata, stats: &AtomicStats) {
    let size = meta.len();
    let mode = meta.permissions().mode() & 0o7777;
    let mtime = mtime_secs_nanos(meta);
    // 先开源文件：源在并发编译中被删（ENOENT）时不会在目标侧留下半成品。
    let src_file = match File::open(src) {
        Ok(file) => file,
        Err(err) => {
            record_io_error(&err, stats);
            return;
        }
    };
    let dst_file = match fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst)
    {
        Ok(file) => file,
        Err(err) => {
            record_io_error(&err, stats);
            return;
        }
    };
    if let Err(err) = fs_ops::ficlone(&dst_file, &src_file) {
        drop(dst_file);
        let _ = fs::remove_file(dst);
        record_io_error(&std::io::Error::from(err), stats);
        return;
    }
    // 保留权限位与原 mtime：mtime 丢失会让增量构建误判产物过期而全量重编。
    let fixup = fs_ops::fchmod_mode(&dst_file, mode).and_then(|()| match mtime {
        Some((secs, nanos)) => fs_ops::set_mtime_fd(&dst_file, secs, nanos),
        None => Ok(()),
    });
    if let Err(err) = fixup {
        drop(dst_file);
        let _ = fs::remove_file(dst);
        record_io_error(&err, stats);
        return;
    }
    stats.files_cloned.fetch_add(1, Ordering::Relaxed);
    stats.cloned_bytes.fetch_add(size, Ordering::Relaxed);
}

/// 符号链接：`read_link` + `symlink` 原样重建（不跟随目标）。
fn clone_symlink(src: &Path, dst: &Path, stats: &AtomicStats) {
    match fs::read_link(src) {
        Ok(target) => match std::os::unix::fs::symlink(&target, dst) {
            // 链接本体不占数据块，只计入克隆件数、不计字节。
            Ok(()) => {
                stats.files_cloned.fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => record_io_error(&err, stats),
        },
        Err(err) => record_io_error(&err, stats),
    }
}

/// 统一瞬时容错：`ENOENT`（并发构建删除）计为跳过，其余计为失败。
/// 失败路径的半成品清理由调用方先行完成。
fn record_io_error(err: &std::io::Error, stats: &AtomicStats) {
    if err.kind() == ErrorKind::NotFound {
        stats.files_skipped.fetch_add(1, Ordering::Relaxed);
    } else {
        stats.files_failed.fetch_add(1, Ordering::Relaxed);
    }
}

/// 提取源文件 mtime 的 `(秒, 纳秒)`；负纪元（1970 前）归一为规范表示。
fn mtime_secs_nanos(meta: &fs::Metadata) -> Option<(i64, i64)> {
    let mtime = meta.modified().ok()?;
    let (secs, nanos) = match mtime.duration_since(UNIX_EPOCH) {
        Ok(delta) => (delta.as_secs() as i64, delta.subsec_nanos() as i64),
        Err(err) => {
            let delta = err.duration();
            let nanos = delta.subsec_nanos() as i64;
            let secs = -(delta.as_secs() as i64);
            if nanos == 0 {
                (secs, 0)
            } else {
                (secs - 1, 1_000_000_000 - nanos)
            }
        }
    };
    Some((secs, nanos))
}

/// 并发统计累加器（rayon 多线程安全），结束后折叠为 [`WarmupStats`]。
#[derive(Default)]
struct AtomicStats {
    files_cloned: AtomicU64,
    files_skipped: AtomicU64,
    files_failed: AtomicU64,
    cloned_bytes: AtomicU64,
}

impl AtomicStats {
    fn finalize(self, dirs_scanned: u64) -> WarmupStats {
        WarmupStats {
            dirs_scanned,
            files_cloned: self.files_cloned.load(Ordering::Relaxed),
            files_skipped: self.files_skipped.load(Ordering::Relaxed),
            files_failed: self.files_failed.load(Ordering::Relaxed),
            cloned_bytes: self.cloned_bytes.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::Duration;

    use super::*;

    /// `/tmp` 是 tmpfs 不支持 FICLONE：临时目录建在当前工作区文件系统
    /// （优先 `target/` 下，回落 `.`），`TempDir` Drop 自动清理。
    fn cow_tempdir() -> tempfile::TempDir {
        let base = if Path::new("target").is_dir() {
            "target"
        } else {
            "."
        };
        tempfile::Builder::new()
            .prefix("wtfs-warmup-test-")
            .tempdir_in(base)
            .unwrap()
    }

    fn cow_available(base: &Path) -> bool {
        fs_ops::fs_type_name(base).is_some_and(|name| fs_ops::COW_FS_TYPES.contains(&name.as_str()))
    }

    /// 建一个最小 Git 仓库：`git init` + 提交给定 `.gitignore` 内容。
    fn init_repo_with_ignore(dir: &Path, name: &str, ignore: &str) -> PathBuf {
        let repo = dir.join(name);
        fs::create_dir_all(&repo).unwrap();
        crate::git::git_run(
            &["init", "-q", "-b", "main", repo.to_str().unwrap()],
            None,
            crate::git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        fs::write(repo.join(".gitignore"), ignore).unwrap();
        crate::git::git_run(&["add", "."], Some(&repo), crate::git::DEFAULT_GIT_TIMEOUT).unwrap();
        crate::git::git_run(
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
            crate::git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        repo
    }

    fn write_file(path: &Path, payload: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = File::create(path).unwrap();
        file.write_all(payload).unwrap();
    }

    fn set_mtime(path: &Path, secs: i64, nanos: i64) {
        let file = File::open(path).unwrap();
        fs_ops::set_mtime_fd(&file, secs, nanos).unwrap();
    }

    fn mtime_of(path: &Path) -> (i64, i64) {
        let meta = fs::symlink_metadata(path).unwrap();
        let mtime = meta.modified().unwrap();
        let delta = mtime.duration_since(UNIX_EPOCH).unwrap();
        (delta.as_secs() as i64, delta.subsec_nanos() as i64)
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn create_fifo(path: &Path) {
        let status = Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("mkfifo 可用");
        assert!(status.success(), "mkfifo 创建失败: {path:?}");
    }

    #[test]
    fn default_whitelist_matches_spec() {
        assert_eq!(
            DEFAULT_WARMUP_DIRS,
            &[
                "target",
                "node_modules",
                ".venv",
                ".pytest_cache",
                ".next/cache"
            ]
        );
    }

    #[test]
    fn env_flag_parsing() {
        // 未设置 = 开启。
        assert!(!env_flag_disabled(None));
        for raw in ["1", "true", "yes", "on", "", "WARM"] {
            assert!(!env_flag_disabled(Some(raw)), "{raw:?} 应视为开启");
        }
        for raw in ["0", "false", "no", "off", " OFF ", "\tNo\n", "FaLsE"] {
            assert!(env_flag_disabled(Some(raw)), "{raw:?} 应视为关闭");
        }
    }

    #[test]
    fn env_dirs_parsing_overrides_and_rejects_traversal() {
        // 未设置 / 空白：回落默认白名单。
        assert_eq!(env_dirs_override(None), default_dirs());
        assert_eq!(env_dirs_override(Some("  ")), default_dirs());
        // 覆盖：忽略空串，trim，过滤绝对路径与 `..` 穿越。
        assert_eq!(
            env_dirs_override(Some(" build, , /abs/path, ../evil, deep/nest, a/.. ")),
            vec!["build".to_owned(), "deep/nest".to_owned()]
        );
        // 全部被过滤：覆盖为空（用户显式要求不预热任何目录）。
        assert!(env_dirs_override(Some(",,")).is_empty());
        assert!(env_dirs_override(Some("/abs,..,./..")).is_empty());
    }

    #[test]
    fn safe_relative_dir_validation() {
        for ok in ["target", ".next/cache", "a.b/c-d", "./target"] {
            assert!(is_safe_relative_dir(ok), "{ok:?} 应合法");
        }
        for bad in ["", "/abs", "..", "../evil", "a/..", "a/../b"] {
            assert!(!is_safe_relative_dir(bad), "{bad:?} 应非法");
        }
    }

    #[test]
    fn unignored_dir_is_never_copied() {
        let base = cow_tempdir();
        let repo = init_repo_with_ignore(base.path(), "repo", "/target\n");
        fs::create_dir_all(repo.join("notignored")).unwrap();
        fs::write(repo.join("notignored/source.rs"), b"tracked-ish").unwrap();
        fs::create_dir_all(repo.join("target/debug")).unwrap();
        fs::write(repo.join("target/debug/artifact.o"), b"artifact").unwrap();
        let dst = base.path().join("wt");
        fs::create_dir_all(&dst).unwrap();

        let dirs = ["target".to_owned(), "notignored".to_owned()];
        let (warmed, stats) = warmup_artifacts_with_config(&repo, &dst, true, &dirs);

        assert_eq!(warmed, vec!["target".to_owned()]);
        assert_eq!(stats.dirs_scanned, 1);
        assert!(!dst.join("notignored").exists(), "未忽略目录绝不拷贝");
        assert!(dst.join("target/debug/artifact.o").is_file() || stats.files_failed > 0);
    }

    #[test]
    fn ignored_target_cloned_with_mtime_and_permissions() {
        let base = cow_tempdir();
        let repo = init_repo_with_ignore(base.path(), "repo", "/target\n");
        let app = repo.join("target/debug/app.bin");
        const APP_PAYLOAD: &[u8] = b"executable-artifact";
        write_file(&app, APP_PAYLOAD);
        set_permissions(&app, 0o755);
        set_mtime(&app, 1_234_567_890, 123_456_789);
        let lib = repo.join("target/debug/lib.bin");
        write_file(&lib, &[0u8; 4096]);
        set_permissions(&lib, 0o644);
        set_mtime(&lib, fs_ops::FIXED_EPOCH_SECS, 0);
        let dst = base.path().join("wt");
        fs::create_dir_all(&dst).unwrap();

        let dirs = ["target".to_owned()];
        let (warmed, stats) = warmup_artifacts_with_config(&repo, &dst, true, &dirs);
        assert_eq!(warmed, vec!["target".to_owned()]);
        assert_eq!(stats.dirs_scanned, 1);

        let dst_app = dst.join("target/debug/app.bin");
        let dst_lib = dst.join("target/debug/lib.bin");
        if cow_available(base.path()) {
            assert_eq!(stats.files_cloned, 2);
            assert_eq!(stats.files_skipped, 0);
            assert_eq!(stats.files_failed, 0);
            assert_eq!(stats.cloned_bytes, (APP_PAYLOAD.len() + 4096) as u64);
            assert_eq!(fs::read(&dst_app).unwrap(), APP_PAYLOAD);
            assert_eq!(mode_of(&dst_app), 0o755, "权限位应保留");
            assert_eq!(
                mtime_of(&dst_app),
                (1_234_567_890, 123_456_789),
                "mtime 应保留"
            );
            assert_eq!(mode_of(&dst_lib), 0o644);
            assert_eq!(mtime_of(&dst_lib), (fs_ops::FIXED_EPOCH_SECS, 0));
        } else {
            // 非 CoW 文件系统：FICLONE 必然失败 → 半成品清理 + 计入失败。
            assert_eq!(stats.files_cloned, 0);
            assert_eq!(stats.files_failed, 2);
            assert!(!dst_app.exists(), "失败文件应清理半成品");
            assert!(!dst_lib.exists());
        }
    }

    #[test]
    fn lock_files_and_special_files_are_skipped() {
        let base = cow_tempdir();
        let repo = init_repo_with_ignore(base.path(), "repo", "/target\n");
        let target = repo.join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        write_file(&target.join("debug/app.bin"), b"keep");
        write_file(&target.join("debug/build.lock"), b"lock");
        write_file(&target.join(".cargo-lock"), b"cargo lock");
        create_fifo(&target.join("debug/pipe"));
        // `.lock` 结尾的目录同样整体跳过（锁态目录不搬运内容）。
        fs::create_dir_all(target.join("hold.lock")).unwrap();
        fs::write(target.join("hold.lock/inner"), b"inner").unwrap();
        let dst = base.path().join("wt");
        fs::create_dir_all(&dst).unwrap();

        let dirs = ["target".to_owned()];
        let (warmed, stats) = warmup_artifacts_with_config(&repo, &dst, true, &dirs);
        assert_eq!(warmed, vec!["target".to_owned()]);
        assert_eq!(stats.files_skipped, 4, "两个锁文件 + FIFO + 锁目录");

        assert!(!dst.join("target/debug/pipe").exists(), "FIFO 不应被克隆");
        assert!(!dst.join("target/debug/build.lock").exists());
        assert!(!dst.join("target/.cargo-lock").exists());
        assert!(!dst.join("target/hold.lock").exists());
        if cow_available(base.path()) {
            assert_eq!(stats.files_cloned, 1);
            assert_eq!(stats.files_failed, 0);
            assert_eq!(fs::read(dst.join("target/debug/app.bin")).unwrap(), b"keep");
        } else {
            assert_eq!(stats.files_cloned, 0);
            assert_eq!(stats.files_failed, 1);
        }
    }

    #[test]
    fn concurrent_build_tolerated_without_errors() {
        let base = cow_tempdir();
        let repo = init_repo_with_ignore(base.path(), "repo", "/target\n");
        let target = repo.join("target");
        fs::create_dir_all(&target).unwrap();
        write_file(&target.join("stable-a.bin"), b"stable-a");
        write_file(&target.join("stable-b.bin"), b"stable-b");

        let stop = Arc::new(AtomicBool::new(false));
        let mut churn = Vec::new();
        for worker in 0..3 {
            let stop = Arc::clone(&stop);
            let dir = target.clone();
            churn.push(thread::spawn(move || {
                let mut round = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let path = dir.join(format!("churn-{worker}-{round}.tmp"));
                    let _ = fs::write(&path, b"transient");
                    let _ = fs::remove_file(&path);
                    round += 1;
                    thread::yield_now();
                }
            }));
        }
        // 先让并发线程跑起来，再在扰动中执行预热。
        thread::sleep(Duration::from_millis(50));
        let dst = base.path().join("wt");
        fs::create_dir_all(&dst).unwrap();
        let dirs = ["target".to_owned()];
        let (warmed, stats) = warmup_artifacts_with_config(&repo, &dst, true, &dirs);

        stop.store(true, Ordering::Relaxed);
        for handle in churn {
            handle.join().unwrap();
        }

        assert_eq!(
            warmed,
            vec!["target".to_owned()],
            "并发扰动下目录仍应完成预热"
        );
        assert_eq!(stats.files_failed, 0, "瞬态 ENOENT 应计入跳过而非失败");
        assert!(
            stats.files_cloned >= 2,
            "稳态文件应成功克隆，实际 {:?}",
            stats
        );
        if cow_available(base.path()) {
            assert_eq!(
                fs::read(dst.join("target/stable-a.bin")).unwrap(),
                b"stable-a"
            );
            assert_eq!(
                fs::read(dst.join("target/stable-b.bin")).unwrap(),
                b"stable-b"
            );
        }
    }

    #[test]
    fn disabled_warmup_is_noop() {
        let base = cow_tempdir();
        let repo = init_repo_with_ignore(base.path(), "repo", "/target\n");
        fs::create_dir_all(repo.join("target")).unwrap();
        write_file(&repo.join("target/x.bin"), b"x");
        let dst = base.path().join("wt");
        fs::create_dir_all(&dst).unwrap();

        let dirs = ["target".to_owned()];
        let (warmed, stats) = warmup_artifacts_with_config(&repo, &dst, false, &dirs);
        assert!(warmed.is_empty());
        assert_eq!(stats, WarmupStats::default());
        assert!(!dst.join("target").exists());
    }

    /// 环境变量入口的串行化互斥（进程级 env 是全局的）。
    static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn env_vars_drive_warmup_artifacts() {
        let guard = ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let base = cow_tempdir();
        let repo = init_repo_with_ignore(base.path(), "repo", "/target\n/node_modules\n");
        fs::create_dir_all(repo.join("target")).unwrap();
        write_file(&repo.join("target/x.bin"), b"x");
        fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        write_file(&repo.join("node_modules/pkg/y.bin"), b"y");

        // WTFS_WARMUP=0 → 完全跳过。
        // SAFETY: 单线程互斥下修改进程环境；测试结束恢复原状。
        unsafe { std::env::set_var("WTFS_WARMUP", "0") };
        let dst = base.path().join("wt-off");
        fs::create_dir_all(&dst).unwrap();
        let (warmed, stats) = warmup_artifacts(&repo, &dst);
        assert!(warmed.is_empty());
        assert_eq!(stats, WarmupStats::default());
        assert!(!dst.join("target").exists());

        // WTFS_WARMUP_DIRS=target → 只预热 target，忽略默认白名单其余项。
        // SAFETY: 同上，互斥保护。
        unsafe {
            std::env::remove_var("WTFS_WARMUP");
            std::env::set_var("WTFS_WARMUP_DIRS", "target");
        }
        let dst2 = base.path().join("wt-dirs");
        fs::create_dir_all(&dst2).unwrap();
        let (warmed, stats) = warmup_artifacts(&repo, &dst2);
        assert_eq!(warmed, vec!["target".to_owned()]);
        assert!(
            !dst2.join("node_modules").exists(),
            "覆盖后默认白名单其余项不预热"
        );
        assert!(stats.files_cloned >= 1 || stats.files_failed >= 1);

        // SAFETY: 恢复环境，避免影响其他测试。
        unsafe { std::env::remove_var("WTFS_WARMUP_DIRS") };
        drop(guard);
    }

    fn set_permissions(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
}
