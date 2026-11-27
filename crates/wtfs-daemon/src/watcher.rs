//! index watcher（spec §5.3/§6.3）：唯一允许监听 index 的组件是 daemon。
//!
//! 轮询 `<common_git_dir>/worktrees/*`（M0 用轮询：稳态开销可忽略，且免于
//! ReadDirectoryChangesW 的缓冲竞争）。`git worktree add` 的收尾动作是把
//! `index.lock` 原子改名成 `index`，因此“`index` 存在 && 无 `index.lock` &&
//! 连续两轮 size+mtime 稳定”即可判定写入已关闭：
//!
//! 1. worktree 未注册 → 兜底 [`VfsRegistry::auto_register`]（mkdir 钩子未
//!    生效/daemon 晚启动的场景）。B1 边界：仅当 `<entry>/gitdir` 指向
//!    `<repo_root>/.tower/worktrees/` 之下的 worktree 才允许注册——用户
//!    自建 worktree 与 `cas-wt/<name>` 下的目录一律忽略不触碰；
//! 2. 写 `<gitdir>/config.worktree` 三项 stat 配置 + 确保
//!    `extensions.worktreeConfig = true`（[`crate::worktree_config`]）；
//! 3. [`VfsRegistry::mark_ready`] 完成 `initializing → ready` 切换；
//! 4. 准备连续失败 [`MAX_PREPARE_ATTEMPTS`] 轮 → [`VfsRegistry::mark_failed`]，
//!    不允许 worker 在半初始化的 worktree 上启动（spec §6.3.6）。
//!
//! 已注册的 CAS 视图走 `IndexWatcher::patrol_cas` 巡检：absorbing 窗口
//! 超时兜底失效 + `<entry>/HEAD` / `<entry>/index` 戳记变化自动
//! [`CasBackend::refresh_head`]——挂载态 `git commit` / 切换分支后视图自动
//! 跟进（CAS 没有 B1 的 ready 状态机，不进 settled 名单）。
//!
//! worktree 元数据目录消失（`git worktree remove`）→ 注销 overlay 路由并
//! 删 DB 行，同时 best-effort 清掉旧 upper（同名重建复用目录名，残留 upper
//! 会让新 worktree“复活”旧修改）。全流程幂等：重启/重扫对已 ready 的
//! worktree 无副作用。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use parking_lot::Mutex;
use wtfs_core::{OverlayStore, WorktreeState};
use wtfs_vfs::{CasBackend, ViewBackend, VfsRegistry};

use crate::worktree_config;

/// 单个 worktree 准备动作的最大重试轮数；超过后 `mark_failed`。
const MAX_PREPARE_ATTEMPTS: u32 = 3;

/// CAS absorbing 窗口的兜底时效：CLI 异常退出遗留的 initializing 视图
/// 超过该时长自动解除（spec §3.3）。
const CAS_ABSORBING_MAX_AGE: Duration = Duration::from_secs(300);

pub struct IndexWatcher {
    common_git_dir: PathBuf,
    registry: Arc<VfsRegistry>,
    state: Mutex<WatcherState>,
}

#[derive(Default)]
struct WatcherState {
    /// 已 settled（ready 或 failed）的 worktree → name；不再处理。
    settled: HashSet<String>,
    /// 准备失败的累计重试轮数。
    attempts: HashMap<String, u32>,
    /// 等待稳定确认的 index → 上一轮 (size, mtime_ns)。
    last_seen: HashMap<String, (u64, i64)>,
    /// 已初始化 CAS 视图的观测戳记：index 的 (size, mtime_ns) 与
    /// `<entry>/HEAD` 内容。变化 → `refresh_head`（挂载态提交/切换后自动
    /// 刷新视图）；首次观测只记录初始戳记，不刷新。
    cas_stamps: HashMap<String, (u64, i64, String)>,
}

impl IndexWatcher {
    pub fn new(common_git_dir: impl Into<PathBuf>, registry: Arc<VfsRegistry>) -> Self {
        Self {
            common_git_dir: common_git_dir.into(),
            registry,
            state: Mutex::new(WatcherState::default()),
        }
    }

    /// 单轮扫描。整体 IO 失败（如 git 目录暂不可读）返回 `Err`，循环层记录后
    /// 下一轮重试；单 worktree 的失败在内部计数，不中断扫描。
    pub fn scan_once(&self) -> std::io::Result<()> {
        let dir = self.common_git_dir.join("worktrees");
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // 元数据根目录整个没了（最后一个 worktree 被 remove）：
            // 全部 settled 名单按“已消失”处理。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.process_removals(&HashSet::new());
                return Ok(());
            }
            Err(e) => return Err(e),
        };

        let mut seen = HashSet::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let gitdir = entry.path();
            if !gitdir.is_dir() {
                continue;
            }
            seen.insert(name.clone());
            // 已注册 CAS 视图：巡检（absorbing 超时 + HEAD/index 自动刷新）。
            if let Some(ViewBackend::Cas(cas)) = self.registry.get_backend(&name) {
                self.patrol_cas(&name, &gitdir, &cas);
                continue;
            }
            if self.state.lock().settled.contains(&name) {
                // 同名重建窗口：元数据目录在两轮扫描之间被删除又重建时
                // process_removals 没机会跑；index 已不在 → 撤销 settled，
                // 重新走完整准备流程。
                if gitdir.join("index").is_file() {
                    continue;
                }
                self.state.lock().settled.remove(&name);
            }
            // B1 自动注册边界：gitdir 未指向 `<repo_root>/.tower/worktrees/`
            // 的 worktree（用户自建 / `cas-wt/<name>` 下的目录）一律忽略。
            if self.registry.get(&name).is_none() && !self.within_tower_boundary(&name) {
                continue;
            }
            if self.settle_if_already_ready(&name) {
                continue;
            }
            self.evaluate(&name, &gitdir);
        }

        // 元数据目录消失 → 注销 overlay（路由移除；upper 归 gc 回收）。
        self.process_removals(&seen);
        Ok(())
    }

    /// settled 名单里已不在 `seen` 中的 worktree：删 DB 行（级联清子表）+
    /// 摘路由 + best-effort 清旧 upper（同名重建复用目录名，不清会让新
    /// worktree 叠在旧修改上）。upper 清理失败由 `wtfs gc` 的孤儿回收兜底
    /// （spec §6.6）。
    fn process_removals(&self, seen: &HashSet<String>) {
        let vanished: Vec<String> = {
            let mut state = self.state.lock();
            let gone: Vec<String> = state
                .settled
                .iter()
                .filter(|n| !seen.contains(*n))
                .cloned()
                .collect();
            for name in &gone {
                state.settled.remove(name);
                state.attempts.remove(name);
                state.last_seen.remove(name);
                state.cas_stamps.remove(name);
            }
            gone
        };
        for name in &vanished {
            if let Some(overlay) = self.registry.get(name) {
                let id = overlay.worktree_id().0;
                if let Err(e) = overlay.store().unregister(overlay.worktree_id()) {
                    tracing::warn!(worktree = %name, error = %e, "failed to unregister row");
                }
                let upper = self
                    .registry
                    .config()
                    .store_root
                    .join("worktrees")
                    .join(format!("wt-{id}"));
                if let Err(e) = std::fs::remove_dir_all(&upper) {
                    if upper.exists() {
                        tracing::warn!(
                            worktree = %name,
                            error = %e,
                            "failed to remove stale upper"
                        );
                    }
                }
            }
            if self.registry.unregister(name) {
                tracing::info!(worktree = %name, "worktree metadata gone; overlay unregistered");
            }
        }
    }

    /// 轮询循环（daemon 后台线程入口）。
    pub fn run(&self, poll_interval: Duration, stop: &AtomicBool) {
        tracing::info!(
            common_git_dir = %self.common_git_dir.display(),
            "index watcher started"
        );
        while !stop.load(Ordering::Relaxed) {
            if let Err(e) = self.scan_once() {
                tracing::warn!(error = %e, "index watcher scan failed");
            }
            let mut waited = Duration::ZERO;
            while waited < poll_interval && !stop.load(Ordering::Relaxed) {
                let step = poll_interval.min(Duration::from_millis(50));
                std::thread::sleep(step);
                waited += step;
            }
        }
        tracing::info!("index watcher stopped");
    }

    /// 启动后台轮询线程；返回停止开关（join 由 daemon 关停路径负责）。
    pub fn spawn(
        self: &Arc<Self>,
        poll_interval: Duration,
    ) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let this = self.clone();
        let join = std::thread::Builder::new()
            .name("wtfs-index-watcher".to_string())
            .spawn(move || this.run(poll_interval, &thread_stop))
            .expect("spawn index watcher thread");
        (stop, join)
    }

    /// 已注册 CAS 视图的巡检：absorbing 超时兜底 + HEAD/index 戳记变化自动
    /// `refresh_head`。`index.lock` 在写时跳过本轮（半写入不代表已切换）。
    fn patrol_cas(&self, name: &str, gitdir: &Path, cas: &CasBackend) {
        if cas.expire_absorbing_if_older_than(CAS_ABSORBING_MAX_AGE) {
            tracing::info!(worktree = %name, "stale absorbing window expired");
        }
        if gitdir.join("index.lock").exists() {
            return;
        }
        let Some(stamp) = cas_stamp(gitdir) else {
            return;
        };
        let mut state = self.state.lock();
        match state.cas_stamps.get(name) {
            // 首次观测：只记录初始戳记，不刷新（挂载刚完成的正常态）。
            None => {
                state.cas_stamps.insert(name.to_string(), stamp);
            }
            Some(prev) if *prev == stamp => {}
            Some(_) => {
                state.cas_stamps.insert(name.to_string(), stamp);
                drop(state);
                if let Err(e) = cas.refresh_head() {
                    tracing::warn!(worktree = %name, error = %e, "cas refresh_head failed");
                } else {
                    tracing::info!(worktree = %name, "HEAD/index changed; cas view refreshed");
                }
            }
        }
    }

    /// B1 自动注册边界：`<entry>/gitdir` 指向的 worktree 必须位于
    /// `<repo_root>/.tower/worktrees/` 之下（规范化 + ASCII 小写比较）。
    /// gitdir 文件缺失/无法解析 → `false`（fail-closed，不触碰）。
    fn within_tower_boundary(&self, name: &str) -> bool {
        let entry = self.common_git_dir.join("worktrees").join(name);
        let Ok(text) = std::fs::read_to_string(entry.join("gitdir")) else {
            return false;
        };
        let Some(raw_target) = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.strip_prefix("gitdir:").map(str::trim).unwrap_or(line))
        else {
            return false;
        };
        let target_buf = {
            let p = Path::new(raw_target);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                entry.join(p)
            }
        };
        let target = target_buf.as_path();
        // gitdir 文件指向 `<worktree>/.git`；worktree 根是其父目录。
        let worktree_root = if target.file_name().is_some_and(|f| f == ".git") {
            target.parent().unwrap_or(target)
        } else {
            target
        };
        let mut prefix = normalize_path_for_compare(
            &self
                .registry
                .config()
                .repo_root
                .join(".tower")
                .join("worktrees"),
        );
        if !prefix.ends_with('/') {
            prefix.push('/');
        }
        normalize_path_for_compare(worktree_root).starts_with(&prefix)
    }

    /// DB/注册表里已是 ready（daemon 崩溃重启后的重扫）→ 直接 settled。
    /// 同名重建防护：index 缺失或在写（`index.lock`）说明 worktree 尚未
    /// 写完，不 settle，交给 [`Self::evaluate`] 走稳定采样。
    fn settle_if_already_ready(&self, name: &str) -> bool {
        let ready = match self.registry.get(name) {
            Some(overlay) => overlay
                .store()
                .state(overlay.worktree_id())
                .ok()
                .flatten()
                .map(|s| s == WorktreeState::Ready)
                .unwrap_or(false),
            None => false,
        };
        if !ready {
            return false;
        }
        let gitdir = self.common_git_dir.join("worktrees").join(name);
        if !gitdir.join("index").is_file() || gitdir.join("index.lock").exists() {
            return false;
        }
        self.state.lock().settled.insert(name.to_string());
        true
    }

    /// index 是否已出现且关闭；已稳定则执行 ready 切换。
    fn evaluate(&self, name: &str, gitdir: &Path) {
        let index = gitdir.join("index");
        let lock = gitdir.join("index.lock");
        if lock.exists() {
            // 写入中：等待关闭。
            self.state.lock().last_seen.remove(name);
            return;
        }
        let meta = match std::fs::metadata(&index) {
            Ok(meta) => meta,
            // checkout 尚未写到 index；等待。
            Err(_) => {
                self.state.lock().last_seen.remove(name);
                return;
            }
        };
        let size = meta.len();
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let stamp = (size, mtime_ns);
        let stable = {
            let mut state = self.state.lock();
            match state.last_seen.get(name) {
                Some(prev) if *prev == stamp => true,
                _ => {
                    state.last_seen.insert(name.to_string(), stamp);
                    false
                }
            }
        };
        if stable {
            self.prepare_and_settle(name, gitdir);
        }
    }

    /// 配置写入 + ready 切换；连续失败达上限则 `mark_failed`。
    fn prepare_and_settle(&self, name: &str, gitdir: &Path) {
        // 显式 CAS 注册已接管：CAS 没有 initializing 状态机，watcher 直接 settled。
        if matches!(self.registry.get_backend(name), Some(ViewBackend::Cas(_))) {
            let mut state = self.state.lock();
            state.settled.insert(name.to_string());
            state.attempts.remove(name);
            state.last_seen.remove(name);
            return;
        }
        match self.prepare(name, gitdir) {
            Ok(()) => {
                let mut state = self.state.lock();
                state.settled.insert(name.to_string());
                state.attempts.remove(name);
                state.last_seen.remove(name);
                tracing::info!(worktree = %name, "worktree ready (index closed)");
            }
            Err(e) => {
                let failed = {
                    let mut state = self.state.lock();
                    let attempts = state.attempts.entry(name.to_string()).or_insert(0);
                    *attempts += 1;
                    let give_up = *attempts >= MAX_PREPARE_ATTEMPTS;
                    if give_up {
                        state.settled.insert(name.to_string());
                        state.last_seen.remove(name);
                    }
                    give_up
                };
                tracing::warn!(
                    worktree = %name,
                    error = %e,
                    "worktree prepare failed",
                );
                if failed {
                    if let Some(overlay) = self.registry.get(name) {
                        if let Err(mark) = overlay.mark_failed() {
                            tracing::error!(worktree = %name, error = %mark, "mark_failed failed");
                        }
                    }
                    tracing::error!(worktree = %name, "giving up after repeated failures; marked failed");
                }
            }
        }
    }

    /// 一次准备动作：注册兜底 → config.worktree → 扩展开关 → mark_ready。
    fn prepare(&self, name: &str, gitdir: &Path) -> anyhow::Result<()> {
        if self.registry.get(name).is_none() {
            // mkdir 钩子未生效（daemon 晚于 git 启动等）：补注册。
            if let Err(e) = self.registry.auto_register(name) {
                // auto_register 与显式 CAS 注册的竞态：CAS 已接管即可。
                if matches!(self.registry.get_backend(name), Some(ViewBackend::Cas(_))) {
                    return Ok(());
                }
                return Err(anyhow::anyhow!("auto_register {name}: {e}"));
            }
        }
        if matches!(self.registry.get_backend(name), Some(ViewBackend::Cas(_))) {
            return Ok(());
        }
        worktree_config::write_worktree_config(gitdir)
            .map_err(|e| anyhow::anyhow!("write config.worktree: {e}"))?;
        worktree_config::ensure_worktree_config_extension(&self.common_git_dir.join("config"))
            .map_err(|e| anyhow::anyhow!("ensure extensions.worktreeConfig: {e}"))?;
        self.registry
            .mark_ready(name)
            .map_err(|e| anyhow::anyhow!("mark_ready {name}: {e}"))?;
        Ok(())
    }
}

/// `<gitdir>` 的观测戳记：index 的 (size, mtime_ns) 与 HEAD 内容（大小写
/// 不敏感于书写形式；git 对 HEAD 写 oid 或 ref 都视为变化）。index 与 HEAD
/// 都不可读（目录刚建/已被清）→ `None`（不记录）。
fn cas_stamp(gitdir: &Path) -> Option<(u64, i64, String)> {
    let index = std::fs::metadata(gitdir.join("index"));
    let head = std::fs::read_to_string(gitdir.join("HEAD"));
    if index.is_err() && head.is_err() {
        return None;
    }
    let (size, mtime_ns) = index
        .map(|m| {
            let mtime_ns = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i64)
                .unwrap_or(0);
            (m.len(), mtime_ns)
        })
        .unwrap_or((0, 0));
    Some((size, mtime_ns, head.unwrap_or_default()))
}

/// 路径规范化（canonicalize → 剥 `\\?\` / `\\?\UNC\` 前缀 → `\` 归一为
/// `/` → ASCII 小写），仅用于边界前缀比较。
fn normalize_path_for_compare(path: &Path) -> String {
    let candidate = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = candidate.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\UNC\").map_or_else(
        || raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string(),
        |rest| format!(r"\\{rest}"),
    );
    stripped.replace('\\', "/").to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wtfs_vfs::VfsConfig;

    /// fake 布局：`<base>/git/worktrees/<name>/`（common git dir = <base>/git）。
    struct Fixture {
        dir: tempfile::TempDir,
        watcher: IndexWatcher,
        registry: Arc<VfsRegistry>,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join("git");
        std::fs::create_dir_all(git.join("worktrees")).unwrap();
        let registry = Arc::new(VfsRegistry::open(VfsConfig::new(
            dir.path().join("repo"),
            dir.path().join("store"),
        ))
        .unwrap());
        let watcher = IndexWatcher::new(git, registry.clone());
        Fixture { dir, watcher, registry }
    }

    fn write_index(f: &Fixture, name: &str, content: &str) -> PathBuf {
        let gitdir = f.dir.path().join("git").join("worktrees").join(name);
        std::fs::create_dir_all(&gitdir).unwrap();
        // B1 边界检查依据：gitdir 指向 Tower 管理的 worktree。
        write_gitdir_pointer(
            &gitdir,
            &f.dir
                .path()
                .join("repo")
                .join(".tower")
                .join("worktrees")
                .join(name),
        );
        let index = gitdir.join("index");
        std::fs::write(&index, content).unwrap();
        index
    }

    fn write_gitdir_pointer(entry: &Path, worktree_root: &Path) {
        std::fs::write(
            entry.join("gitdir"),
            format!("gitdir: {}\n", worktree_root.join(".git").display()),
        )
        .unwrap();
    }

    #[test]
    fn stable_index_triggers_ready_and_config_writes() {
        let f = fixture();
        let index = write_index(&f, "wt-3", "GIT index bytes");
        // mtime 粒度依赖文件系统：显式回拨 mtime，保证两轮之间不变化。
        let older = std::time::SystemTime::now() - Duration::from_secs(2);
        set_mtime(&index, older);

        f.watcher.scan_once().unwrap();
        assert!(
            f.registry.get("wt-3").is_none() || {
                let overlay = f.registry.get("wt-3").unwrap();
                overlay.store().state(overlay.worktree_id()).unwrap()
                    != Some(WorktreeState::Ready)
            },
            "单轮采样不得切换 ready"
        );

        f.watcher.scan_once().unwrap();
        let overlay = f.registry.get("wt-3").expect("已注册");
        assert_eq!(
            overlay.store().state(overlay.worktree_id()).unwrap(),
            Some(WorktreeState::Ready)
        );

        // config.worktree + extensions.worktreeConfig 已写。
        let config = f
            .dir
            .path()
            .join("git")
            .join("worktrees")
            .join("wt-3")
            .join("config.worktree");
        let content = std::fs::read_to_string(config).unwrap();
        for (key, value) in worktree_config::REQUIRED_KEYS {
            assert!(content.contains(&format!("{key} = {value}")));
        }
        let common = std::fs::read_to_string(f.dir.path().join("git").join("config")).unwrap();
        assert!(common.contains("worktreeConfig = true"));
    }

    #[test]
    fn index_lock_and_single_sample_block_ready() {
        let f = fixture();
        let index = write_index(&f, "wt-1", "data");
        let older = std::time::SystemTime::now() - Duration::from_secs(2);
        set_mtime(&index, older);
        std::fs::write(
            f.dir
                .path()
                .join("git")
                .join("worktrees")
                .join("wt-1")
                .join("index.lock"),
            b"",
        )
        .unwrap();
        f.watcher.scan_once().unwrap();
        f.watcher.scan_once().unwrap();
        assert!(f.registry.get("wt-1").is_none(), "index.lock 在写：不得 ready");

        // 关闭后只扫一轮：采样不足两轮，仍不切换。
        std::fs::remove_file(
            f.dir
                .path()
                .join("git")
                .join("worktrees")
                .join("wt-1")
                .join("index.lock"),
        )
        .unwrap();
        f.watcher.scan_once().unwrap();
        assert!(f.registry.get("wt-1").is_none());
    }

    #[test]
    fn removal_unregisters_overlay_and_clears_stale_upper() {
        let f = fixture();
        let index = write_index(&f, "wt-2", "data");
        let older = std::time::SystemTime::now() - Duration::from_secs(2);
        set_mtime(&index, older);
        f.watcher.scan_once().unwrap();
        f.watcher.scan_once().unwrap();
        let overlay = f.registry.get("wt-2").expect("已注册");
        let upper = f
            .dir
            .path()
            .join("store")
            .join("worktrees")
            .join(format!("wt-{}", overlay.worktree_id().0))
            .join("upper");
        std::fs::create_dir_all(&upper).unwrap();
        std::fs::write(upper.join("ghost.txt"), b"stale edit").unwrap();
        drop(overlay);

        std::fs::remove_dir_all(f.dir.path().join("git").join("worktrees").join("wt-2")).unwrap();
        f.watcher.scan_once().unwrap();
        assert!(f.registry.get("wt-2").is_none(), "元数据消失需注销");
        assert!(!upper.exists(), "旧 upper 必须随注销清理（幽灵修改防护）");
    }

    #[test]
    fn already_ready_is_settled_without_rewrites() {
        let f = fixture();
        let index = write_index(&f, "wt-4", "data");
        let older = std::time::SystemTime::now() - Duration::from_secs(2);
        set_mtime(&index, older);
        // 手动走完 ready（等价崩溃前的状态）。
        let overlay = f.registry.auto_register("wt-4").unwrap();
        overlay.mark_ready().unwrap();
        std::fs::remove_file(
            f.dir
                .path()
                .join("git")
                .join("worktrees")
                .join("wt-4")
                .join("config.worktree"),
        )
        .ok();

        f.watcher.scan_once().unwrap();
        f.watcher.scan_once().unwrap();
        // 已 ready 的 worktree 不重写配置（幂等）。
        assert!(
            !f.dir
                .path()
                .join("git")
                .join("worktrees")
                .join("wt-4")
                .join("config.worktree")
                .exists()
        );
    }

    #[test]
    fn cas_route_is_not_overwritten_by_watcher() {
        let f = fixture();
        let real = f.dir.path().join("real-wt");
        std::fs::create_dir_all(&real).unwrap();
        let manifest = Arc::new(wtfs_cas::Manifest::parse(b"", "deadbeef").unwrap());
        let shared = Arc::new(wtfs_vfs::CasShared {
            cat: Arc::new(wtfs_cas::CatFile::new(f.dir.path().join("repo"))),
            cache: Arc::new(wtfs_cas::HydrationCache::open(f.dir.path().join("store"))),
        });
        wtfs_vfs::register_cas_worktree(&f.registry, "wt-3", &real, manifest, shared).unwrap();

        let index = write_index(&f, "wt-3", "GIT index bytes");
        let older = std::time::SystemTime::now() - Duration::from_secs(2);
        set_mtime(&index, older);

        f.watcher.scan_once().unwrap();
        f.watcher.scan_once().unwrap();

        assert!(
            f.registry.get_backend("wt-3").unwrap().as_cas().is_some(),
            "watcher must not replace an explicit CAS route"
        );
        assert!(f.registry.get("wt-3").is_none());
    }

    #[test]
    fn external_worktree_outside_boundary_is_ignored() {
        let f = fixture();
        // Tower 命名但 gitdir 指向外部自建 worktree（如 ../feat）。
        let entry = f.dir.path().join("git").join("worktrees").join("wt-9");
        std::fs::create_dir_all(&entry).unwrap();
        write_gitdir_pointer(
            &entry,
            &f.dir.path().join("elsewhere").join("feat"),
        );
        let index = entry.join("index");
        std::fs::write(&index, "data").unwrap();
        let older = std::time::SystemTime::now() - Duration::from_secs(2);
        set_mtime(&index, older);

        f.watcher.scan_once().unwrap();
        f.watcher.scan_once().unwrap();

        assert!(f.registry.get("wt-9").is_none(), "外部 worktree 不得注册");
        assert!(f.registry.get_backend("wt-9").is_none());
        assert!(!entry.join("config.worktree").exists(), "外部配置不得写入");
        assert!(
            !f.dir.path().join("git").join("config").exists(),
            "common config 不得触碰"
        );
    }

    #[test]
    fn cas_wt_entry_is_not_b1_registered() {
        let f = fixture();
        // gitdir 指向 `cas-wt/<name>`（CAS 布局）但路由未注册（显式注册前的
        // 空窗）：不得误走 B1 auto_register 污染主仓配置。
        let entry = f.dir.path().join("git").join("worktrees").join("wt-5");
        std::fs::create_dir_all(&entry).unwrap();
        let cas_wt = f.dir.path().join("store").join("cas-wt").join("wt-5");
        std::fs::create_dir_all(&cas_wt).unwrap();
        write_gitdir_pointer(&entry, &cas_wt);
        let index = entry.join("index");
        std::fs::write(&index, "seed").unwrap();
        let older = std::time::SystemTime::now() - Duration::from_secs(2);
        set_mtime(&index, older);

        f.watcher.scan_once().unwrap();
        f.watcher.scan_once().unwrap();

        assert!(
            f.registry.get("wt-5").is_none(),
            "cas-wt 下的目录不得走 B1 注册"
        );
        assert!(!entry.join("config.worktree").exists());
        assert!(!f.dir.path().join("git").join("config").exists());
    }

    #[test]
    fn cas_head_change_triggers_refresh_head() {
        let f = fixture();
        // 真实 mini git repo：refresh_head 需要 `git rev-parse HEAD` 可用。
        let real = f.dir.path().join("real-wt");
        std::fs::create_dir_all(&real).unwrap();
        assert_git_ok(&real, &["init", "-b", "master"]);
        std::fs::write(real.join("a.txt"), b"hello\n").unwrap();
        assert_git_ok(&real, &["add", "."]);
        assert_git_ok(&real, &["commit", "-m", "init"]);
        let head = git_stdout(&real, &["rev-parse", "HEAD"]);

        let manifest = Arc::new(wtfs_cas::Manifest::parse(b"", "deadbeef").unwrap());
        let shared = Arc::new(wtfs_vfs::CasShared {
            cat: Arc::new(wtfs_cas::CatFile::new(f.dir.path().join("repo"))),
            cache: Arc::new(wtfs_cas::HydrationCache::open(f.dir.path().join("store"))),
        });
        wtfs_vfs::register_cas_worktree(&f.registry, "wt-7", &real, manifest, shared).unwrap();

        let gitdir = f.dir.path().join("git").join("worktrees").join("wt-7");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/master\n").unwrap();
        let index = gitdir.join("index");
        std::fs::write(&index, "seed").unwrap();
        let older = std::time::SystemTime::now() - Duration::from_secs(2);
        set_mtime(&index, older);

        // 首轮：只记录初始戳记，不刷新。
        f.watcher.scan_once().unwrap();
        let backend = f.registry.get_backend("wt-7").unwrap().as_cas().cloned().unwrap();
        assert_eq!(backend.manifest_commit(), "deadbeef", "首次观测不得刷新");
        drop(backend);

        // HEAD 内容变化（等价 commit / 切换）→ 第二轮自动 refresh_head。
        std::fs::write(gitdir.join("HEAD"), format!("{head}\n")).unwrap();
        f.watcher.scan_once().unwrap();
        let backend = f.registry.get_backend("wt-7").unwrap().as_cas().cloned().unwrap();
        assert_eq!(
            backend.manifest_commit(),
            head,
            "HEAD 戳记变化必须触发 refresh_head"
        );

        // 戳记未变：不再刷新（manifest 保持当前 commit）。
        f.watcher.scan_once().unwrap();
        assert_eq!(backend.manifest_commit(), head);
    }

    #[test]
    fn cas_stamp_records_index_and_head() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(cas_stamp(dir.path()), None, "index 与 HEAD 都缺失 → None");
        std::fs::write(dir.path().join("HEAD"), "ref: refs/heads/master\n").unwrap();
        let (size, mtime_ns, head) = cas_stamp(dir.path()).unwrap();
        assert_eq!((size, mtime_ns), (0, 0), "index 缺失时以 0 占位");
        assert!(head.contains("refs/heads/master"));

        let older = std::time::SystemTime::now() - Duration::from_secs(2);
        std::fs::write(dir.path().join("index"), b"seed").unwrap();
        set_mtime(&dir.path().join("index"), older);
        let stamp = cas_stamp(dir.path()).unwrap();
        assert_ne!(stamp, (0, 0, String::new()));
        assert_eq!(stamp.2, "ref: refs/heads/master\n");
        let unchanged = cas_stamp(dir.path()).unwrap();
        assert_eq!(stamp, unchanged, "未变化时戳记稳定");
    }

    #[test]
    fn normalize_path_for_compare_is_case_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("Sub").join("Dir");
        std::fs::create_dir_all(&nested).unwrap();
        let a = normalize_path_for_compare(&nested);
        let b = normalize_path_for_compare(&dir.path().join("SUB").join("DIR"));
        assert_eq!(a, b, "大小写不同的同一目录必须归一");
        assert!(!a.contains('\\'), "分隔符必须归一为 /：{a}");
    }

    fn assert_git_ok(repo: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-c")
            .arg("user.name=wtfs-test")
            .arg("-c")
            .arg("user.email=wtfs-test@example.com")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git CLI must be available");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn git_stdout(repo: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git CLI must be available");
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn set_mtime(path: &Path, t: std::time::SystemTime) {
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap();
        file.set_modified(t).unwrap();
    }
}
