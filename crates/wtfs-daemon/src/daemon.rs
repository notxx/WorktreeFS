//! wtfsd 编排（spec §5.3/§6.1/§2.2）：挂载生命周期 → 注册表 → index watcher →
//! 控制管道，统一在一个 `Daemon` 里。
//!
//! 生命周期：
//!
//! 1. [`Daemon::start`]：校验仓库 → 打开 [`VfsRegistry`]（模板/overlay 存储
//!    就绪）→ `mount_directory(<repo>/.tower/worktrees)` → 启动 index watcher。
//!    挂载点目录由 VFS 移除/重建（WinFSP 目录挂载语义），daemon 不预建。
//! 2. [`Daemon::serve_until_stopped`]：控制管道阻塞服务，`Stop` 请求、外部
//!    [`Daemon::request_stop`] 或空闲超时（`idle_timeout`：0 worktree 且
//!    0 打开句柄持续超限）后返回。
//! 3. [`Daemon::shutdown`]/drop：watcher、管道线程 join；[`MountedVolume`]
//!    卸载并恢复空挂载点目录。
//!
//! 资源收敛（P1）：全实例共享单一 `Arc<CasShared>`（`git cat-file` 进程池 +
//! HydrationCache）与 `manifest` LRU 缓存，注册任意多个 worktree 也不再泄漏
//! 常驻子进程。启动顺序（P0）：`run_foreground` 先抢 `daemon.lock` 单实例锁、
//! 先同步绑定控制管道，两者都成功才触碰 WinFSP 挂载点。
//!
//! 崩溃恢复：注册表与状态机元数据持久在 SQLite；重启后 auto_register 走
//! reopen 路径，index watcher 对已 ready 的 worktree 幂等跳过。
//! `Daemon` 经 `Arc` 与管道 handler 共享，全部可变状态用锁内化。

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use wtfs_cas::{CatFile, HydrationCache, Manifest};
use wtfs_core::OverlayStore;
use wtfs_vfs::{
    CasShared, MountedVolume, VfsConfig, VfsRegistry, register_cas_worktree,
};

use crate::config::{self, DaemonConfig};
use crate::gc::{self, GcContext};
use crate::logging;
use crate::pipe::{self, PipeControl, PipeEnvelope, PipeRequest, PipeServer};
use crate::run_state::{self, RunRecord};
use crate::watcher::IndexWatcher;

/// manifest 进程内缓存容量：同一 HEAD 的重复注册/恢复不再反复 fork git。
const MANIFEST_CACHE_CAPACITY: usize = 8;

/// `git cat-file` 进程池大小（每仓库常驻上限）。
const CAT_FILE_POOL_SIZE: usize = 2;

/// 停机/空闲轮询等待间隔（Condvar 超时唤醒节奏）。
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(500);

pub struct Daemon {
    cfg: DaemonConfig,
    registry: Arc<VfsRegistry>,
    /// 启动时探测一次并缓存（`status` 不再每次 fork git）。
    common_git_dir: PathBuf,
    /// 全实例共享的 CAS 后端（cat-file 进程池 + hydration 缓存）。
    cas_shared: Arc<CasShared>,
    /// `HEAD → Manifest` LRU（容量 [`MANIFEST_CACHE_CAPACITY`]）。
    manifest_cache: Mutex<lru::LruCache<String, Arc<Manifest>>>,
    volume: Mutex<Option<MountedVolume>>,
    watcher_stop: Mutex<Option<Arc<AtomicBool>>>,
    watcher_join: Mutex<Option<std::thread::JoinHandle<()>>>,
    pipe: Mutex<Option<PipeControl>>,
    pipe_join: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// 停机条件变量（`request_stop`/`Stop` 请求立即唤醒等待循环）。
    idle: Arc<(Mutex<bool>, Condvar)>,
    started_at: Instant,
    stop: Arc<AtomicBool>,
}

/// `wtfs status` / pipe `status` 的报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReport {
    pub pid: u32,
    pub uptime_ms: u64,
    pub mounted: bool,
    pub mount_point: String,
    pub repo_root: String,
    pub store_root: String,
    pub pipe_name: String,
    pub dedupe_enabled: bool,
    pub common_git_dir: String,
    pub worktrees: Vec<WorktreeStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeStatus {
    pub name: String,
    pub worktree_id: i64,
    pub state: String,
}

/// `git -C <dir> <args>` 成功返回 stdout。
fn git_stdout(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = wtfs_core::hidden_command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| anyhow::anyhow!("spawn git: {e}"))?;
    if !out.status.success() {
        anyhow::bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// daemon 启动时恢复 `store/cas-wt/*` 的 CAS 视图。
///
/// CAS 路由只存在内存里；unmount / 崩溃后重启若不恢复，真实 worktree
/// 仍在 git 注册表中但虚拟路径消失，且 `worktree-add` 会因目录已存在
/// 拒绝重建。这里按真实 worktree 的 HEAD 重建 manifest 与视图（全部视图
/// 共享同一 `CasShared` 与 manifest LRU）。
fn recover_cas_views(
    cfg: &DaemonConfig,
    registry: &VfsRegistry,
    cas_shared: &Arc<CasShared>,
    manifest_cache: &Mutex<lru::LruCache<String, Arc<Manifest>>>,
) {
    let cas_root = cfg.store_root.join("cas-wt");
    let entries = match std::fs::read_dir(&cas_root) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let real = entry.path();
        if !real.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() || name.contains('/') || name.contains('\\') {
            continue;
        }
        if !real.join(".git").is_file() {
            continue;
        }
        // 上次异常退出可能把账本留在挂载视图上；此刻挂载尚未恢复，虚拟
        // 路径不可用会让 git 把 worktree 判成丢失（可被 prune 清掉元数据）。
        // 先改回真实目录（幂等）。
        if wtfs_core::worktree_gitdir::recorded_worktree_path(&real)
            .ok()
            .flatten()
            .as_deref()
            != Some(real.as_path())
            && let Err(e) = wtfs_core::worktree_gitdir::set_recorded_worktree_path(&real, &real)
        {
            tracing::warn!(worktree = %name, error = %e, "restore worktree gitdir before recovery failed");
            continue;
        }
        let head = match git_stdout(&real, &["rev-parse", "HEAD"]) {
            Ok(head) => head.trim().to_string(),
            Err(e) => {
                tracing::warn!(worktree = %name, error = %e, "skip CAS recovery: HEAD unavailable");
                continue;
            }
        };
        if head.is_empty() {
            continue;
        }
        let manifest = match cached_manifest(&cfg.repo_root, &head, manifest_cache) {
            Ok(manifest) => manifest,
            Err(e) => {
                tracing::warn!(worktree = %name, head = %head, error = %e, "skip CAS recovery: manifest load failed");
                continue;
            }
        };
        match register_cas_worktree(registry, &name, &real, manifest, cas_shared.clone()) {
            Ok(cas) => {
                cas.set_absorbing(false);
                tracing::info!(worktree = %name, head = %head, "recovered CAS view");
            }
            Err(e) => tracing::warn!(worktree = %name, error = %e, "CAS recovery failed"),
        }
    }
}

/// 把已注册 CAS 视图的 git 账本指向挂载点（挂载服务后调用）。
///
/// 真实 `cas-wt/<name>` 是稀疏目录：只有按需 hydrate 的文件落盘。账本若
/// 仍报真实路径，`git worktree list` 与构建工具会在稀疏目录里找文件。
fn point_cas_gitdirs_at_view(registry: &VfsRegistry, store_root: &Path, mount_point: &Path) {
    for name in registry.names() {
        if !registry
            .get_backend(&name)
            .is_some_and(|backend| backend.as_cas().is_some())
        {
            continue;
        }
        let real = store_root.join("cas-wt").join(&name);
        let view = mount_point.join(&name);
        if let Err(e) = wtfs_core::worktree_gitdir::set_recorded_worktree_path(&real, &view) {
            tracing::warn!(
                worktree = %name,
                error = %e,
                "point worktree gitdir at the mount view failed"
            );
        }
    }
}

/// 把已注册 CAS 视图的 git 账本改回真实落盘目录（卸载前调用）。
fn point_cas_gitdirs_at_real(registry: &VfsRegistry, store_root: &Path) {
    for name in registry.names() {
        if !registry
            .get_backend(&name)
            .is_some_and(|backend| backend.as_cas().is_some())
        {
            continue;
        }
        let real = store_root.join("cas-wt").join(&name);
        if let Err(e) = wtfs_core::worktree_gitdir::set_recorded_worktree_path(&real, &real) {
            tracing::warn!(
                worktree = %name,
                error = %e,
                "restore worktree gitdir to the real dir failed"
            );
        }
    }
}

/// manifest 进程内 LRU 查取（容量 [`MANIFEST_CACHE_CAPACITY`]）。
fn cached_manifest(
    repo_root: &Path,
    head: &str,
    manifest_cache: &Mutex<lru::LruCache<String, Arc<Manifest>>>,
) -> anyhow::Result<Arc<Manifest>> {
    if let Some(hit) = manifest_cache.lock().get(head) {
        return Ok(hit.clone());
    }
    let manifest = Arc::new(Manifest::load(repo_root, head)?);
    manifest_cache.lock().put(head.to_string(), manifest.clone());
    Ok(manifest)
}

impl Daemon {
    /// 启动：挂载 + watcher（测试可用 [`Daemon::start_without_mount`] 只起
    /// watcher/管道，无需 WinFSP）。
    pub fn start(cfg: DaemonConfig) -> anyhow::Result<Arc<Self>> {
        Self::start_with_shared_cache(cfg, true, None)
    }

    /// 无 WinFSP 环境（单元/无挂载集成测试）用：只起 watcher，不挂载。
    pub fn start_without_mount(cfg: DaemonConfig) -> anyhow::Result<Arc<Self>> {
        Self::start_with_shared_cache(cfg, false, None)
    }

    /// 启动并可注入共享 [`HydrationCache`]（Hub 模式多仓库共用同一实例；
    /// `None` 时按 `cfg.effective_cas_cache_root()` 打开本仓库生效缓存）。
    pub fn start_with_shared_cache(
        cfg: DaemonConfig,
        mount: bool,
        shared_cache: Option<Arc<HydrationCache>>,
    ) -> anyhow::Result<Arc<Self>> {
        let cache = shared_cache.unwrap_or_else(|| {
            Arc::new(HydrationCache::open_cache_dir(cfg.effective_cas_cache_root()))
        });
        Self::start_inner(cfg, mount, cache)
    }

    fn start_inner(
        cfg: DaemonConfig,
        mount: bool,
        cache: Arc<HydrationCache>,
    ) -> anyhow::Result<Arc<Self>> {
        if !cfg.repo_root.is_dir() {
            anyhow::bail!("repo root not found: {}", cfg.repo_root.display());
        }
        let mut vfs_cfg = VfsConfig::new(&cfg.repo_root, &cfg.store_root);
        vfs_cfg.dedupe_enabled = cfg.dedupe_enabled;
        vfs_cfg.volume_serial = cfg.volume_serial;
        vfs_cfg.dispatcher_threads = cfg.dispatcher_threads;
        let registry = Arc::new(VfsRegistry::open(vfs_cfg)?);
        let cat = Arc::new(CatFile::with_pool_size(&cfg.repo_root, CAT_FILE_POOL_SIZE));
        let cas_shared = Arc::new(CasShared { cat, cache });
        let manifest_cache = Mutex::new(lru::LruCache::new(
            NonZeroUsize::new(MANIFEST_CACHE_CAPACITY).expect("non-zero"),
        ));
        let common_git_dir = probe_common_git_dir(&cfg);
        recover_cas_views(&cfg, registry.as_ref(), &cas_shared, &manifest_cache);

        let volume = if mount {
            // 挂载点父目录（.tower/）由 Tower 预建；缺则补建。挂载点目录本身
            // 交给 mount_directory 处理（移除空目录 → winfsp 重建 → 卸载恢复）。
            if let Some(parent) = cfg.mount_point.parent() {
                std::fs::create_dir_all(parent)?;
            }
            Some(
                wtfs_vfs::mount_directory(&cfg.mount_point, registry.clone()).map_err(|e| {
                    anyhow::anyhow!("mount {}: {e}", cfg.mount_point.display())
                })?,
            )
        } else {
            None
        };
        // 挂载已在服务：把已注册 CAS 视图的 git 账本指向挂载点，让
        // `git worktree list` 与一切从 git 派生路径的工具落在视图里。
        if volume.is_some() {
            point_cas_gitdirs_at_view(&registry, &cfg.store_root, &cfg.mount_point);
        }

        let watcher = Arc::new(IndexWatcher::new(common_git_dir.clone(), registry.clone()));
        let (watcher_stop, watcher_join) = watcher.spawn(cfg.poll_interval);

        Ok(Arc::new(Self {
            cfg,
            registry,
            common_git_dir,
            cas_shared,
            manifest_cache,
            volume: Mutex::new(volume),
            watcher_stop: Mutex::new(Some(watcher_stop)),
            watcher_join: Mutex::new(Some(watcher_join)),
            pipe: Mutex::new(None),
            pipe_join: Mutex::new(None),
            idle: Arc::new((Mutex::new(false), Condvar::new())),
            started_at: Instant::now(),
            stop: Arc::new(AtomicBool::new(false)),
        }))
    }

    /// 阻塞服务控制管道直到停机请求；返回即进入卸载收尾。
    pub fn serve_until_stopped(self: &Arc<Self>) -> anyhow::Result<()> {
        let daemon = self.clone();
        let handler: pipe::EnvelopeHandler =
            Arc::new(move |envelope| daemon.handle_envelope(envelope));
        let (control, join) = PipeServer::spawn_envelope(self.cfg.pipe_name.clone(), handler)
            .map_err(|e| anyhow::anyhow!("open pipe {}: {e}", self.cfg.pipe_name))?;
        *self.pipe.lock() = Some(control);
        *self.pipe_join.lock() = Some(join);
        tracing::info!(
            mount_point = %self.cfg.mount_point.display(),
            pipe = %self.cfg.pipe_name,
            "wtfsd serving"
        );
        self.wait_for_stop()
    }

    /// 外部已绑定管道时（`run_foreground` 先绑管道后挂载的启动顺序）挂接
    /// 控制句柄，由 [`Daemon::wait_for_stop`] 统一等待与收尾。
    pub fn attach_pipe(&self, control: PipeControl, join: std::thread::JoinHandle<()>) {
        *self.pipe.lock() = Some(control);
        *self.pipe_join.lock() = Some(join);
    }

    /// 停机等待循环：`Stop` 请求 / [`Daemon::request_stop`] 经条件变量立即
    /// 唤醒；配置了 `idle_timeout` 时 0 worktree + 0 打开句柄持续超限自动
    /// 停机卸载（P1 空闲休眠）。返回即进入管道/卷收尾。
    fn wait_for_stop(self: &Arc<Self>) -> anyhow::Result<()> {
        let idle_timeout = self.cfg.idle_timeout.filter(|d| !d.is_zero());
        let (stopped, cond) = &*self.idle;
        let mut stopped = stopped.lock();
        while !*stopped {
            if let Some(timeout) = idle_timeout {
                if self.registry.names().is_empty()
                    && self.registry.open_handle_count() == 0
                    && self.registry.last_activity_elapsed() >= timeout
                {
                    tracing::info!(
                        idle_secs = timeout.as_secs(),
                        "idle timeout reached; auto-stopping daemon"
                    );
                    break;
                }
            }
            let _ = cond.wait_for(&mut stopped, STOP_POLL_INTERVAL);
        }
        self.stop.store(true, Ordering::Relaxed);
        tracing::info!("stop requested; shutting down");
        if let Some(control) = self.pipe.lock().take() {
            control.stop();
        }
        if let Some(join) = self.pipe_join.lock().take() {
            let _ = join.join();
        }
        Ok(())
    }

    /// 外部（测试等）触发停机。
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(control) = &*self.pipe.lock() {
            control.stop();
        }
        let (stopped, cond) = &*self.idle;
        *stopped.lock() = true;
        cond.notify_all();
    }

    /// 停 watcher、卸载卷。幂等；drop 兜底再调一次。
    pub fn shutdown(&self) {
        if let Some(stop) = self.watcher_stop.lock().take() {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(join) = self.watcher_join.lock().take() {
            let _ = join.join();
        }
        // 挂载即将消失：账本必须改回真实目录，否则 git 会把 worktree 判成
        // 丢失（虚拟路径不存在 → prunable，可被 prune 清掉元数据）。
        point_cas_gitdirs_at_real(&self.registry, &self.cfg.store_root);
        if let Some(volume) = self.volume.lock().take() {
            volume.unmount();
        }
        self.dump_profile_report();
    }

    /// profiler 启用时（`WTFS_VFS_PROFILE=1`）把累计报告 best-effort 落到
    /// `log_dir/vfs-profile-<repo_id>.txt` 并入日志（M13/B130100；多项目下
    /// 按仓库区分文件名）。
    fn dump_profile_report(&self) {
        if !wtfs_core::profiling::enabled() {
            return;
        }
        let report = wtfs_core::profiling::report();
        tracing::info!(target: "vfs_profile", "\n{}", report);
        let path = self
            .cfg
            .log_dir
            .join(format!("vfs-profile-{}.txt", config::repo_id(&self.cfg.repo_root)));
        match (std::fs::create_dir_all(&self.cfg.log_dir), std::fs::write(&path, &report)) {
            (Ok(()), Ok(())) => {
                tracing::info!(target: "vfs_profile", path = %path.display(), "profile report written");
            }
            (Err(e), _) | (_, Err(e)) => {
                tracing::warn!(target: "vfs_profile", path = %path.display(), error = %e, "failed to write profile report");
            }
        }
    }

    pub fn config(&self) -> &DaemonConfig {
        &self.cfg
    }

    pub fn registry(&self) -> &Arc<VfsRegistry> {
        &self.registry
    }

    pub fn is_mounted(&self) -> bool {
        self.volume.lock().is_some()
    }

    pub fn status(&self) -> StatusReport {
        let mut worktrees = Vec::new();
        let mut names = self.registry.names();
        names.sort();
        for name in names {
            // M18：同一注册表可同时挂 B1 overlay 与 C CAS 视图。B1 报 DB
            // 状态机；CAS 视图注册即 ready（无状态机）。
            let state = match self.registry.get_backend(&name) {
                Some(backend) => match backend.as_overlay() {
                    Some(overlay) => overlay
                        .store()
                        .state(overlay.worktree_id())
                        .ok()
                        .flatten()
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| "unknown".to_string()),
                    None => "ready (cas)".to_string(),
                },
                None => "unknown".to_string(),
            };
            let worktree_id = match self.registry.get_backend(&name) {
                Some(backend) => match backend.as_overlay() {
                    Some(overlay) => overlay.worktree_id().0,
                    // CAS 视图无 DB 行；id 与 FNV 派生路由无关联，报 0。
                    None => 0,
                },
                None => 0,
            };
            worktrees.push(WorktreeStatus {
                name,
                worktree_id,
                state,
            });
        }
        StatusReport {
            pid: std::process::id(),
            uptime_ms: self.started_at.elapsed().as_millis() as u64,
            mounted: self.volume.lock().is_some(),
            mount_point: self.cfg.mount_point.to_string_lossy().into_owned(),
            repo_root: self.cfg.repo_root.to_string_lossy().into_owned(),
            store_root: self.cfg.store_root.to_string_lossy().into_owned(),
            pipe_name: self.cfg.pipe_name.clone(),
            dedupe_enabled: self.cfg.dedupe_enabled,
            common_git_dir: self.common_git_dir.to_string_lossy().into_owned(),
            worktrees,
        }
    }

    /// 信封分发：`env.repo` 指向其他仓库时立即拒绝（防跨仓串台）；`None`
    /// 表示本地默认路由（per-repo daemon 即本仓库）。
    pub fn handle_envelope(self: &Arc<Self>, envelope: &PipeEnvelope) -> serde_json::Value {
        if let Some(repo) = &envelope.repo {
            if config::normalize_root(Path::new(repo)) != config::normalize_root(&self.cfg.repo_root)
            {
                return pipe::err_value(format!(
                    "request targets repo {repo}, but this daemon serves {}",
                    self.cfg.repo_root.display()
                ));
            }
        }
        self.handle_request(&envelope.request)
    }

    /// 管道请求分发（CLI `wtfs status/gc/unmount` 的数据来源）。
    pub fn handle_request(self: &Arc<Self>, request: &PipeRequest) -> serde_json::Value {
        match request {
            PipeRequest::Status => {
                let report = self.status();
                match serde_json::to_value(report) {
                    Ok(value) => pipe::ok_value(serde_json::json!({ "status": value })),
                    Err(e) => pipe::err_value(format!("serialize status: {e}")),
                }
            }
            PipeRequest::RegisterCas {
                name,
                real_worktree,
                head,
                absorbing,
            } => self.handle_register_cas(name, Path::new(real_worktree), head, *absorbing),
            PipeRequest::FinishCas { name } => {
                match self.registry.get_backend(name).and_then(|b| b.as_cas().cloned()) {
                    Some(cas) => {
                        cas.set_absorbing(false);
                        pipe::ok_value(serde_json::json!({}))
                    }
                    None => pipe::err_value(format!("cas view not registered: {name}")),
                }
            }
            PipeRequest::RemoveCas { name } => {
                self.registry.unregister(name);
                // 账本可能指向挂载视图（挂载期写入）；注销后视图不再服务，
                // 改回真实目录，避免后续 `git worktree remove` 找不到工作树。
                let real = self.cfg.store_root.join("cas-wt").join(name);
                if real.join(".git").is_file()
                    && let Err(e) =
                        wtfs_core::worktree_gitdir::set_recorded_worktree_path(&real, &real)
                {
                    tracing::warn!(worktree = %name, error = %e, "restore worktree gitdir failed");
                }
                pipe::ok_value(serde_json::json!({}))
            }
            PipeRequest::Gc { dry_run, max_age_days } => self.handle_gc(*dry_run, *max_age_days),
            PipeRequest::Stop => {
                self.stop.store(true, Ordering::Relaxed);
                // 唤醒 accept/serve 循环，尽快进入卸载收尾。
                if let Some(control) = &*self.pipe.lock() {
                    control.stop();
                }
                let (stopped, cond) = &*self.idle;
                *stopped.lock() = true;
                cond.notify_all();
                pipe::ok_value(serde_json::json!({}))
            }
        }
    }

    fn handle_register_cas(
        &self,
        name: &str,
        real_worktree: &Path,
        head: &str,
        absorbing: bool,
    ) -> serde_json::Value {
        // 归属校验：真实 worktree 必须位于本仓库 store_root 之下（CAS 布局
        // `<store_root>/cas-wt/<name>`），防止跨仓库 worktree 注册进来。
        let store_norm = config::normalize_root(&self.cfg.store_root);
        let worktree_norm = config::normalize_root(real_worktree);
        if worktree_norm != store_norm && !worktree_norm.starts_with(&format!("{store_norm}/")) {
            return pipe::err_value(format!(
                "cas worktree {} is outside this daemon's store root {}",
                real_worktree.display(),
                self.cfg.store_root.display()
            ));
        }
        let manifest = match self.manifest_for(head) {
            Ok(manifest) => manifest,
            Err(e) => return pipe::err_value(format!("manifest load: {e}")),
        };
        match register_cas_worktree(
            self.registry.as_ref(),
            name,
            real_worktree,
            manifest,
            self.cas_shared.clone(),
        ) {
            Ok(cas) => {
                cas.set_absorbing(absorbing);
                pipe::ok_value(serde_json::json!({}))
            }
            Err(e) => pipe::err_value(format!("register cas: {e}")),
        }
    }

    fn manifest_for(&self, head: &str) -> anyhow::Result<Arc<Manifest>> {
        cached_manifest(&self.cfg.repo_root, head, &self.manifest_cache)
    }

    fn handle_gc(&self, dry_run: bool, max_age_days: Option<u64>) -> serde_json::Value {
        let max_age = max_age_days
            .map(|days| Duration::from_secs(days.saturating_mul(24 * 3600)))
            .unwrap_or(self.cfg.template_max_age);
        let ctx = GcContext {
            mount_root: &self.cfg.mount_point,
            store_root: &self.cfg.store_root,
            registry: Some(&self.registry),
            mounted: self.is_mounted(),
            max_age,
        };
        let gc_plan = match gc::plan_with_cache(&ctx, Some(self.cas_shared.cache.as_ref())) {
            Ok(gc_plan) => gc_plan,
            Err(e) => return pipe::err_value(format!("gc plan: {e}")),
        };
        let plan_value = match serde_json::to_value(&gc_plan) {
            Ok(v) => v,
            Err(e) => return pipe::err_value(format!("serialize gc plan: {e}")),
        };
        if dry_run {
            return pipe::ok_value(serde_json::json!({
                "gc": { "dry_run": true, "summary": gc_plan.summary(), "plan": plan_value }
            }));
        }
        match gc::apply_with_cache(
            &ctx,
            &gc_plan,
            Some(self.cas_shared.cache.as_ref()),
            gc::DEFAULT_CACHE_MAX_BYTES,
        ) {
            Ok(report) => {
                let report_value = serde_json::to_value(&report).unwrap_or_default();
                pipe::ok_value(serde_json::json!({
                    "gc": {
                        "dry_run": false,
                        "summary": gc_plan.summary(),
                        "plan": plan_value,
                        "report": report_value,
                        "report_summary": report.summary(),
                    }
                }))
            }
            Err(e) => pipe::err_value(format!("gc apply: {e}")),
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 探测主仓库 common git dir；git 不可用时回退 `<repo>/.git`。
pub fn probe_common_git_dir(cfg: &DaemonConfig) -> std::path::PathBuf {
    let output = wtfs_core::hidden_command("git")
        .arg("-C")
        .arg(&cfg.repo_root)
        .args(["rev-parse", "--git-common-dir"])
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if s.is_empty() {
                cfg.common_git_dir()
            } else {
                let p = std::path::PathBuf::from(&s);
                if p.is_absolute() {
                    p
                } else {
                    cfg.repo_root.join(p)
                }
            }
        }
        _ => cfg.common_git_dir(),
    }
}

/// wtfsd 进程主路径：抢锁 → 绑管道 → 挂载 → serve；返回即已完全停机卸载。
///
/// 启动顺序（P0）：先拿 `<store_root>/daemon.lock` 单实例锁（已被占用立即
/// 报错退出），再同步绑定控制管道（fail-fast），两者都成功才启动 WinFSP
/// 挂载——抢不到锁或管道时绝不触碰挂载点。启动成功后写 `run/<repo-id>.json`
/// 运行态登记，退出时清理。
pub fn run_foreground(cfg: DaemonConfig) -> anyhow::Result<()> {
    logging::init(&cfg);
    if let Err(e) = wtfs_core::preflight_git(&cfg.repo_root) {
        tracing::error!(error = %e, "git preflight failed");
        return Err(anyhow::anyhow!("{e}"));
    }
    if let Err(e) = wtfs_vfs::preflight_winfsp() {
        tracing::error!(error = %e, "WinFSP preflight failed");
        return Err(anyhow::anyhow!("{e}"));
    }

    // 1. 单实例锁：已被占用立即退出。
    std::fs::create_dir_all(&cfg.store_root)
        .map_err(|e| anyhow::anyhow!("create store root {}: {e}", cfg.store_root.display()))?;
    let lock_path = cfg.store_root.join("daemon.lock");
    let daemon_lock = match wtfs_core::FileLock::try_acquire(&lock_path) {
        Ok(Some(lock)) => lock,
        Ok(None) => anyhow::bail!(
            "another wtfsd instance is already serving {} ({} held)",
            cfg.repo_root.display(),
            lock_path.display()
        ),
        Err(e) => anyhow::bail!("acquire {}: {e}", lock_path.display()),
    };

    // 2. 先绑控制管道（同步首绑 fail-fast）：handler 经槽位惰性指向尚未
    //    构造的 Daemon，挂载完成前到达的请求得到 starting 错误而非挂死。
    let daemon_slot: Arc<OnceLock<Arc<Daemon>>> = Arc::new(OnceLock::new());
    let handler_slot = daemon_slot.clone();
    let handler: pipe::EnvelopeHandler = Arc::new(move |envelope| match handler_slot.get() {
        Some(daemon) => daemon.handle_envelope(envelope),
        None => pipe::err_value("wtfsd is starting"),
    });
    let (control, pipe_join) = PipeServer::spawn_envelope(cfg.pipe_name.clone(), handler)
        .map_err(|e| anyhow::anyhow!("bind pipe {}: {e}", cfg.pipe_name))?;

    // 3. 管道就绪后才启动挂载；挂载失败则停管道退出，未触碰挂载点。
    let daemon = match Daemon::start_with_shared_cache(cfg, true, None) {
        Ok(daemon) => daemon,
        Err(e) => {
            control.stop();
            let _ = pipe_join.join();
            return Err(anyhow::anyhow!("start daemon: {e}"));
        }
    };
    let _ = daemon_slot.set(daemon.clone());
    daemon.attach_pipe(control, pipe_join);

    // 4. 运行态登记（wtfs status 全局汇总的发现来源）。
    let repo_id = config::repo_id(&daemon.config().repo_root);
    let record = RunRecord {
        repo_id: repo_id.clone(),
        repo_root: daemon.config().repo_root.to_string_lossy().into_owned(),
        mount_point: daemon.config().mount_point.to_string_lossy().into_owned(),
        store_root: daemon.config().store_root.to_string_lossy().into_owned(),
        pipe_name: daemon.config().pipe_name.clone(),
        pid: std::process::id(),
        started_unix_ms: run_state::unix_ms_now(),
        mode: "daemon".to_string(),
    };
    if let Err(e) = run_state::write_run_record(&daemon.config().run_dir, &record) {
        tracing::warn!(error = %e, "failed to write run record");
    }

    let report = daemon.status();
    tracing::info!(
        pid = report.pid,
        mount_point = %report.mount_point,
        store_root = %report.store_root,
        pipe = %report.pipe_name,
        "wtfsd started"
    );
    let result = daemon.wait_for_stop();
    daemon.shutdown();
    run_state::remove_run_record(&daemon.config().run_dir, &repo_id);
    drop(daemon_lock);
    match result {
        Ok(()) => {
            tracing::info!("wtfsd stopped cleanly (unmounted)");
            Ok(())
        }
        Err(e) => {
            tracing::error!(error = %e, "wtfsd exited with error");
            Err(e)
        }
    }
}
