# WorktreeFS 问题修复与多项目并发服务实施计划

- 日期：2026-11-27
- 状态：Active
- 范围：全工作区稳定性加固（`wtfs-core` / `wtfs-cas` / `wtfs-vfs` / `wtfs-daemon` / `wtfs-cli` / `wtfs-git-shim`）+ 多项目并发服务架构（P0 隔离打通 + P1 资源收敛与空闲休眠 + P2 单进程多仓库 Hub）
- 目标仓库：`WorktreeFS`

---

## 1. 背景与目标

WorktreeFS 现已演进至 B1（模板 + SQLite Overlay）与 C（Git 对象库 CAS + 三态索引 + 按需 Hydration）双后端架构，并通过 `wtfs` CLI 对接 Kimi Code Tower。但当前代码库存在两类核心短板：

1. **多项目并发服务能力为零且存在串台风险**：存储目录与挂载点虽已按仓库路径派生，但控制管道硬编码为全局单例 `\\.\pipe\wtfs`、启动顺序先挂载后绑管道、绑定失败无限重试，导致第二个项目拉起守护进程即沦为“僵尸挂载”；同时 CLI 多个子命令与 IPC 协议缺少目标仓库校验，存在跨仓库误卸载、误 GC 与错误路由风险。
2. **单项目正确性与稳定性隐患**：CAS 冷启动误建 B1 模板树、upper-only 文件仅大小写改名丢失数据、opaque 重建目录祖先 whiteout 遮蔽新建文件、暂存句柄 `flush` 后续写丢数据、持句柄 `rename` 路径未同步、mmap 写漏更 `mtime`、标记日志 `.expect()` panic、子进程无超时且继承外部 `GIT_*` 环境变量、`CatFile` 与 `HydrationCache` 无池化与在线 LRU 逐出、`worktree-remove` 吞错虚报成功等。

### 1.1 实施目标

1. **完整修复单项目高/中危正确性与资源管理问题**，保持现有 200+ 单元与集成测试兼容并通过。
2. **原生支持同机多项目（5～20+ 仓库）同时服务**：
   - **默认模式（Per-Repo 隔离守护进程，P0 + P1）**：按规范化仓库根派生唯一 `repo_id`、命名管道 `\\.\pipe\wtfs-<repo_id>`、日志文件 `wtfsd-<repo_id>.log`、卷序列号 `volume_serial`，配合跨进程冷启动文件锁、全命令仓库归属校验、跨项目共享磁盘 CAS 缓存（`%LOCALAPPDATA%\wtfs\cas-cache`）、空闲自动休眠与全局 `run/<repo_id>.json` 运行态发现，在不修改已应用 Kimi Code 2.5.0 补丁调用参数的前提下无缝支持多项目并发。
   - **聚合模式（User-Level Multi-Repo Hub，P2）**：提供单进程多仓库托管服务 `MultiRepoHub`（`wtfsd --hub` / `WTFS_DAEMON_MODE=hub`），通过 `\\.\pipe\wtfs-hub` 多路复用请求，进程内按需挂载/空闲卸载各仓库 `MountedVolume`，共享全局 `HydrationCache` 与统一配额。
3. **同步工程文档与废弃占位防护**：更新 `README.md`、`docs/20261119-worktree-backend-detect.md`、`kimi-code-patches/README.md`，并为 `wtfs-git-shim` 增加安全转发/诊断保护。

---

## 2. 总体架构设计

### 2.1 存储与运行态目录布局

```
%LOCALAPPDATA%\wtfs\
├─ cas-cache\                     # 跨仓库共享 Git blob 缓存（内容寻址 <oid[..2]>/<oid>，全局 LRU + 引用 Pin）
├─ hub.lock                       # Hub 模式单实例文件锁
├─ logs\
│  ├─ wtfsd-<repo-id>.log         # Per-Repo 守护进程日志（>10MiB 启动轮转 .log.1）
│  └─ wtfsd-hub.log               # Hub 模式守护进程日志
├─ run\
│  ├─ <repo-id>.json              # 活跃仓库运行态登记（repo_root / mount_point / pipe_name / pid / mode）
│  └─ hub.json                    # Hub 进程运行态登记
└─ repos\
   └─ <repo-id>\                  # 单仓库私有存储根（自定义 --store-root 时缓存退回 <store_root>/cas-cache）
      ├─ daemon.lock              # Per-Repo 守护进程单实例锁
      ├─ cli-mount.lock           # CLI 冷启动单飞锁（防并发 worktree-add 惊群）
      ├─ template-build.lock      # 跨进程模板构建锁
      ├─ meta.db                  # B1 SQLite WAL 元数据库
      ├─ templates\               # B1 模板快照（仅显式 B1 路径构建）
      ├─ worktrees\               # B1 upper 与 markers
      ├─ cas-wt\<name>\           # CAS 真实 linked worktree（挂载点外）
      └─ cas-meta\<name_lower>\   # CAS whiteout markers.log
```

### 2.2 两种服务模式协同关系

| 维度 | Per-Repo 模式（默认，P0 + P1） | Hub 模式（`wtfsd --hub` / `WTFS_DAEMON_MODE=hub`，P2） |
|---|---|---|
| 进程与管道 | 每活跃仓库 1 个 `wtfsd`，监听 `\\.\pipe\wtfs-<repo-id>` | 全用户 1 个 `wtfsd --hub`，监听 `\\.\pipe\wtfs-hub` |
| 挂载模型 | `<repo>/.tower/worktrees` 独立 `MountedVolume`（默认 4 线程） | 同左，由 `DashMap<RepoId, Arc<Daemon>>` 按需挂载 |
| 故障隔离 | 强隔离：单仓库崩溃/阻塞不影响其他仓库 | 进程内 `catch_unwind` + 子进程超时护栏 |
| 缓存共享 | 共享磁盘 `%LOCALAPPDATA%\wtfs\cas-cache`（跨进程锁保护 GC） | 共享同一内存 `Arc<HydrationCache>` 实例与全局预算 |
| 空闲回收 | 0 worktree 且 0 打开句柄超 `idle_timeout` 自动卸载并退出进程 | 超 `idle_timeout` 自动卸载该仓库 `MountedVolume`，进程按需保留 |
| 全局巡检 | `wtfs status` 扫描 `run/*.json` 探活汇总；`unmount --all` 逐个停机 | 同一 `run/*.json` 登记兼容，`Status` / `Stop` 按 `repo` 路由或全局聚合 |

---

## 3. 跨 Crate 接口与协议契约

所有内部与公开接口遵循向后兼容扩展原则，确保既有测试与外部调用不断裂。

### 3.1 `wtfs-core` 新增与调整契约

- **权威路径规范化与卷序列号**（`crates/wtfs-core/src/lib.rs`）：
  - `pub fn normalize_root_path(p: &Path) -> String`：若路径在磁盘存在则先尝试 `std::fs::canonicalize` 并剥离 `\\?\UNC\`（转为 `//`）或 `\\?\` 前缀；随后统一 `\` 为 `/`、去除非盘符根尾随 `/`、执行 ASCII 小写折叠（`to_ascii_lowercase()`），保证 `C:\Repo`、`c:\repo\`、符号链接指向同一目录时得到一致结果。
  - `pub fn volume_serial_for_id(repo_id: &str) -> u32`：对 `repo_id` 计算 BLAKE3 取前 4 字节大端 `u32`（若为 `0` 回退 `DEFAULT_VOLUME_SERIAL`）。
- **受控 Git 子进程与跨进程文件锁**（`crates/wtfs-core/src/process.rs`，并在 `lib.rs` 重导出）：
  - `pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(60);`
  - `pub fn git_command() -> Command`：基于 `hidden_command("git")` 清理继承自父进程的 `GIT_DIR`、`GIT_WORK_TREE`、`GIT_INDEX_FILE`、`GIT_OBJECT_DIRECTORY`、`GIT_ALTERNATE_OBJECT_DIRECTORIES`、`GIT_COMMON_DIR`、`GIT_PREFIX`，并注入 `GIT_TERMINAL_PROMPT=0` 与 `GCM_INTERACTIVE=never`。
  - `pub fn run_command_with_timeout(cmd: &mut Command, timeout: Duration) -> std::io::Result<std::process::Output>`：后台线程并发排空 `stdout`/`stderr` 防管道死锁，超时后 `kill()` + `wait()` 并返回 `ErrorKind::TimedOut`。
  - `pub struct FileLock`：基于 Win32 `LockFileEx` / `UnlockFileEx` 实现跨进程排他锁，提供 `try_acquire(path: &Path) -> std::io::Result<Option<Self>>` 与 `acquire_timeout(path: &Path, timeout: Duration) -> std::io::Result<Self>`。
- **SQLite、模板与 Overlay 修复**：
  - `Db::migrate`：`SCHEMA_V1` 全部 DDL 补 `IF NOT EXISTS` 并与 `PRAGMA user_version = 1` 包入同一 `BEGIN IMMEDIATE` 事务；v1→v4 迁移跳过空 `upper_path`。
  - `SqliteTemplateStore`：使用 `template-build.lock` 跨进程互斥；移除全局 `git worktree prune`，改为建前精确清理目标路径、建后仅删除模板对应的 `<common_git_dir>/worktrees/<entry>` 管理项，杜绝误删用户离线盘 worktree 并支持崩溃自愈。
  - `MarkerStore`：移除 `.expect("markers.log must open")`，改为 `Result` 错误传播。
  - `Overlay`：`copy_up` 与 `rename` Lower 拷贝改为同目录临时文件 + `sync_all` + 原子 `rename`；dedupe 回落先撤 whiteout 再删 upper；`upper_neg` 改为有界 `LruCache`（容量 65,536）；`list_stat` 忽略并发删除导致的单条目 `NotFound`；`finish_staged` 将 spill `sync_all` 移出元数据锁。

### 3.2 `wtfs-cas` 新增与调整契约

- **`CatFile` 进程池与流式写出**（`crates/wtfs-cas/src/cat_file.rs`）：
  - 保留 `CatFile::new(repo)`（默认最多 2 个惰性 worker），新增 `CatFile::with_pool_size(repo, max_workers)` 与 `CatFile::shutdown_idle(&self)`。
  - 为内部 `Pipe` 实现 `Drop`（自动 `kill()` + `wait()`），确保协议错误重置时不遗留孤儿 `git cat-file` 子进程；使用 `wtfs_core::git_command()` 启动。
  - 新增 `pub fn write_blob_to(&self, oid: &str, out: &mut impl std::io::Write) -> Result<u64>`，按 64 KiB 分块流式拷贝，避免大对象双倍内存峰值。
- **`HydrationCache` 真 LRU、引用 Pin、单飞去重与共享目录**（`crates/wtfs-cas/src/cache.rs`）：
  - 保留 `HydrationCache::open(store_root)`（`<store_root>/cas-cache`），新增 `HydrationCache::open_cache_dir(cache_root)` 直接指定缓存根目录。
  - OID 统一小写校验规范化；`hydrate_inner` 改用 `cat.write_blob_to` 流式写盘，并在进程内按 OID 做 single-flight 并发合并；Windows `rename` 若遇目标已由他进程建好且大小匹配则按成功处理。
  - 新增 `pub struct CachePin` 与 `pub fn ensure_pinned(&self, cat: &CatFile, oid: &str, expected_size: u64) -> Result<(PathBuf, CachePin)>`（重导出至 `wtfs_cas::CachePin`）；缓存命中时按节流策略（如距离上次 mtime > 60s）刷新文件修改时间，使按 `mtime` 逐出成为真正的跨进程近似 LRU。
  - `HydrationCache::gc`：通过 `.gc.lock` 跨进程非阻塞互斥；跳过当前进程处于 `CachePin` 中的 OID；保留对已关闭 `.tmp-*` 残留的清扫（Windows 未带 `FILE_SHARE_DELETE` 的活跃写句柄天然免疫 `remove_file`）。
- **`Manifest`、LFS/Gitlink 与 `CasView` 修复**：
  - `Manifest` 构建小写路径索引，使 `canonical_path(&self, path: &str) -> Option<String>` 及新增 `canonical_dir(&self, path: &str) -> Option<String>` 均为 O(1)；新增 `Manifest::has_unsupported_attributes(repo: &Path, commit: &str) -> Option<String>` 检测 `.gitattributes` 中的 `filter=lfs` 或 `working-tree-encoding`。
  - `index_seed::clear_skip_worktree` 跳过 `MODE_GITLINK`（`0o160000`），保持 submodule 条目的 `skip-worktree` 位，解决含子模块仓库挂载后 `git status` 报 typechange 的问题；写 index 改为临时文件原子替换并带 `index.lock` 短暂重试。
  - `MarkerLog` 移除 `.expect()` 改为 `Result` 返回。
  - `CasView`：修复 upper-only 文件仅大小写 `rename` 误删源文件问题（改为经临时文件名两步改名）；修复 opaque 重建目录内新建 upper 文件被祖先 whiteout 遮蔽问题（upper 物理文件存在性优先于祖先目录墓碑）；统一 `remove`/写路径的大小写归一与目录/文件互转遮蔽判定。

### 3.3 `wtfs-vfs` 新增与调整契约

- **`VfsConfig` 与 `VfsRegistry`**（`crates/wtfs-vfs/src/registry.rs`）：
  - `VfsConfig` 新增 `pub dispatcher_threads: u32`（默认 `4`）。
  - `VfsRegistry` 新增打开句柄计数与活跃时间戳：
    - `pub fn open_handle_count(&self) -> usize`
    - `pub fn last_activity_elapsed(&self) -> Duration`
    - `pub fn touch_activity(&self)`
- **`CasBackend` 并发与看门狗**（`crates/wtfs-vfs/src/backend.rs`）：
  - 将 `Mutex<CasView>` 升级为 `parking_lot::RwLock<CasView>`，并在读路径释放读锁后再调用 `HydrationCache::ensure`（或 `ensure_pinned`），彻底解除大文件首次读取对同 worktree `stat`/`readdir` 的阻塞；支持大小写不敏感路径解析。
  - 为 `absorbing` 增加时间戳与 `pub fn expire_absorbing_if_older_than(&self, max_duration: Duration) -> bool`（默认超过 300s 自动失效），防止 CLI 异常退出导致视图永久卡在 initializing。
- **`WtfsContext` 与 `mount_directory`**（`crates/wtfs-vfs/src/context.rs`、`mount.rs`、`notify.rs`）：
  - 句柄内部锁统一换用 `parking_lot::Mutex`（消除毒锁丢数据）；记录 `flushed_once` 状态使暂存句柄在 `flush` 后续写平滑切入 `InPlace` 追加/覆写而不丢失前段内容；`finalize_staged` 终裁失败时保留/兜底落盘 spill 内容；`rename_inner` 成功后同步更新句柄 `rel`；`cleanup` 响应 `FspCleanupSetLastwriteTime` 更新 upper 文件 `mtime`；`set_file_size` 超 `STAGE_SPILL_BYTES` 时自动转磁盘 spill 防 OOM；挂载根 `stat` 使用配置的 `volume_serial`。
  - `mount_directory` 识别崩溃遗留的失效重解析点（dead junction）并清理重建；`NOTIFY_INTERVAL_MS` 降至 `100ms` 并在 `NotifyHub` 对相邻重复事件去重。

### 3.4 `wtfs-daemon` 与 IPC 协议契约

- **配置与路径派生**（`crates/wtfs-daemon/src/config.rs`）：
  - 保留 `DEFAULT_PIPE_NAME = r"\\.\pipe\wtfs"`，新增 `DEFAULT_HUB_PIPE_NAME = r"\\.\pipe\wtfs-hub"`、`DEFAULT_IDLE_TIMEOUT_SECS = 600`、`pipe_name_for_repo(repo_root: &Path) -> String`、`wtfs_root_dir() -> Option<PathBuf>`。
  - `DaemonConfig::for_repo` 默认派生 `pipe_name = \\.\pipe\wtfs-<repo_id>`、`volume_serial = wtfs_core::volume_serial_for_id(&id)`、`dispatcher_threads = 4`、`idle_timeout = None`（`wtfsd` 二进制默认设为 600s）；提供 `cfg.effective_cas_cache_root(&self) -> PathBuf`（默认布局下返回 `%LOCALAPPDATA%\wtfs\cas-cache` 跨项目共享，自定义 `store_root` 下返回 `<store_root>/cas-cache` 保证测试隔离）与 `cfg.log_file_path(&self) -> PathBuf`（`logs/wtfsd-<repo_id>.log`）。
- **向后兼容的 IPC 信封协议**（`crates/wtfs-daemon/src/pipe.rs`）：
  - 保持 `PipeRequest` 全部现有变体签名不变；新增线协议信封 `PipeEnvelope { #[serde(default)] pub repo: Option<String>, #[serde(flatten)] pub request: PipeRequest }` 及 `pipe::call_for_repo(name, repo_root, request, timeout)`。
  - `PipeServer::spawn` 在主调线程**同步创建首个命名管道实例**（带 `FILE_FLAG_FIRST_PIPE_INSTANCE`），已被占用或名称非法时立即返回 `Err`，彻底消灭“挂载成功但管道死循环失联”的僵尸态；`serve_connection` 增加 `catch_unwind` 防护；客户端 `call` / `call_for_repo` 基于 `PeekNamedPipe` / 限时读取实现完整连接+响应总超时。
- **守护进程、运行态登记与 Hub**：
  - `Daemon`：缓存 `common_git_dir`（消除 `status` 每次 fork `git`）；全实例共享单一 `Arc<CasShared>` 与 `LruCache<String, Arc<Manifest>>`；校验 `RegisterCas` 的 `real_worktree` 位于本仓库 `store_root`；`run_foreground` 先抢 `daemon.lock` 并绑定管道成功后再挂载卷；支持 `idle_timeout` 空闲自动停机；写入与清理 `run/<repo_id>.json`（`crates/wtfs-daemon/src/run_state.rs`）。
  - `IndexWatcher`：仅对指向 `<repo>/.tower/worktrees/` 下的 worktree 触发 B1 `auto_register`；对已注册 CAS 视图监听 index/HEAD 变化自动调用 `cas.refresh_head()` 并执行 `absorbing` 超时巡检；B1 移除时同步清理旧 upper。
  - `gc`：在线模式下识别存活 CAS 视图与 `Initializing` 态 B1 视图；修复 `orphan_uppers` 与 `old_templates` 的 `apply` 期 TOCTOU；支持在线安全执行 `HydrationCache::gc` 及清理残留 `.wtfs-tmp*` 与失效 `cas-wt` 目录，新增 `gc::apply_with_cache`。
  - `MultiRepoHub`（`crates/wtfs-daemon/src/hub.rs`）：支持 `wtfsd --hub`，单管道多路复用管理多个 `Arc<Daemon>`，后台巡检空闲卸载与全局缓存逐出。

### 3.5 `wtfs-cli` 行为契约

- 未显式传 `--pipe` 时：默认使用 `DaemonConfig::for_repo` 派生的 `\\.\pipe\wtfs-<repo_id>`（当 `WTFS_DAEMON_MODE=hub` 或传 `--hub` 时使用 `\\.\pipe\wtfs-hub`）；支持从当前工作目录自动向上解析主仓库根（使 `wtfs status` / `wtfs unmount` / `wtfs gc` 在仓库内无需手敲 `--repo`）。
- 冷启动保护：`cmd_mount` 持 `<store_root>/cli-mount.lock` 执行“二次探活 → 拉起 `wtfsd` → 校验 `mounted && same_repo`”，且 `cmd_worktree_add` 调用挂载时传 `base = None`（不再误建 B1 模板）并在 `--json` 模式下静默非 JSON 输出。
- 全命令使用 `pipe::call_for_repo` 校验仓库归属；`wtfs worktree-remove` 补齐 `name` 校验、重试删除并在真实目录仍残留时如实报错；`wtfs unmount` 等待挂载点重解析点消失后再返回，并支持 `--all`；`wtfs status` 在无 `--repo` 时汇总所有活跃守护进程；`wtfs gc` 支持 `--all`；`wtfs detect --json` 新增 `repo_id`、`pipe_name` 及 LFS 不兼容原因 `lfs-not-supported`。

---

## 4. 模块拆分与并行实施分工

为保证并行编码零文件冲突，按文件所有权划分为 9 个正交工作包：

1. **包 1（`wtfs-core` 基础与存储）**：`lib.rs`、`process.rs`、`gitx.rs`、`db.rs`、`template_store.rs`、`tower_state.rs`、`profiling.rs`、`Cargo.toml`
2. **包 2（`wtfs-core` Overlay 与 Marker）**：`overlay.rs`、`overlay_markers.rs`、`overlay_store.rs`、`dedupe.rs`
3. **包 3（`wtfs-cas` 引擎、池与缓存）**：`Cargo.toml`、`lib.rs`、`gitx.rs`、`cat_file.rs`、`cache.rs`、`manifest.rs`、`index_seed.rs`
4. **包 4（`wtfs-cas` 视图与测试）**：`view.rs`、`markers.rs`、`tests/cas_view.rs`、`tests/cas_view_write.rs`
5. **包 5（`wtfs-vfs` 上下文、后端与挂载）**：`lib.rs`、`context.rs`、`backend.rs`、`registry.rs`、`mount.rs`、`notify.rs`、`win.rs`、`tests.rs`
6. **包 6（`wtfs-daemon` Watcher、Config 注入与 GC）**：`worktree_config.rs`、`watcher.rs`、`gc.rs`
7. **包 7（`wtfs-daemon` 多项目主控、管道、运行态与 Hub）**：`Cargo.toml`、`lib.rs`、`config.rs`、`logging.rs`、`pipe.rs`、`daemon.rs`、`run_state.rs`、`hub.rs`、`bin/wtfsd.rs`、`tests/daemon_integration.rs`
8. **包 8（`wtfs-cli` 多项目路由、锁与集成测试）**：`src/lib.rs`、`tests/mount_stdio.rs`、`tests/multi_project.rs`
9. **包 9（`wtfs-git-shim` 与文档同步）**：`crates/wtfs-git-shim/src/main.rs`、`README.md`、`docs/20261119-worktree-backend-detect.md`、`kimi-code-patches/README.md`

---

## 5. 验收与验证方案

1. **静态与编译检查**：`cargo check --workspace --all-targets` 零错误、零新增告警。
2. **全量单测与集成测试**：`cargo test --workspace` 全部通过（覆盖原有 204 项测试 + 新增的 case-only rename、opaque 目录写入、MarkerLog 压实、flush 后续写、持句柄 rename、GC 在线 CAS/TOCTOU、管道同步首绑与读超时、多项目并发服务与 Hub 模式测试）。
3. **真机 WinFSP 多项目端到端验证**：构建二进制后，在同一台机器上同时创建两个独立 Git 仓库（带 `.tower`），并发执行 `wtfs detect`、`wtfs worktree-add`、`wtfs status`（单仓与全局汇总）、读写校验、`wtfs gc`、`wtfs worktree-remove`、`wtfs unmount --all`，确认两个项目挂载互不干扰、共享缓存正常、卸载后目录恢复干净且无残留后台进程。
