# Linux CoW Worktree 调研与实测事实

- 日期：2026-12-05
- 环境：Linux `6.12.117+deb13-amd64`、`/home` 文件系统 `xfs`、`git 2.47.3`、Kimi Code `2.9.0`

本文仅记录本轮在 Linux 上实测确认的客观事实与量化结论，作为 `specs/20261205-linux-cow-plan.md` 的设计依据。

---

## 1. Kimi Code 与 Git 调用链路事实

1. **Kimi Code 2.9.0（npm bundle）仍通过外部 `git` porcelain 命令管理 worktree**：
   - 安装产物路径：`~/.local/share/mise/installs/npm-moonshot-ai-kimi-code/latest/node_modules/@moonshot-ai/kimi-code/dist/main.mjs`。
   - 创建调用形如 `spawn("git", ["worktree", "add", "--", plan.path, plan.branch])`（新建分支带 `-b`），走 `PATH` 解析外部 `git` 可执行文件；进程内无内嵌 libgit2/git 库，且未覆盖 `core.hooksPath`。
   - 推论：`dist/main.mjs` 版本化补丁（对齐 `master` 的 `kimi-code-patches/`）、`PATH` 前置 `git` shim、以及仓库 Git hook 三种切入点在 Linux 下均有效。

2. **`git worktree add` 会触发仓库 `post-checkout` hook**：
   - `git 2.47.3` 实测确认：执行 `git worktree add` 完成检出后会自动触发主仓库的 `post-checkout` hook，且 hook 运行时的当前工作目录（`cwd`）即为新建的 worktree 根目录。
   - 推论：未跟踪构建产物预热（如 `target/`、`node_modules/` 的 reflink 克隆）即便在不改 Kimi Code、不挂 `git` shim 的纯原生模式下，也能单独由 `post-checkout` hook 完成。

---

## 2. 文件系统 CoW 与 Git Index 实测事实

3. **原生 `git worktree add` 不会触发文件系统 CoW**：
   - 即使工作区位于支持 CoW 的文件系统（XFS `reflink=1` / Btrfs），原生 `git worktree add` 仍从 `.git/objects` 解压对象并流式写入全新文件，内核为其分配独立的数据 extent，零块级共享。
   - 要吃到内核 CoW 红利，必须采用 `git worktree add --no-checkout` 配合同文件系统的 `ioctl(FICLONE)`（或 `cp -a --reflink=always`）从已有干净文件树克隆：同一文件跨多个 worktree 零额外数据块，任一 worktree 写入时由内核自动分裂 extent，不存在硬链接（hardlink）原地写互相污染的风险。

4. **直接合成 `DIRC` v2 Index 可消除首次 `git status` 全量重哈希**：
   - `reflink` 克隆生成的新文件具有全新的 `ino` 与 `ctime`。
   - **5 万条目仓库实测对照**：
     - 走 `git read-tree` 路径（stat 未对齐）：首次 `git status` 触发全树内容重读与 SHA-1 重算，耗时 **2.94 s**；
     - 按 `DIRC` v2 格式直接合成 index（`git ls-tree` 提供模式与 blob SHA，克隆后 `lstat`/`fstat` 提供真实 `dev/ino/mtime/ctime/uid/gid/size`）：合成耗时 **0.69 s**，首次 `git status` **零 rehash**。
   - **racily-clean 约束**：克隆文件时必须保留源文件的历史 `mtime`（如 `cp -a` 或 `futimens`），不可使用当前时间；若文件 `mtime` 与新写入的 `index` 时间戳落在同一秒内，Git 会判定为 racily-clean 并强制回退到内容重哈希。

5. **逐文件克隆存在 `O(n)` 物化税，但在常规仓库规模下远轻于 FUSE 代价**：
   - 任何逐文件落盘方案（含 `reflink`）在创建与销毁时均需 `O(n)` 遍历目录并创建/删除 inode：**5 万文件实测建 inode 约耗时 4 s `sys`**。
   - 但在 1,000～20,000 文件的常见仓库规模下，Linux VFS 的建树与删除仅需 **0.1 s～0.8 s**；且建完后即为纯正的内核 XFS 目录，`rg` 全仓搜索、编译器高并发读头文件、`mmap`、异步 `realpath` 均走 100% 原生内核路径与 Page Cache：
     - 无用户态文件系统（FUSE）每次 `stat`/`open`/`read` 的上下文切换开销；
     - 无 CAS 按需物化在全仓扫描/全量编译时的冷读放大（Windows 实测 CAS 冷首读慢约 19×）；
     - 无守护进程异常退出后遗留 `Transport endpoint is not connected (ENOTCONN)` 死挂载点的故障面；
     - 原生兼容 `.gitattributes` 的 `filter=lfs`、`working-tree-encoding` 与 Git submodule。

6. **构建产物层（`target/`、`node_modules/`）是尺度不变的最大收益点**：
   - 典型项目中 Git 跟踪源码仅数十 MB，而未跟踪构建产物（如 Rust `target/`、前端 `node_modules/`、Python `.venv/`）动辄数 GB，冷编译耗时为分钟级 CPU 计算。
   - 在同一 CoW 文件系统上对产物目录执行 `reflink` 克隆仅涉及目录项与 extent 引用计数元数据（毫秒至亚秒级），耗时与产物总字节数脱钩。
   - 反之，若将 `.tower/worktrees` 挂载为 FUSE 虚拟文件系统，挂载点与宿主 XFS 属于不同设备（`st_dev` 不同），跨设备调用 `FICLONE` 会直接返回 `EXDEV` 失败。

7. **文件系统边界事实**：
   - `FICLONE` 要求源路径与目标路径位于**同一挂载点**，且底层文件系统开启 reflink 支持（XFS 默认 `crc=1,reflink=1`、Btrfs、Bcachefs 支持；ext4 不支持，返回 `EOPNOTSUPP`）。
   - 因此，模板存储目录必须与目标仓库同分区存放（不能盲目硬编码到可能跨盘的 `$HOME`），且探测阶段必须用真实 `ioctl(FICLONE)` 探针验证而非仅看文件系统类型名。
