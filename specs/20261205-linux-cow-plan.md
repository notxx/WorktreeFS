# WorktreeFS Linux 实施计划（原生 CoW 直通方案）

- 日期：2026-12-05
- 状态：Draft
- 范围：无守护进程、无 FUSE 挂载的 Linux 原生 CoW（`FICLONE` reflink）worktree 加速工具与 Kimi Code 集成
- 目标仓库：`WorktreeFS`（孤儿分支 `linux`）
- 事实依据：`docs/20261205-linux-cow-facts.md`

---

## 1. Context（背景与路线决策）

Kimi Code Tower 模式为每个并发 worker 在 `<repo>/.tower/worktrees/wt-<n>` 下创建独立 Git worktree。原生 `git worktree add` 即使在 XFS（`reflink=1`）/ Btrfs 上也会解压 Git 对象写出全新数据块，造成重复磁盘占用、构建缓存丢失以及历史 dead 目录堆积。

基于 `docs/20261205-linux-cow-facts.md` 的实测结论，Linux 分支**放弃移植 Windows `master` 的用户态虚拟文件系统（FUSE + 常驻 `wtfsd` + CAS 按需物化）**，改为**直接吃内核 CoW（`ioctl(FICLONE)`）红利的纯命令式方案**：

1. **源码零数据块复制 + 100% 原生 I/O**：通过同分区干净基线模板 + `FICLONE` 克隆 + 直接合成 `DIRC` v2 index，未修改文件共享物理 extent，克隆后即为普通 XFS/Btrfs 目录，`rg` 搜索、编译、`mmap`、`realpath`、Git LFS 与 submodule 全部零损耗原生运行，彻底消除 FUSE 上下文切换与守护进程崩溃导致的 `ENOTCONN` 死挂载风险。
2. **打通构建产物 CoW 预热**：新 worktree 直接落在宿主 CoW 文件系统上（无跨挂载点 `EXDEV` 障碍），顺手对 `target/`、`node_modules/`、`.venv/` 等重型未跟踪产物执行 `reflink` 克隆，把分钟级重编译压缩为亚秒级元数据操作。
3. **对外协议与 `master` 保持同构**：保留 `wtfs detect / worktree-add / worktree-remove / worktree-status / gc / status` CLI 接口与 JSON 输出契约，使 Kimi Code 补丁（`KIMI_WORKTREE_BACKEND=auto|wtfs|git`）跨平台无缝复用；在 ext4 等不支持 `FICLONE` 的环境由 `wtfs detect` 返回 `supported: false`，自动无感回退原生 `git worktree`。

---

## 2. Approach（总体架构）

采用 **Daemonless 单二进制 CLI（`wtfs`）+ 可选薄包装（`wtfs-git-shim`）** 架构，无后台常驻进程、无挂载点、无数据库依赖。

```
Kimi Code (dist/main.mjs 补丁 或 PATH git-shim)
        │
        │  wtfs detect / worktree-add / worktree-remove / worktree-status
        ▼
┌──────────────────────────────────────────────────────────────────┐
│ wtfs (单次运行即退出的无状态 CLI，通过 flock 协调并发)           │
│  1. Capability Probe : 同分区 4KiB 探针实测 ioctl(FICLONE)       │
│  2. Template Pool    : 按 commit 缓存干净树 + 增量 CoW 演进模板  │
│  3. Reflink Cloner   : 目录并发创建 + FICLONE + 保留历史 mtime   │
│  4. DIRC v2 Builder  : 单遍 fstat + 模板清单原子直写 Git index   │
│  5. Artifact Warmup  : best-effort reflink target/ node_modules/ │
│  6. GC               : 清理 Tower dead 目录与过期未引用模板      │
└──────────────────────────────────────────────────────────────────┘
```

### 2.1 同分区存储布局（根除跨盘 `EXDEV`）

`FICLONE` 要求源与目标位于同一文件系统挂载点（相同 `st_dev`）。若把模板固定放在 `~/.local/share/wtfs`，当仓库位于独立数据盘（如 `/data`、`/mnt/nvme1`）时会因 `EXDEV` 全部失效。因此**存储根跟随仓库就近落盘**：

- **首选默认路径**：`<git_common_dir>/wtfs/`（常规仓库即 `<repo>/.git/wtfs/`）——天然与仓库同盘，且位于 `.git/` 内部，不污染主仓工作区与 `git status`，删仓即随仓销毁。
- **分离 `.git` 兜底**：若用户使用 `--separate-git-dir` 导致 `<git_common_dir>` 与 `<repo>/.tower` 的 `st_dev` 不同，自动改落 `<repo>/.tower/.wtfs/`，确保与 `<repo>/.tower/worktrees/` 100% 同分区。

目录结构：

```
<store_root>/                         # 默认 <repo>/.git/wtfs/
├─ locks/
│  ├─ template-<commit>.lock          # 单 commit 模板构建排他锁（flock）
│  └─ gc.lock                         # GC 排他锁（flock）
├─ probe/                             # detect 阶段 FICLONE 实测探针目录
└─ templates/
   ├─ latest                          # 文本文件：最近一次成功构建的 commit sha（供增量建新模板）
   └─ <commit_sha>/
      ├─ tree/                        # 干净检出树（所有文件锚定固定历史 mtime）
      ├─ manifest.bin                 # 预解析的 ls-tree 清单（path, mode, sha1/sha256）
      └─ READY                        # 原子就绪标记（存在且内容校验通过才视为可用）
```

---

## 3. Key Changes（分模块核心设计）

### 3.1 Workspace 结构与依赖控制

不再拆分 6 个重型 crate，精简为 2 个二进制包（共享 `wtfs` 库层）：

- `crates/wtfs`（库 + `wtfs` CLI 二进制）：核心探测、模板池、`FICLONE` 克隆器、`DIRC` v2 合成器、产物预热、GC 与子命令入口。
- `crates/wtfs-git-shim`（`git` 包装二进制）：可选 `PATH` 前置透明拦截器，供不改 Kimi Code `main.mjs` 的场景使用。
- **外部依赖最小化**：`clap`（derive）、`serde` + `serde_json`、`rustix`（`fs::ioctl_ficlone`、`flock`、`futimens`、`statfs`、`fstat`，纯 Rust syscall 无 libc 胶水隐患）、`sha1`（计算 `DIRC` v2 尾部 20 字节校验和）、`rayon` 或固定工作线程池（加速多核 inode 创建）、`anyhow`、`thiserror`。零 C 头文件与 `bindgen` 依赖。

### 3.2 `wtfs detect`：真实 CoW 能力探测

只读语义（探针在 `<store_root>/probe/` 或 `<repo>/.tower/` 同设备临时文件上即建即删，若无写权限则回退检查已有目录）：

1. 解析 `git rev-parse --show-toplevel` 与 `--git-common-dir`，归一到主仓库根（兼容在子目录或 linked worktree 内调用）。
2. 检查 `<main_root>/.tower/comms` 或 `<main_root>/.tower/worktrees` 是否存在（不存在返回 `reason: "tower-workspace-missing"`）。
3. 检查仓库哈希算法：`git rev-parse --show-object-format`（首版支持 `sha1`；若为 `sha256` 且尚未适配 v2 扩展则返回 `reason: "sha256-not-supported"`）。
4. **同盘 `FICLONE` 探针校验**：在目标分区创建两个临时文件，向源文件写入 4096 字节并调用 `ioctl_ficlone(dst_fd, src_fd)`，随即删除临时文件：
   - 成功 → `supported: true`；
   - `EOPNOTSUPP` / `ENOSYS` / `EINVAL` → `supported: false, reason: "cow-not-supported"`；
   - `EXDEV` → `supported: false, reason: "cross-device-store"`。
5. 输出 JSON 字段完全覆盖 `master` 契约（`supported`、`reason`、`repo_root`、`repo_id`、`git_common_dir`、`tower_dir`、`store_root`、`mount_point`、`fs_type`、`version`），无需 `pipe_name`（或置 `null` 保持字段兼容）。

### 3.3 模板池管理与「CoW 增量演进」构建

模板标识为完整 40 位 `commit_sha`（由 `git rev-parse --verify <base>^{commit}` 解析）：

1. **命中快路径**：若 `templates/<commit>/READY` 已存在，直接 `utimensat` 刷新 `READY` 的 `mtime`（作为 LRU 活跃时间戳）并返回路径，无锁零开销。
2. **并发单飞锁**：未命中时对 `locks/template-<commit>.lock` 加 `flock(LOCK_EX)`，拿锁后二次检查 `READY`（其他并发 worker 已建好则直接复用）。
3. **模板构建（在临时目录 `templates/.tmp-<pid>-<commit>/` 内进行）**：
   - **冷启动全量构建**（无 `templates/latest`）：使用临时 linked worktree（`git worktree add --detach <tmp>/tree <commit>`，复用 Git 完整的 `.gitattributes` text/CRLF/LFS filter 结果），完成后移除 `<tmp>/tree/.git` 文件并清理 `.git/worktrees/` 下的临时管理项。
   - **热启动增量构建**（已有 `prev = templates/latest`）：先将 `templates/<prev>/tree` 通过 `FICLONE` 毫秒级克隆至 `<tmp>/tree`，再挂载临时 `GIT_INDEX_FILE` + `GIT_WORK_TREE=<tmp>/tree` 执行 `git read-tree <prev>` → `git read-tree -m -u <prev> <commit>`，Git 只会覆写/删除 `prev..commit` 之间发生变动的少量文件，未变文件继续共享 `prev` 的物理块。
4. **固定历史 `mtime` 与 `manifest.bin` 固化**：
   - 将 `<tmp>/tree` 下所有常规文件的 `mtime` 统一设为固定安全历史纪元 **`FIXED_EPOCH`（2000-01-01T00:00:00Z）**，从根源上杜绝后续 `DIRC` 合成触发 racily-clean。
   - 运行一次 `git ls-tree -r -z <commit>`，按 Git index 字节序（路径字典序）将 `(path, mode, blob_sha1)` 序列化为紧凑的 `manifest.bin`（后续每次 `worktree-add` 直接读取该文件合成 index，无需再 fork `git ls-tree`）。
   - 写 `READY` 标记，原子 `rename` 临时目录为 `templates/<commit>`，更新 `templates/latest`。

### 3.4 `wtfs worktree-add`：五步极速流水线与原子回滚

输入参数对齐 `master`：`--repo <repo> --name <wt-N> --base <ref> [--branch <b>] [--create-branch] [--json]`。

1. **前置校验与确保模板**：校验 `<name>` 为合法单级目录名，目标路径 `<wt> = <repo>/.tower/worktrees/<name>` 不存在；解析 `<base>` 为 `<commit_sha>` 并获取就绪模板。
2. **注册空 Worktree**：受控执行（剥离父进程 `GIT_*` 环境变量、设 `GIT_TERMINAL_PROMPT=0`、带 60s 超时）`git worktree add --no-checkout [-b <branch> | --detach] <wt> <base_or_branch>`。
3. **源码树 `FICLONE` 克隆 + 单遍 `fstat` 采集**：
   - 先按模板目录树顺序创建子目录；
   - 对常规文件：打开源与目标 fd → `ioctl_ficlone(dst_fd, src_fd)` → 设置文件权限（`0o755` / `0o644`）→ `futimens(dst_fd, FIXED_EPOCH)` → 立即调 `fstat(dst_fd)` 拿到新文件的 `(dev, ino, mode, uid, gid, size, mtime, ctime)` 存入内存表（省去单独第二遍全树 `lstat`）；
   - 对符号链接（`0o120000`）：`readlink` + `symlink` 原样重建，再 `lstat` 采集元数据；
   - 对子模块 gitlink（`0o160000`）：创建空目录占位，index 条目保留 `0o160000` 与对应 commit oid。
4. **直写 `DIRC` v2 Index**：
   - 读取模板 `manifest.bin`（已按 Git index 路径排序），与第 3 步采集到的 `stat` 逐条拼装为标准 `DIRC` version 2 二进制流：
     - 12 字节头：`b"DIRC"` + `u32::to_be(2)` + `u32::to_be(entry_count)`；
     - 每条 entry：62 字节大端固定字段（`ctime_s/ns`, `mtime_s/ns`, `dev`, `ino`, `mode`, `uid`, `gid`, `size` 各截断低 32 位 + 20 字节 `sha1` + 16 位 `flags` 含路径长度上限 `0x0fff`）+ UTF-8 路径字节 + `1..=8` 个 NUL 字节填充至 8 字节对齐；
     - 末尾追加前文全部字节的 20 字节 SHA-1 校验和。
   - 写入 `<wt_gitdir>/index.lock` → `fdatasync` → 原子 `rename` 为 `<wt_gitdir>/index`。
5. **未跟踪构建产物 CoW 预热（Artifact Warmup）**：
   - 默认白名单：`["target", "node_modules", ".venv", ".pytest_cache", ".next/cache"]`（可通过环境变量 `WTFS_WARMUP_DIRS` 逗号分隔覆盖，`WTFS_WARMUP=0` 显式关闭）。
   - 对主仓库根 `<repo>/<dir>` 存在且已入 `.gitignore`（`git check-ignore -q <dir>` 确认为忽略目录，绝不误拷未忽略的跟踪目录）的项，以 **best-effort 模式**递归 `FICLONE` 到 `<wt>/<dir>`：
     - 跳过 socket、FIFO、设备文件及 `*.lock` / `.cargo-lock` 锁文件（防止把主仓正在持锁构建的空锁状态带坏或阻塞）；
     - 单个文件若因主仓正在并发编译而被中途删除（`ENOENT`），静默跳过该文件继续克隆，绝不导致 `worktree-add` 失败。
6. **干净度自检与失败回滚**：
   - 执行 `git -C <wt> status --porcelain --untracked-files=no` 确认跟踪树 100% 干净（零输出且零重哈希）。
   - 第 2～6 步任一环节出错，触发回滚闭包：`git worktree remove --force <wt>`（失败则 `rm -rf <wt>` + `git worktree prune`），若 `--create-branch` 本次新建了分支则 `git branch -D <branch>`，确保零残留（满足 Kimi Code 补丁 `wtfsLeftovers` 的安全回退前提）。

### 3.5 CLI 参数与 Windows 版跨平台对齐契约

为保证上层调用（尤其是 Kimi Code 补丁与跨平台脚本）无需区分操作系统，Linux 版 `wtfs` 的命令行参数与退出码/JSON 契约同 Windows `master` 严格对齐：

- **Kimi Code 补丁调用的四条核心契约（100% 逐字一致）**：
  - `wtfs detect [--repo <cwd>] [--json]`：返回 JSON 含 `"supported": true|false`。
  - `wtfs worktree-add --repo <repo> --name <wt-N> --base <base> [--branch <b>] [--create-branch] [--json]`：不传 `--branch` 时检出 detached HEAD，传 `--branch` 时检出已有分支或配合 `--create-branch` 新建分支；失败保证零残留。
  - `wtfs worktree-remove --repo <repo> --name <wt-N> [--json]`：执行 `git worktree remove --force <wt>`（最多重试 3 次应对瞬时文件占用），兜底 `std::fs::remove_dir_all(<wt>)` + `git worktree prune`；确认 `<wt>` 目录彻底不存在后返回 `{"ok": true, "name": ...}`，残留则非零退出报错。
  - `wtfs worktree-status --repo <repo> --name <wt-N> [--json]`：检查 `<wt>/.git` 是否指向 `<git_common_dir>/worktrees/` 下的有效管理目录，返回 `{"ok": true, "name": ..., "registered": true|false, "source": "cow"}`。
- **人工与运维子命令兼容**：
  - `wtfs status [--repo <repo>] [--all] [--json]`：报告当前仓库 CoW 支持状态、`store_root`、已缓存模板列表（commit、创建时间、文件数）及当前活跃 `wt-*` worktree 列表。
  - `wtfs gc [--repo <repo>] [--dry-run] [--max-age-days 7] [--all] [--json]`：加 `locks/gc.lock` 锁；清理 `<repo>/.tower/worktrees/wt-*` 下无 `.git` 或未注册的 dead 目录（绝不碰非 `wt-` 前缀目录）；采集活跃 worktree 的 `HEAD` 钉扎集，清理超期未引用模板（保留 `templates/latest` 热基线）与 `.tmp-*` 残留。
  - `wtfs template create|update --repo <repo> --base <ref>`：显式预建或刷新指定基线的 CoW 模板。
  - **Windows 守护进程专属项兼容透传**：保留全局参数 `--pipe`、`--hub`（解析后忽略，不报错）；保留 `mount [--base <ref>]`（有 `--base` 时预热模板后返回成功）与 `unmount [--all]`（幂等 no-op 返回成功）。

### 3.6 Kimi Code 集成与补丁独立分支规划

1. **双平台共用同一份补丁文件**：
   - `@moonshot-ai/kimi-code` 发布的是跨平台统一的 npm 包，同一版本号在 Windows 与 Linux 上的 `dist/main.mjs` 字节与原始 `sha256` 完全一致。
   - 现有补丁结构（`WTFS_BIN ?? "wtfs"`、`windowsHide: true`、`wtfsLeftovers`，以及 `HostFileSystem.realpath` 针对 `UNKNOWN` 的同步回退兜底）在 Linux 下均天然兼容且无副作用——保留完全相同的 hunk 可使同一版本的 Kimi Code 在 Windows 与 Linux 上**字节级共用同一份 `wtfs-backend.patch` 和 `sha256.txt`**。
2. **补丁独立分支演进（双端客户端就绪后实施）**：
   - 当 Windows 端（`master`）与 Linux 端（`linux`）两边的 `wtfs` 客户端均开发验证完成后，**将 `kimi-code-patches/` 抽离为单独的一个分支**（如专用分支 `kimi-code-patches`）统一维护各版本的跨平台补丁，避免在 `master` 与 `linux` 两个客户端分支中重复存放或双边同步补丁文件。
3. **免补丁备选：`wtfs-git-shim`**：
   - 当 Kimi Code 升级后尚未重新生成对应版本补丁时，可将编译产出的 `wtfs-git-shim` 软链为 `git` 放入前置 `PATH`：仅当参数匹配 `git worktree add` / `git worktree remove` 且目标路径位于 `*/.tower/worktrees/wt-*` 时转调 `wtfs`（失败且无残留时回退真实 `git`），其余全部命令直接 `execvp` 真实 `git`，零额外进程驻留。

---

## 4. Milestones & Verification（里程碑与验证计划）

### 4.1 实施里程碑

| 阶段 | 交付内容 | 完成判据 |
|---|---|---|
| **M1：核心引擎与模板池** | Workspace 初始化（`wtfs` + `wtfs-git-shim`）、`FICLONE` 探针、同盘 `store_root` 决策、全量/增量 CoW 模板池与 `manifest.bin` | 单测覆盖同盘探测、并发 `flock` 单飞建模板、`prev -> next` 增量模板演进 |
| **M2：`DIRC` v2 合成与跨平台 CLI** | 对齐 Windows 参数契约的全部 CLI 子命令、`worktree-add`（`FICLONE` + 单遍 `fstat` + `DIRC` v2 直写 + 原子回滚）、`worktree-remove`、`worktree-status`、`status`、`gc` | 新建 worktree 后 `GIT_TRACE_PERFORMANCE=1 git status` 确认零文件重哈希；编辑/删除/重命名/提交全链路通过；LFS 与 submodule 用例通过 |
| **M3：构建产物 CoW 预热** | `target/`、`node_modules/`、`.venv/` 白名单 `check-ignore` 校验与 best-effort `FICLONE` 克隆（跳过锁文件与瞬时消失文件） | 含 `target/` 的 Rust 仓库新建 worktree 后，`df` 磁盘增量接近 0，`cargo check` 显著快于冷编译；主仓并发编译时 `worktree-add` 不报错 |
| **M4：Kimi Code 联调、基准与补丁分支拆分** | `wtfs-git-shim` 拦截转发、端到端基准脚本；验证双端客户端共用同一份补丁通过后，将 `kimi-code-patches` 拆分为独立分支统一管理 | 实测对比原生 `git worktree` 与 `wtfs` CoW 的创建/销毁延迟、磁盘实际块增量（`du` vs `df`）、首次 `status` 与首次 `cargo check` 耗时；独立补丁分支就位 |

### 4.2 端到端验证命令与场景

1. **构建与自动化测试**：
   - `cargo test --workspace`：覆盖：
     - `DIRC` v2 字节级对齐测试（与 `git update-index --refresh` 后的官方 index 对比，`git diff-files` 输出为空，防止 racily-clean 退化）；
     - 10 进程并发 `wtfs worktree-add` 冷启动同一新 commit（验证 `flock` 仅构建一次模板且全部 worktree 干净可用）；
     - 注入中途失败验证分支与目录完整回滚；
     - `tmpfs` / 模拟不支持 `FICLONE` 目录返回 `supported: false, reason: "cow-not-supported"`。
2. **物理块共享（CoW 真伪）验证**：
   - 在本机 XFS 分区上连续创建 10 个 worktree（含预热 `target/`），采集前后 `stat -f -c '%a' <repo>`（可用块数）或 `filefrag -v` 物理块起始偏移，验证同文件跨 10 个 worktree 指向同一物理 extent，且修改其中一个 worktree 的文件不影响模板与其他 worktree。
3. **Kimi Code 2.9.0 联调验证**：
   - 应用补丁（或启用 `PATH` 前置 `wtfs-git-shim`）后模拟 Tower 创建、文件修改提交、`isRegisteredWorktree` 校验与 teardown 清理闭环。

---

## 5. Assumptions（关键假设与默认决策）

1. **默认不支持 CoW 的文件系统直接回退原生 Git**：在 ext4 / NFS / 跨盘环境上，不在本计划内重新引入 FUSE 或硬链接池（硬链接有编辑器/构建工具原地写污染模板的高危风险），统一由 `wtfs detect` 返回 `supported: false` 交回原生 `git worktree`。
2. **模板默认落 `<git_common_dir>/wtfs/`**：优先保证与仓库 100% 同文件系统且零工作区污染；代价是不做跨不同仓库之间的磁盘去重（同仓库的多个 worktree 与多个历史模板之间通过增量 CoW 充分共享物理块）。
3. **产物预热默认开启且采用白名单 + `git check-ignore` 双重门控**：默认预热 `target`、`node_modules`、`.venv`、`.pytest_cache`、`.next/cache`，跳过锁文件并以 best-effort 容忍并发构建中的瞬态 `ENOENT`；用户可通过 `WTFS_WARMUP=0` 一键关闭。
4. **首版聚焦 SHA-1 仓库与 `DIRC` v2**：当前主流仓库（含本仓与常见工程）均为 SHA-1 对象格式；SHA-256 仓库在 `detect` 阶段诚实返回 `sha256-not-supported` 回退原生 Git，不在首版强行兼容。
