//! wtfsd 配置（spec §5.3/§8.1）：路径布局、轮询节奏与 gc 参数。
//!
//! 存储布局（spec §8.1）：`%LOCALAPPDATA%\wtfs\repos\<repo-id>\`（模板与
//! overlay 元数据）、`%LOCALAPPDATA%\wtfs\logs\` 与 `run\`。`<repo-id>` 取
//! 规范化仓库路径 blake3 的前 16 hex，保证文件系统安全且跨进程稳定；控制
//! 管道、日志文件与卷序列号均按 `<repo-id>` 派生，多仓库互不串台。

use std::path::{Path, PathBuf};
use std::time::Duration;

use wtfs_core::FileHash;

/// 默认控制管道名（spec §5.3：`\\.\pipe\wtfs`；多项目时代仅为兼容保留）。
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\wtfs";

/// Hub 模式（`wtfsd --hub`）的控制管道名（spec §2.2：`\\.\pipe\wtfs-hub`）。
pub const DEFAULT_HUB_PIPE_NAME: &str = r"\\.\pipe\wtfs-hub";

/// 空闲自动停机默认阈值（秒；`wtfsd` 二进制默认值，0 = 禁用）。
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 600;

/// index watcher 默认轮询周期（毫秒）。
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 250;

/// gc 认定“旧模板”的默认年龄（天，spec §6.6）。
pub const DEFAULT_TEMPLATE_MAX_AGE_DAYS: u64 = 7;

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// 主仓库根（绝对路径；模板 resolve 与 state.json 的基准）。
    pub repo_root: PathBuf,
    /// overlay/模板存储根（spec §8.1 `<repo-id>/` 目录）。
    pub store_root: PathBuf,
    /// 挂载点（M0 固定 `<repo>/.tower/worktrees`，spec §6.1）。
    pub mount_point: PathBuf,
    /// 控制管道名（默认按仓库派生 `\\.\pipe\wtfs-<repo-id>`）。
    pub pipe_name: String,
    /// index watcher 轮询周期。
    pub poll_interval: Duration,
    /// gc 旧模板阈值。
    pub template_max_age: Duration,
    /// dedupe 开关（关闭 = 全量 copy 兜底，spec §6.3.6）。
    pub dedupe_enabled: bool,
    /// 日志目录（spec §8.1 `wtfs/logs`）。
    pub log_dir: PathBuf,
    /// RUST_LOG 未设置时的默认级别。
    pub log_level: String,
    /// 虚拟卷序列号（按 repo_id 派生；多仓库并发挂载时卷互不冲突）。
    pub volume_serial: u32,
    /// WinFSP dispatcher 线程数（挂载并发度）。
    pub dispatcher_threads: u32,
    /// 空闲自动停机阈值（0 worktree + 0 打开句柄持续超时即卸载退出）。
    /// `None` 或零值 = 禁用。
    pub idle_timeout: Option<Duration>,
    /// 运行态登记目录（`run/<repo-id>.json`，spec §2.1）。
    pub run_dir: PathBuf,
    /// 跨仓库共享 CAS 缓存根（默认布局指向 `%LOCALAPPDATA%\wtfs\cas-cache`；
    /// `None`/自定义 store_root 时退回 `<store_root>/cas-cache` 保证隔离）。
    pub shared_cas_cache_root: Option<PathBuf>,
}

impl DaemonConfig {
    /// 以仓库根派生完整配置；`wtfsd`/CLI 在此基础上按命令行覆盖。
    pub fn for_repo(repo_root: impl Into<PathBuf>) -> Self {
        let repo_root = to_absolute(repo_root.into());
        let local_appdata = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let wtfs_root = local_appdata
            .clone()
            .map(|local| local.join("wtfs"))
            .unwrap_or_else(|| {
                // 环境异常的兜底：落到仓库本地目录，功能不受影响。
                repo_root.join(".wtfs-store")
            });
        let id = repo_id(&repo_root);
        Self {
            store_root: wtfs_root.join("repos").join(&id),
            mount_point: repo_root.join(".tower").join("worktrees"),
            log_dir: wtfs_root.join("logs"),
            run_dir: wtfs_root.join("run"),
            pipe_name: pipe_name_for_repo(&repo_root),
            poll_interval: Duration::from_millis(DEFAULT_POLL_INTERVAL_MS),
            template_max_age: Duration::from_secs(DEFAULT_TEMPLATE_MAX_AGE_DAYS * 24 * 3600),
            dedupe_enabled: true,
            volume_serial: wtfs_core::volume_serial_for_id(&id),
            dispatcher_threads: 4,
            idle_timeout: None,
            shared_cas_cache_root: local_appdata.map(|_| wtfs_root.join("cas-cache")),
            repo_root,
            log_level: "info".to_string(),
        }
    }

    /// 主仓库公共 git 目录（linked worktree 元数据所在；spec §6.3 的
    /// `<main>/.git`）。daemon 启动时会先用 `git rev-parse --git-common-dir`
    /// 探测修正，此处只是无子进程开销的缺省值。
    pub fn common_git_dir(&self) -> PathBuf {
        self.repo_root.join(".git")
    }

    /// 生效的 CAS hydration 缓存根：默认布局（store_root 未被改走）跨仓库
    /// 共享 `%LOCALAPPDATA%\wtfs\cas-cache`；自定义 store_root（测试/隔离
    /// 布局）退回 `<store_root>/cas-cache`，保证完全隔离。
    pub fn effective_cas_cache_root(&self) -> PathBuf {
        if let Some(shared) = &self.shared_cas_cache_root {
            if default_store_root(&self.repo_root).as_deref() == Some(self.store_root.as_path()) {
                return shared.clone();
            }
        }
        self.store_root.join("cas-cache")
    }

    /// 本仓库的日志文件（`logs/wtfsd-<repo-id>.log`）。
    pub fn log_file_path(&self) -> PathBuf {
        self.log_dir
            .join(format!("wtfsd-{}.log", repo_id(&self.repo_root)))
    }
}

/// 仓库稳定短 id：blake3(规范化路径) 前 16 hex（store 目录名）。
pub fn repo_id(repo_root: &Path) -> String {
    let hex = FileHash::of_bytes(normalize_root(repo_root).as_bytes()).to_hex();
    hex[..16].to_string()
}

/// 按仓库派生的控制管道名（spec §2.2：`\\.\pipe\wtfs-<repo-id>`）。
pub fn pipe_name_for_repo(repo_root: &Path) -> String {
    format!(r"\\.\pipe\wtfs-{}", repo_id(repo_root))
}

/// `%LOCALAPPDATA%\wtfs`（未设置 LOCALAPPDATA → `None`）。
pub fn wtfs_root_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|local| PathBuf::from(local).join("wtfs"))
}

/// 权威路径规范化：canonicalize → 剥 `\\?\` / `\\?\UNC\` 前缀 → `\` 归一
/// `/` → 去尾斜杠 → ASCII 小写（wtfs-core 的唯一实现，管道归属校验与
/// repo_id 派生共用）。
pub fn normalize_root(p: &Path) -> String {
    wtfs_core::normalize_root_path(p)
}

/// 相对路径按当前目录补全（不引入 `\\?\` UNC 前缀，避免干扰 git 与显示）。
pub fn to_absolute(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        p
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(p),
            Err(_) => p,
        }
    }
}

/// 默认布局下的 store_root（`LOCALAPPDATA` 未设置 → `None`，此时不存在
/// “共享缓存”概念）。
fn default_store_root(repo_root: &Path) -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(
        PathBuf::from(local)
            .join("wtfs")
            .join("repos")
            .join(repo_id(repo_root)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_id_is_stable_and_safe() {
        let id = repo_id(Path::new(r"C:\Users\notxx\Documents\workspace\dashboard"));
        let again = repo_id(Path::new("c:/Users/notxx/Documents/workspace/dashboard"));
        assert_eq!(id, again, "分隔符/盘符大小写需归一");
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn normalize_root_unifies_separators() {
        assert_eq!(normalize_root(Path::new("C:\\a\\b\\")), "c:/a/b");
        assert_eq!(normalize_root(Path::new("d:/x")), "d:/x");
    }

    #[test]
    fn for_repo_derives_spec_layout() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig::for_repo(dir.path());
        assert_eq!(
            cfg.mount_point,
            dir.path().join(".tower").join("worktrees")
        );
        assert_eq!(cfg.common_git_dir(), dir.path().join(".git"));
        assert!(cfg.store_root.starts_with(local_wtfs_root().join("repos")));
        // 多项目：管道名按仓库派生（不再全局单例）。
        assert_eq!(cfg.pipe_name, pipe_name_for_repo(dir.path()));
        assert!(cfg.pipe_name.starts_with(r"\\.\pipe\wtfs-"));
        assert!(cfg.dedupe_enabled);
        assert_eq!(cfg.dispatcher_threads, 4);
        assert_eq!(cfg.idle_timeout, None);
        assert_eq!(
            cfg.log_file_path(),
            cfg.log_dir.join(format!("wtfsd-{}.log", repo_id(dir.path())))
        );
    }

    #[test]
    fn pipe_names_differ_per_repo() {
        let a = pipe_name_for_repo(Path::new(r"C:\Repos\alpha"));
        let b = pipe_name_for_repo(Path::new(r"C:\Repos\beta"));
        assert_ne!(a, b);
        assert!(a.starts_with(r"\\.\pipe\wtfs-"));
    }

    #[test]
    fn effective_cas_cache_root_shares_default_and_isolates_custom_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = DaemonConfig::for_repo(dir.path());
        if std::env::var_os("LOCALAPPDATA").is_some() {
            // 默认布局：跨项目共享缓存。
            assert_eq!(
                cfg.effective_cas_cache_root(),
                local_wtfs_root().join("cas-cache")
            );
        } else {
            assert_eq!(
                cfg.effective_cas_cache_root(),
                cfg.store_root.join("cas-cache")
            );
        }
        // 自定义 store_root（测试布局）：100% 退回本地隔离缓存。
        cfg.store_root = dir.path().join("custom-store");
        cfg.shared_cas_cache_root = Some(local_wtfs_root().join("cas-cache"));
        assert_eq!(
            cfg.effective_cas_cache_root(),
            dir.path().join("custom-store").join("cas-cache")
        );
    }

    fn local_wtfs_root() -> PathBuf {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir());
        local.join("wtfs")
    }
}
