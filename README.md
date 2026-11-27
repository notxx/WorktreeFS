# WorktreeFS

为 Kimi Code Tower 的 git worktree 提供 COW 文件系统的 WinFSP 文件系统（仅 Windows）。
总体实施计划见 `specs/20261112-worktreefs-implementation-plan.md`，多项目并发
服务与加固计划见 `specs/20261127-multi-project-and-hardening-plan.md`。

## 双后端架构

同一个挂载点 `<repo>/.tower/worktrees`（主仓库保持原生）下支持两种 worktree 后端：

| 后端 | 实现 | 机制 | 定位 |
|---|---|---|---|
| CAS 后端 | `wtfs-cas` | 真实 worktree（`git worktree add --no-checkout`）位于 store 的 `cas-wt/<name>`（挂载点外）；视图按 HEAD manifest 呈现文件树，blob 从 Git 对象库按需 hydrate + 三态缓存（lower/upper/whiteout） | **主推**：零树复制，毫秒级 worktree 创建；status 不 hydrate，diff/commit 只 hydrate 触碰到的文件 |
| B1 模板 Overlay | `wtfs-core` | 模板快照（git tree + index）作 lower，per-worktree upper + whiteout markers，元数据 SQLite WAL | 兜底：显式模板路径（`wtfs mount --base` / `wtfs template`）仍可用 |

`wtfs worktree-add` 默认走 CAS 后端；探测到不兼容（如 `.gitattributes` 含
`filter=lfs` / `working-tree-encoding`，detect 报 `lfs-not-supported`）或 CAS
注册失败时回落 git / B1，正确性优先。

## Workspace 布局

| crate | 职责 |
|---|---|
| `wtfs-core` | 共享基础与 B1 存储：路径规范化 / `repo_id` / 卷序列号派生、受控 git 子进程（超时 + `GIT_*` 环境隔离）与跨进程文件锁、模板与 SQLite WAL overlay 元数据、dedupe 决策、stat、路径校验 |
| `wtfs-cas` | CAS 后端引擎：`git cat-file` 进程池、hydration 缓存（跨仓库共享、按 mtime 近似 LRU + 引用 pin、single-flight）、manifest / index seed、CAS 视图（三态 lower/upper/whiteout） |
| `wtfs-vfs` | WinFSP `FileSystemContext`：路径路由、B1/CAS 后端分发、句柄状态机、notify、absorbing 吸收窗口 |
| `wtfs-daemon` | 挂载生命周期、named pipe IPC（Per-Repo 管道 + 可选 Hub 多路复用）、运行态登记（`run/*.json`）、index 监听、gc |
| `wtfs-cli` | `wtfs` 命令行：`detect` / `worktree-add` / `worktree-remove` / `worktree-status` / `mount` / `unmount` / `status` / `gc` / `template` |
| `wtfs-git-shim` | `git.exe` 兼容兜底：设 `WTFS_REAL_GIT` 时透明转发给真实 git；否则提示已改走 `wtfs worktree-add/remove` 并退出 2 |

## 多项目并发服务

同一台机器可同时服务多个仓库（5～20+），默认 **Per-Repo 隔离守护进程**：

- `repo_id`：由规范化仓库根 blake3 前 16 hex 派生（`DaemonConfig::for_repo`），
  决定存储根、管道名、日志与卷序列号；存储与运行态目录布局：

  ```
  %LOCALAPPDATA%\wtfs\
  ├─ cas-cache\                     # 跨仓库共享 Git blob 缓存（全局 LRU + 引用 pin）
  ├─ hub.lock                       # Hub 模式单实例文件锁
  ├─ logs\
  │  ├─ wtfsd-<repo-id>.log         # Per-Repo 守护进程日志（>10MiB 启动轮转 .log.1）
  │  └─ wtfsd-hub.log               # Hub 模式守护进程日志
  ├─ run\
  │  ├─ <repo-id>.json              # 活跃仓库运行态（repo/mount/pipe/pid/mode）
  │  └─ hub.json                    # Hub 进程运行态登记
  └─ repos\
     └─ <repo-id>\                  # 单仓库私有存储根（自定义 --store-root 时缓存退回其内）
        ├─ daemon.lock              # Per-Repo 守护进程单实例锁
        ├─ cli-mount.lock           # CLI 冷启动单飞锁（防并发 worktree-add 惊群）
        ├─ template-build.lock      # 跨进程模板构建锁
        ├─ meta.db / templates\ / worktrees\   # B1 元数据与 upper
        ├─ cas-wt\<name>\           # CAS 真实 linked worktree（挂载点外）
        └─ cas-meta\<name_lower>\   # CAS whiteout markers.log
  ```

- **管道与日志隔离**：每仓库守护进程监听 `\\.\pipe\wtfs-<repo-id>`、写
  `logs/wtfsd-<repo-id>.log`，互不串台；CLI 按 `--repo` 自动派生管道名，
  已应用的 Kimi Code 补丁无需改动任何参数即可多项目并发。
- **冷启动单飞**：`wtfs worktree-add` 持 `cli-mount.lock` 执行
  “二次探活 → 拉起 wtfsd → 校验 mounted 且同仓库”；守护进程先同步绑定
  管道首实例再挂载卷，端口被占立即报错，杜绝“挂载成功但管道失联”的僵尸态。
- **缓存共享**：CAS blob 缓存统一落 `%LOCALAPPDATA%\wtfs\cas-cache`，跨仓库
  去重复用；GC 经 `.gc.lock` 跨进程互斥。
- **空闲自动退出**：0 worktree 且 0 打开句柄超过 `idle_timeout`（默认 600s）
  自动卸载并退出进程。
- **全局巡检**：`wtfs status`（不带 `--repo`）扫描 `run/*.json` 汇总所有活跃
  守护进程；`wtfs unmount --all` / `wtfs gc --all` 逐仓库执行。

可选 **Hub 模式**（单进程多仓库）：`wtfsd --hub`（或 `WTFS_DAEMON_MODE=hub`），
单进程监听 `\\.\pipe\wtfs-hub` 多路复用，按需挂载/空闲卸载各仓库卷，进程内
共享 `HydrationCache` 与统一预算；适合大量小仓库集中托管，代价是单进程故障域。

## CLI

全局参数：`--repo`（多数命令可省略，从当前目录向上解析主仓库根）、
`--store-root`、`--pipe`、`--json`、`--hub`。

```bash
wtfs detect [--repo <path>] [--json]          # 只读探测，Kimi Code backend 入口
wtfs worktree-add --repo <repo> --name <wt-N> --base <commit> [--branch <b>] [--create-branch]
wtfs worktree-remove --repo <repo> --name <wt-N>
wtfs worktree-status --repo <repo> --name <wt-N>   # worktree 是否已注册（供 realpath 校验）
wtfs mount --repo <repo> [--base <ref>]       # 挂载并在需要时拉起 wtfsd（--base 走 B1 模板）
wtfs unmount [--all]                          # 停 daemon 并卸载；--all 覆盖所有活跃仓库
wtfs status [--all]                           # 单仓详情 / 全局汇总（扫 run/*.json）
wtfs gc [--all] [--dry-run]                   # 清理 dead 目录 / 孤儿 upper / 旧模板 / 缓存
wtfs template create|update --repo <repo> --base <ref>   # B1 模板管理
```

## 与 Kimi Code 集成

`KIMI_WORKTREE_BACKEND=auto|wtfs|git`（默认 auto）：backend 先
`wtfs detect --json` 探测，`supported=true` 时改走 `wtfs worktree-add/remove`，
失败回落 git。补丁应用 / 校验 / 恢复见 `kimi-code-patches/README.md`，
探测协议见 `docs/20261119-worktree-backend-detect.md`。

## 构建 / 测试

- Windows + Rust stable（`rust-toolchain.toml` 固定 stable 通道）。
- `wtfs-vfs` 链接 WinFSP：`winfsp-sys` 默认用内置导入库编译，运行时需要系统安装 WinFSP（`winfsp.dll`）。
- `winfsp-sys` 构建期用 bindgen 生成 FFI 绑定，**需要 libclang**（`LIBCLANG_PATH` 指向 LLVM 的 `bin` 目录）。

本机 LLVM（portable，无管理员权限安装）：

- 位置：`%LOCALAPPDATA%\wtfs\tools\llvm-23.1.5`（来源：llvm-project 23.1.5 官方 win64 发行包）
- 构建 / 检查时设置环境变量：
  `set LIBCLANG_PATH=%LOCALAPPDATA%\wtfs\tools\llvm-23.1.5\bin`
- gix-index 需显式选定哈希算法：workspace 已为 `gix-index` 开启 `sha1` feature
  （gix-hash 0.28 `default = []`，不选算法会编译失败）。

```powershell
cargo check --workspace
cargo test --workspace
cargo build --release            # wtfs.exe 与 wtfsd.exe 同目录产出
cargo run -p wtfs-cli -- --version
```

`Cargo.lock` 入库（workspace 含二进制目标）；`target/`、`*.db`、`*.db-wal`、`*.db-shm`、`.tower/` 不入库。

## 文档索引

- `specs/20261112-worktreefs-implementation-plan.md`：总体实施计划。
- `specs/20261127-multi-project-and-hardening-plan.md`：多项目并发与加固计划（接口契约）。
- `docs/`：各里程碑实现报告（CAS hydration、CAS 挂载、backend 探测、基准对比）。
- `kimi-code-patches/README.md`：Kimi Code bundle 补丁的应用 / 校验 / 恢复。
