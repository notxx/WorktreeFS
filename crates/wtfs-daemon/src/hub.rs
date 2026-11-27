//! MultiRepoHub（P2，spec §2.2/§3.4）：用户级单进程多仓库托管。
//!
//! * 持 `<wtfs_root>/hub.lock` 单实例锁，监听 `\\.\pipe\wtfs-hub`；
//! * 按请求信封的 `repo` 动态懒加载对应仓库的 [`Daemon`]
//!   （`DashMap<repo_id, Arc<Daemon>>`），多仓库共享同一全局
//!   [`HydrationCache`]（默认逐出预算 4 GiB）；
//! * 各仓库运行态同步登记到 `run/<repo-id>.json`（`mode: "hub"`，
//!   `pipe_name` 指向 hub 管道，与 per-repo 登记格式兼容，`wtfs status`
//!   全局汇总两种模式通吃）；
//! * 无 `repo` 的 `Status` 返回 `{"ok":true,"hub":true,"repos":[...]}` 汇总；
//!   带 `repo` 的 `Stop` 单独卸载该仓库，无 `repo` 的 `Stop` 关停整个 Hub；
//! * 后台巡检线程定期卸载超过 `idle_timeout` 的空闲仓库并执行全局缓存 GC。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use parking_lot::{Condvar, Mutex};
use wtfs_cas::HydrationCache;

use crate::config::{self, DaemonConfig, DEFAULT_HUB_PIPE_NAME, DEFAULT_IDLE_TIMEOUT_SECS};
use crate::daemon::Daemon;
use crate::logging;
use crate::pipe::{self, EnvelopeHandler, PipeControl, PipeEnvelope, PipeRequest, PipeServer};
use crate::run_state::{self, RunRecord};

/// Hub 模式共享缓存的全局逐出预算（4 GiB）。
pub const DEFAULT_HUB_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// 空闲巡检/缓存 GC 周期。
const REAP_INTERVAL: Duration = Duration::from_secs(30);

/// 巡检线程的步进睡眠（快速响应 stop）。
const REAP_STEP: Duration = Duration::from_millis(200);

/// run 登记里的 hub 模式标记。
const HUB_MODE: &str = "hub";

#[derive(Debug, Clone)]
pub struct HubConfig {
    /// Hub 控制管道名（默认 `\\.\pipe\wtfs-hub`）。
    pub pipe_name: String,
    /// wtfs 根（`repos/`、`logs/`、`run/`、`cas-cache/` 与 `hub.lock` 所在）。
    pub wtfs_root: PathBuf,
    /// 仓库空闲自动卸载阈值（`None`/零值 = 禁用）。
    pub idle_timeout: Option<Duration>,
    /// 全局共享缓存逐出预算（字节）。
    pub cache_max_bytes: u64,
    /// 仓库 daemon 的 WinFSP dispatcher 线程数。
    pub dispatcher_threads: u32,
    /// RUST_LOG 未设置时的默认级别。
    pub log_level: String,
}

impl HubConfig {
    /// 面向当前用户的默认配置（`%LOCALAPPDATA%\wtfs`；无 LOCALAPPDATA 时
    /// 退回临时目录兜底）。
    pub fn default_user() -> Self {
        let wtfs_root = config::wtfs_root_dir()
            .unwrap_or_else(|| std::env::temp_dir().join("wtfs"));
        Self {
            pipe_name: DEFAULT_HUB_PIPE_NAME.to_string(),
            wtfs_root,
            idle_timeout: Some(Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS)),
            cache_max_bytes: DEFAULT_HUB_CACHE_MAX_BYTES,
            dispatcher_threads: 4,
            log_level: "info".to_string(),
        }
    }

    /// Hub 日志文件（`logs/wtfsd-hub.log`）。
    pub fn log_file_path(&self) -> PathBuf {
        self.wtfs_root.join("logs").join("wtfsd-hub.log")
    }
}

pub struct MultiRepoHub {
    cfg: HubConfig,
    run_dir: PathBuf,
    mount_volumes: bool,
    cache: Arc<HydrationCache>,
    /// `repo_id → 仓库 daemon`（按请求懒加载）。
    daemons: DashMap<String, Arc<Daemon>>,
    /// 仓库 daemon 懒加载串行锁（防并发请求对同一仓库双挂载）。
    create_lock: Mutex<()>,
    control: Mutex<Option<PipeControl>>,
    pipe_join: Mutex<Option<std::thread::JoinHandle<()>>>,
    reaper: Mutex<Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>>,
    /// 停机条件变量（`request_stop`/`Stop` 请求立即唤醒等待循环）。
    idle: Arc<(Mutex<bool>, Condvar)>,
    stop: Arc<AtomicBool>,
    _lock: wtfs_core::FileLock,
}

impl MultiRepoHub {
    /// 启动 Hub：抢 `hub.lock` → 绑定 hub 管道（同步首绑 fail-fast）→ 启动
    /// 空闲巡检。仓库 daemon 按请求懒加载；`mount_volumes = false` 供无
    /// WinFSP 环境的测试（管道、路由与运行态登记照常工作）。
    pub fn start(cfg: HubConfig, mount_volumes: bool) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&cfg.wtfs_root)
            .map_err(|e| anyhow::anyhow!("create wtfs root {}: {e}", cfg.wtfs_root.display()))?;
        if let Err(e) = logging::init_file(&cfg.log_file_path(), &cfg.log_level) {
            // tracing 已初始化（同进程多 daemon、测试并行）：忽略，不影响服务。
            eprintln!("wtfsd: hub logging init: {e:#}");
        }
        let lock_path = cfg.wtfs_root.join("hub.lock");
        let lock = match wtfs_core::FileLock::try_acquire(&lock_path) {
            Ok(Some(lock)) => lock,
            Ok(None) => anyhow::bail!(
                "another wtfsd hub is already running ({})",
                lock_path.display()
            ),
            Err(e) => anyhow::bail!("acquire {}: {e}", lock_path.display()),
        };
        let run_dir = cfg.wtfs_root.join("run");
        let cache = Arc::new(HydrationCache::open_cache_dir(cfg.wtfs_root.join("cas-cache")));
        let pipe_name = cfg.pipe_name.clone();
        let hub = Arc::new(Self {
            run_dir,
            mount_volumes,
            cache,
            daemons: DashMap::new(),
            create_lock: Mutex::new(()),
            control: Mutex::new(None),
            pipe_join: Mutex::new(None),
            reaper: Mutex::new(None),
            idle: Arc::new((Mutex::new(false), Condvar::new())),
            stop: Arc::new(AtomicBool::new(false)),
            cfg,
            _lock: lock,
        });

        let hub_for_handler = hub.clone();
        let handler: EnvelopeHandler =
            Arc::new(move |envelope| hub_for_handler.handle_envelope(envelope));
        let (control, join) = PipeServer::spawn_envelope(pipe_name, handler)
            .map_err(|e| anyhow::anyhow!("bind hub pipe {}: {e}", hub.cfg.pipe_name))?;
        *hub.control.lock() = Some(control);
        *hub.pipe_join.lock() = Some(join);
        hub.spawn_reaper()?;
        tracing::info!(
            pipe = %hub.cfg.pipe_name,
            wtfs_root = %hub.cfg.wtfs_root.display(),
            mount_volumes,
            "wtfsd hub started"
        );
        Ok(hub)
    }

    /// 信封路由：无 `repo` 的 `Status`/`Stop` 是 Hub 级操作；其余请求（含
    /// 带 `repo` 的全部操作）路由到对应仓库的 daemon（按需懒加载）。
    pub fn handle_envelope(self: &Arc<Self>, envelope: &PipeEnvelope) -> serde_json::Value {
        match &envelope.request {
            PipeRequest::Status => match &envelope.repo {
                Some(repo) => self.with_repo_daemon(repo, |daemon| daemon.handle_envelope(envelope)),
                None => self.hub_status(),
            },
            PipeRequest::Stop => match &envelope.repo {
                Some(repo) => self.stop_repo(repo),
                None => {
                    self.request_stop();
                    pipe::ok_value(serde_json::json!({ "hub": true, "stopping": true }))
                }
            },
            _ => match &envelope.repo {
                Some(repo) => {
                    let daemon = match self.ensure_daemon(repo) {
                        Ok(daemon) => daemon,
                        Err(e) => return pipe::err_value(format!("{e:#}")),
                    };
                    daemon.handle_envelope(envelope)
                }
                None => pipe::err_value("missing repo parameter for this operation"),
            },
        }
    }

    fn with_repo_daemon(
        &self,
        repo: &str,
        f: impl FnOnce(&Arc<Daemon>) -> serde_json::Value,
    ) -> serde_json::Value {
        let id = config::repo_id(std::path::Path::new(repo));
        match self.daemons.get(&id) {
            Some(daemon) => f(daemon.value()),
            None => pipe::err_value(format!("repo not loaded in hub: {repo}")),
        }
    }

    /// 取（或懒加载）仓库 daemon。仓库布局完全由 Hub 的 `wtfs_root` 派生
    /// （store/log/run/cas-cache 全在根下），daemon 自身不设空闲退出——
    /// 空闲卸载由 Hub 巡检统一执行。
    fn ensure_daemon(self: &Arc<Self>, repo: &str) -> anyhow::Result<Arc<Daemon>> {
        let repo_root = config::to_absolute(PathBuf::from(repo));
        let id = config::repo_id(&repo_root);
        if let Some(daemon) = self.daemons.get(&id) {
            return Ok(daemon.clone());
        }
        // 串行化创建：并发请求命中同一仓库时只有一个挂载者（WinFSP 挂载点
        // 互斥），其余等待后复用。
        let _guard = self.create_lock.lock();
        if let Some(daemon) = self.daemons.get(&id) {
            return Ok(daemon.clone());
        }
        if !repo_root.is_dir() {
            anyhow::bail!("repo root not found: {}", repo_root.display());
        }
        let mut cfg = DaemonConfig::for_repo(repo_root);
        cfg.store_root = self.cfg.wtfs_root.join("repos").join(&id);
        cfg.log_dir = self.cfg.wtfs_root.join("logs");
        cfg.run_dir = self.cfg.wtfs_root.join("run");
        cfg.shared_cas_cache_root = Some(self.cfg.wtfs_root.join("cas-cache"));
        cfg.dispatcher_threads = self.cfg.dispatcher_threads;
        cfg.idle_timeout = None;
        let daemon =
            Daemon::start_with_shared_cache(cfg, self.mount_volumes, Some(self.cache.clone()))?;
        self.write_repo_record(&daemon, &id);
        self.daemons.insert(id, daemon.clone());
        tracing::info!(
            repo_root = %daemon.config().repo_root.display(),
            "hub loaded repo daemon"
        );
        Ok(daemon)
    }

    /// 同步维护 `run/<repo-id>.json`（hub 模式标记 + hub 管道名）。
    fn write_repo_record(&self, daemon: &Daemon, id: &str) {
        let cfg = daemon.config();
        let record = RunRecord {
            repo_id: id.to_string(),
            repo_root: cfg.repo_root.to_string_lossy().into_owned(),
            mount_point: cfg.mount_point.to_string_lossy().into_owned(),
            store_root: cfg.store_root.to_string_lossy().into_owned(),
            pipe_name: self.cfg.pipe_name.clone(),
            pid: std::process::id(),
            started_unix_ms: run_state::unix_ms_now(),
            mode: HUB_MODE.to_string(),
        };
        if let Err(e) = run_state::write_run_record(&self.run_dir, &record) {
            tracing::warn!(repo_id = %id, error = %e, "failed to write hub run record");
        }
    }

    /// Hub 级汇总：`{"ok":true,"hub":true,"repos":[StatusReport...]}`。
    fn hub_status(self: &Arc<Self>) -> serde_json::Value {
        let mut repos: Vec<serde_json::Value> = self
            .daemons
            .iter()
            .filter_map(|entry| serde_json::to_value(entry.value().status()).ok())
            .collect();
        repos.sort_by(|a, b| {
            a.get("repo_root")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .cmp(b.get("repo_root").and_then(|v| v.as_str()).unwrap_or(""))
        });
        pipe::ok_value(serde_json::json!({ "hub": true, "repos": repos }))
    }

    /// 单独卸载一个仓库（移除路由 + 卸载卷 + 清登记），其余仓库不受影响。
    fn stop_repo(self: &Arc<Self>, repo: &str) -> serde_json::Value {
        let id = config::repo_id(std::path::Path::new(repo));
        let Some((_, daemon)) = self.daemons.remove(&id) else {
            return pipe::err_value(format!("repo not loaded in hub: {repo}"));
        };
        daemon.request_stop();
        daemon.shutdown();
        run_state::remove_run_record(&self.run_dir, &id);
        tracing::info!(repo_id = %id, "hub unloaded repo daemon");
        pipe::ok_value(serde_json::json!({ "hub": true, "stopped": id }))
    }

    /// 阻塞服务直到停机请求（hub `Stop` 或 [`MultiRepoHub::request_stop`]）；
    /// 返回即已关停管道、巡检线程与全部仓库 daemon。
    pub fn serve_until_stopped(self: &Arc<Self>) -> anyhow::Result<()> {
        let (stopped, cond) = &*self.idle;
        let mut stopped = stopped.lock();
        while !*stopped {
            let _ = cond.wait_for(&mut stopped, REAP_STEP);
        }
        self.teardown();
        Ok(())
    }

    /// 外部（测试等）触发停机。
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(control) = &*self.control.lock() {
            control.stop();
        }
        let (stopped, cond) = &*self.idle;
        *stopped.lock() = true;
        cond.notify_all();
    }

    /// 收尾（幂等）：停巡检 → 停管道 → 逐个卸载仓库 daemon → 清全部登记。
    fn teardown(&self) {
        tracing::info!("hub stop requested; shutting down");
        self.stop_reaper();
        if let Some(control) = self.control.lock().take() {
            control.stop();
        }
        if let Some(join) = self.pipe_join.lock().take() {
            let _ = join.join();
        }
        let daemons: Vec<(String, Arc<Daemon>)> = self
            .daemons
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        for (_, daemon) in &daemons {
            daemon.request_stop();
        }
        self.daemons.clear();
        for (id, daemon) in daemons {
            daemon.shutdown();
            run_state::remove_run_record(&self.run_dir, &id);
        }
        tracing::info!("wtfsd hub stopped");
    }

    fn spawn_reaper(self: &Arc<Self>) -> anyhow::Result<()> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let this = self.clone();
        let join = std::thread::Builder::new()
            .name("wtfs-hub-reaper".to_string())
            .spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) && !this.stop.load(Ordering::Relaxed)
                {
                    this.reap_once();
                    let deadline = Instant::now() + REAP_INTERVAL;
                    while Instant::now() < deadline
                        && !thread_stop.load(Ordering::Relaxed)
                        && !this.stop.load(Ordering::Relaxed)
                    {
                        std::thread::sleep(REAP_STEP);
                    }
                }
            })
            .map_err(|e| anyhow::anyhow!("spawn hub reaper: {e}"))?;
        *self.reaper.lock() = Some((stop, join));
        Ok(())
    }

    fn stop_reaper(&self) {
        if let Some((stop, join)) = self.reaper.lock().take() {
            stop.store(true, Ordering::Relaxed);
            let _ = join.join();
        }
    }

    /// 一轮巡检：卸载超 `idle_timeout` 的空闲仓库（0 worktree + 0 打开句柄）
    /// 并对全局缓存做一次逐出（`CachePin` 保护在用 oid + 跨进程 `.gc.lock`）。
    fn reap_once(&self) {
        let idle_timeout = self.cfg.idle_timeout.filter(|d| !d.is_zero());
        if let Some(idle_timeout) = idle_timeout {
            let expired: Vec<String> = self
                .daemons
                .iter()
                .filter(|entry| {
                    let registry = entry.value().registry();
                    registry.names().is_empty()
                        && registry.open_handle_count() == 0
                        && registry.last_activity_elapsed() >= idle_timeout
                })
                .map(|entry| entry.key().clone())
                .collect();
            for id in expired {
                let Some((_, daemon)) = self.daemons.remove(&id) else {
                    continue;
                };
                tracing::info!(
                    repo_id = %id,
                    idle_secs = idle_timeout.as_secs(),
                    "unloading idle repo daemon"
                );
                daemon.request_stop();
                daemon.shutdown();
                run_state::remove_run_record(&self.run_dir, &id);
            }
        }
        if self.daemons.is_empty() {
            return;
        }
        match self.cache.gc(self.cfg.cache_max_bytes) {
            Ok(report) => {
                if report.removed_files > 0 {
                    tracing::info!(
                        files = report.removed_files,
                        bytes = report.removed_bytes,
                        "hub cache gc evicted entries"
                    );
                }
            }
            Err(e) => tracing::warn!(error = %e, "hub cache gc failed"),
        }
    }
}

impl Drop for MultiRepoHub {
    fn drop(&mut self) {
        // 正常路径 serve_until_stopped → teardown 已收尾；兜底再跑一遍
        //（teardown 幂等：基于 Option::take 与停机标志）。
        self.teardown();
    }
}

/// wtfsd hub 进程主路径：start + serve；返回即已完全停机卸载。
pub fn run_hub_foreground(cfg: HubConfig) -> anyhow::Result<()> {
    let hub = MultiRepoHub::start(cfg, true)?;
    let result = hub.serve_until_stopped();
    if let Err(e) = &result {
        tracing::error!(error = %e, "wtfsd hub exited with error");
    }
    result
}
