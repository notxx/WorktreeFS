# WorktreeFS × 沙箱融合架构探索与 `.git` 安全边界设计

- 日期：2026-12-25
- 状态：Exploratory Draft
- 范围：WorktreeFS（CoW 数据面）与轻量级进程沙箱（隔离控制面）的双向结合、`.git` 写入解剖、隔离原语选型（含 `chroot` 可行性评估）
- 关联文档：`docs/20261205-linux-cow-facts.md`、`specs/20261205-linux-cow-plan.md`

---

## 1. Context（背景与核心洞察：双向赋能）

当前 `WorktreeFS`（Linux 分支）已实现无守护进程、无 FUSE 挂载的极速 CoW（`ioctl(FICLONE)`）worktree 创建、`DIRC` v2 直写免重哈希与构建产物（`target/`、`node_modules/`、`.venv/`）预热，解决了并行 Agent 的**数据面（状态分叉与缓存复用）**问题，但尚未引入**控制面（进程权限、文件系统越界与网络/进程树隔离）**。

将 `WorktreeFS` 与轻量沙箱结合，并非简单的功能叠加，而是**双向互补**：

### 1.1 WorktreeFS 赋能沙箱：亚秒级带热缓存的一次性微环境
传统沙箱面临两难：进程级沙箱（Landlock / `bwrap`）缺乏廉价工作区快照，多个 Agent 无法安全并发修改同一目录；容器级沙箱（Docker）虽有隔离，但冷启动重、易丢失宿主机数 GB 的本地增量编译缓存，且 OverlayFS 对大文件首次写入存在整文件 Copy-up 性能悬崖。`WorktreeFS` 的内核块级 CoW 使每个沙箱在亚秒内获得独立且预热好编译缓存的原生 XFS/Btrfs 工作树。

### 1.2 沙箱反哺 WorktreeFS：根治路径漂移缓存失效与残留进程占锁
1. **Mount Namespace「同路径覆盖挂载」救活绝对路径构建缓存**：
   `warmup.rs` 将主仓产物克隆至 `<repo>/.tower/worktrees/wt-N` 后，由于物理路径改变，嵌入了绝对路径的产物会失效或串台（例如 Python `.venv/bin/*` 的 shebang 仍指向主仓 `<repo>/.venv/bin/python`；Cargo 对 workspace 本地 crate 的 fingerprint 绑定源码绝对路径导致首次仍需重编本地 crate；CMake `CMakeCache.txt` 换路径直接报错）。
   在沙箱 Mount Namespace 内将 `<wt-N>` **`bind-mount` 覆盖到 `<repo>` 原路径**后，沙箱内进程视角下的 `pwd` 即为 `<repo>`：所有绝对路径缓存 **100% 原地命中**，底层写入仍落在 `<wt-N>` 的 CoW extent 上，且真实主仓工作树被彻底遮蔽、零污染风险。
2. **PID / Net Namespace 根治孤儿进程占锁与并发测试端口冲突**：
   - `worktree_remove` 目前依赖重试（`REMOVE_RETRY_TIMES = 3`）对抗测试遗留后台进程（编译器守护进程、dev server）的文件占用；引入 **PID Namespace** 后，沙箱退出时由内核原子收割整棵进程树，销毁 100% 确定。
   - 引入独立 Loopback 的 **Net Namespace** 后，多个并发 worktree 可同时绑定 `127.0.0.1:3000` / `5432` 运行集成测试而互不冲突。

### 1.3 可拓展的新使命
- **多 Agent 强隔离并行执行**：杜绝 `wt-1` 内的脚本因硬编码路径、`..` 穿越或配置错误误改主仓及兄弟 `wt-2`。
- **`wtfs try` 投机执行（Speculative Execution）**：为高危命令（`cargo update`、未知构建脚本、大规模重构、数据库迁移）提供事务型命令行——带热缓存断网试跑，测试通过再提取 diff，失败秒删回滚。
- **高密度本地 Eval / Best-of-N 赛马底座**：单机并发运行数十路评测与测试验证，共享底层物理块与工具链，无需拉起数十个重型容器。
- **通用非 Git 目录快照沙箱**：复用 `clone.rs` 的并发 `FICLONE` 引擎，为任意工作目录提供无特权快照与回滚沙箱。

---

## 2. Threat Model & `.git` Write Anatomy（`.git` 写入解剖与安全边界）

Linked worktree 天然把 Git 元数据拆分为**私有管理目录**（`<common>/worktrees/<name>/`）与**主仓公共目录**（`<common>/`，通常即 `<repo>/.git/`）。若直接向沙箱放开 `<common>/` 的读写权限，沙箱进程篡改 `config`（注入 `core.fsmonitor` / `core.sshCommand`）或 `hooks/` 即可在宿主机后续执行 `git` 时完成**沙箱逃逸**。

对 Git 各子命令的底层写入路径逐一拆解后，可通过 **4 类分区策略 + 1 项指针防调包机制** 实现安全闭环，且完整保留沙箱内 `git status / diff / add / commit / rebase` 能力。

### 2.1 分区一：Worktree 私有区（`<common>/worktrees/<name>/`）
90% 的高频 Git 写入均落在此目录：
- **合法写入项**：`index` / `index.lock`（`git status` 刷新 stat 缓存、`git add`、`git reset`）、`HEAD`、`logs/HEAD`、`ORIG_HEAD`、`MERGE_HEAD`、`rebase-merge/` 等状态机文件。
- **必须锁死为 RO（或禁建）的 3 个控制文件**：
  1. `commondir` 与 `gitdir`：**严格 RO**，防止篡改元数据寻址路径；
  2. `config.worktree`：**禁止写入/创建**（可预置空文件并以 RO 挂载锁定）。若主仓启用 `extensions.worktreeConfig`，写入该文件等价于篡改主仓 `config`。

### 2.2 分区二：主仓控制区与邻里区（零写入需求）
- `<common>/config`、`hooks/`、`info/attributes`、`info/exclude`：**严格 RO**，封死 Hook、Filter 与配置命令注入。
- `<common>/HEAD`、`<common>/index`（主工作区状态）：**严格 RO**。
- `<common>/wtfs/`（CoW 基线模板池）与 `<common>/worktrees/<other-wt>/`：**挂载空 `tmpfs` 遮蔽或拒绝访问**，防止投毒公共 CoW 模板或窃取/破坏兄弟沙箱数据。

### 2.3 分区三：对象数据库（`<common>/objects/`）—— Quarantine 隔离对象层
- **为何不可直接给 RW**：同 UID 下沙箱可 `chmod` + `unlink`/覆写既有 loose objects 与 `pack/*.pack` 损毁历史，或篡改 `objects/info/alternates`、`commit-graph`；此外 `git commit` 默认触发 `git gc --auto`，会尝试在 `<common>/` 创建 `gc.pid` 并重打包主仓对象库。
- **闭环方案（Git 原生 Quarantine 环境变量）**：
  1. 主仓 `<common>/objects` 挂载为 **RO**；
  2. 创建沙箱私有可写对象目录 `<wt_gitdir>/sandbox-objects/`（**RW**）；
  3. 注入沙箱环境变量：
     - `GIT_OBJECT_DIRECTORY=<wt_gitdir>/sandbox-objects`
     - `GIT_ALTERNATE_OBJECT_DIRECTORIES=<common>/objects`
     - `GIT_CONFIG_COUNT=2`、`GIT_CONFIG_KEY_0=gc.auto`、`GIT_CONFIG_VALUE_0=0`、`GIT_CONFIG_KEY_1=maintenance.auto`、`GIT_CONFIG_VALUE_1=false`（禁用沙箱内自动 GC）。
- **附加红利**：沙箱内试错产生的废弃 commit/blob 全部留在 `sandbox-objects/`，任务丢弃时直接随沙箱删除，**主仓 `.git/objects` 零垃圾对象膨胀**；任务采纳时再由宿主校验并将可达对象迁入主仓。

### 2.4 分区四：引用数据库（`<common>/refs/` 与 `packed-refs`）
- **难点（父目录 `.lock` 耦合）**：Git 更新 `refs/heads/<branch>` 时需在父目录 `refs/heads/` 下创建 `<branch>.lock` 并 `rename`。若对 `refs/heads/` 直接开放目录写权限，沙箱即可创建 `main.lock` 篡改主分支；`git branch -d` 与 `git stash` 还会写 `<common>/packed-refs.lock` 与 `<common>/refs/stash`。
- **两档解法**：
  - **轻量档（适配无挂载的 Landlock 模式）**：
    - 方案 A1：沙箱内统一使用 `--detach`（`git commit` 仅更新私有的 `<wt_gitdir>/HEAD`，完全不写 `<common>/refs/`，退出后由宿主 `git update-ref` 更新目标分支）；
    - 方案 A2：将沙箱分支收敛至专属命名空间子目录 `refs/heads/wt/<wt-name>/*`（及对应 `logs/` 子目录），仅对该单沙箱子目录授权 RW，外层 `refs/heads/` 保持 RO。
  - **完全体档（适配 Mount Namespace 模式）**：
    - `refs/` 与 `packed-refs` 体积通常仅数十 KB。沙箱启动时以私有可写副本（`tmpfs`）挂载覆盖 `<common>/refs` 与 `<common>/logs/refs`。沙箱内 `commit`、`checkout -b`、`branch -D`、`tag`、`stash` 全部原生自由可用，主仓引用零改动，退出后由宿主按需提取目标 ref。

### 2.5 极易遗漏的“回马枪”攻击面：工作区内的 `<wt-N>/.git` 指针文件
工作区 `<wt-N>/` 对沙箱必须是 RW 的，其根目录下存在普通文本文件 `<wt-N>/.git`（内容为 `gitdir: <common>/worktrees/<name>`）。
- **攻击路径**：沙箱进程删除 `<wt-N>/.git` 文件，重建为 `gitdir: ./.evil-git`，并在工作区 `<wt-N>/.evil-git/config` 中写入 `core.fsmonitor = "<payload>"`。沙箱退出后，**宿主机**（上层框架、运维脚本或开发者）一旦在宿主环境执行 `git -C <wt-N> status` 或 `git -C <wt-N> diff`，宿主 `git` 会解析被调包的 `.git` 指针并加载 `.evil-git/config`，直接在宿主机触发任意代码执行（注意当前 `crates/wtfs/src/worktree.rs` 的 `is_registered_cow_worktree` 也会对 `<wt-N>` 调用 `git rev-parse --git-dir`）。
- **双重封堵方案**：
  1. **沙箱内 VFS 挂载点锁定**：在 Mount Namespace 中对 `<wt-N>/.git` **单文件执行 `--ro-bind` 自挂载**。Linux VFS 内核保证活跃挂载点不可被 `unlink` 或 `rename` 覆盖（返回 `EBUSY`），即便父目录 `<wt-N>` 可写也无法调包。
  2. **宿主侧零信任访问**：宿主侧（含 `wtfs`）对任何曾进入沙箱的 `<wt-N>` 执行 `git` 前，先在纯 Rust 中读取并精确比对 `<wt-N>/.git` 字节内容（且确认 `symlink_metadata` 为常规文件、非符号链接），或直接显式传入 `--git-dir=<common>/worktrees/<name> --work-tree=<wt-N>` 绕过工作区 `.git` 指针解析。

### 2.6 `.git` 与工作区沙箱权限汇总矩阵

| 宿主机路径 | 沙箱内挂载/权限 | 设计目的 |
|---|---|---|
| `<wt-N>/` | **RW**（可 bind 至 `<repo>` 原路径） | 工作区源码与预热构建产物读写，保住绝对路径缓存 |
| `<wt-N>/.git`（单文件） | **RO 单文件 bind 锁定** | 禁止修改与 `unlink`/`rename` 调包，防宿主“回马枪” RCE |
| `<common>/worktrees/<name>/` | **RW** | 承接私有 `index`、`HEAD`、rebase/merge 状态机写入 |
| `<common>/worktrees/<name>/{commondir,gitdir,config.worktree}` | **RO 单文件锁定** | 防篡改元数据寻址与 `worktreeConfig` 命令注入 |
| `<wt_gitdir>/sandbox-objects/` | **RW**（`GIT_OBJECT_DIRECTORY`） | 隔离承接沙箱新增 Git 对象，废弃即焚零主仓垃圾 |
| `<common>/objects/` | **RO**（`GIT_ALTERNATE_OBJECT_DIRECTORIES`） | 只读共享主仓全部历史松散对象与 packfile |
| `<common>/refs/`、`logs/refs/` | **RO** 或 **私有 tmpfs 副本** | 保护主仓分支不被篡改，同时按需支持沙箱内完整分支操作 |
| `<common>/{config,hooks,info,packed-refs,HEAD,index}` | **RO** | 彻底封死 Git 配置、Hook 与主仓工作区索引篡改 |
| `<common>/wtfs/`、`<common>/worktrees/<other>/` | **空 `tmpfs` 遮蔽 / 不可见** | 保护公共 CoW 模板池免遭投毒，隔离兄弟沙箱隐私 |

---

## 3. Sandbox Primitive Tradeoffs（`chroot` 可行性评估与隔离原语选型）

### 3.1 核心问题：在这个架构里可以用 `chroot` 吗？

**结论：不能直接裸用 `chroot(<wt-N>)`；即使在组装了虚拟根目录的 Namespace 内部，也应当用 `pivot_root(2)` 替代 `chroot(2)`。**

具体有四层硬约束：

1. **直接 `chroot(<wt-N>)` 会丢失整个用户态工具链且打碎绝对路径缓存**：
   - 将 `<wt-N>` 设为 `/` 后，`/bin/sh`、`/usr/bin/git`、动态链接库 `/lib*`、`/proc`、`/dev/null` 以及 `~/.cargo`、`~/.rustup`、`~/.local/share/mise` 等编译器工具链全部在根外消失，连一条测试或编译命令都无法启动；
   - 同时工作区路径从 `/home/.../<repo>` 变成了 `/`，直接破坏 `.venv` shebang、Cargo fingerprint 以及 `<wt-N>/.git` 里的绝对路径指针。
   - 若要让工具链能跑，就必须先建一个虚拟根目录 `new_root/`，把宿主 `/usr`、`/lib*`、`/bin`、`/etc`、工具链目录只读 `bind-mount` 进去，再把 `<wt-N>` 挂载到 `new_root/<repo>`——此时工程复杂度已经等同于 Mount Namespace，**`chroot` 并没有省掉任何挂载组装工作**。

2. **权限门槛不匹配（无特权场景无法直接调 `chroot`）**：
   - 在初始 User Namespace 中调用 `chroot(2)` 需要 `CAP_SYS_CHROOT`（root 权限或特权二进制），普通用户直接调用返回 `EPERM`，违背 `wtfs` 普通用户开箱即用的前提；
   - 若为了无特权调用 `chroot` 而先 `unshare(CLONE_NEWUSER | CLONE_NEWNS)` 进入新的 User + Mount Namespace，既然已经拥有了 Mount Namespace，`pivot_root(2)` 就已经唾手可得。

3. **经典 `chroot` 逃逸缺陷（即使在 User Namespace 内也远弱于 `pivot_root`）**：
   - `chroot(2)` 仅修改当前进程的根目录指针，**不会从挂载命名空间卸载老的宿主机根挂载树**；
   - 在新创建的 User Namespace 内，进程默认持有该命名空间内的 `CAP_SYS_CHROOT`。若仅执行 `chroot(new_root)` 而忘记彻底清空 capability 集合或存在任何逃逸的目录 fd，沙箱内进程仅需数行代码（`mkdir("x"); chroot("x"); chdir("../../../../..")`）即可爬出 `new_root` 回到完整的宿主机文件系统（含真实主仓与 `$HOME`）；
   - 相反，行业标准做法（`bubblewrap` / `runc` 同款 6 行序列）是执行 `pivot_root(".", ".")` + `umount2(".", MNT_DETACH)`：**从内核挂载表中将旧宿主机根文件系统彻底剥离卸载**。此后即便进程在命名空间内拥有全部 capability，挂载树上方也已空无一物，从根源上消除了爬出根目录的可能（仅在极少数宿主 `/` 为不可 pivot 的 `ramfs`/`rootfs` 时，才退化为 `MS_MOVE` + `chroot` + 全量清零 capabilities）。

4. **底层 CoW 性能对比补充**：
   无论是 `pivot_root` + `bind-mount` 还是 Landlock，沙箱内读写 `<wt-N>` 走的全部是底层同一个 XFS/Btrfs `st_dev` 的原生内核路径——100% 保持 `WorktreeFS` 零 FUSE 开销、甚至沙箱内部继续执行 `cp --reflink` / `ioctl(FICLONE)` 也完全有效。

### 3.2 三种沙箱技术路线对比

| 维度 | 裸 `chroot` | **Tier 1：Landlock LSM（+ seccomp）** | **Tier 2：User/Mount/PID/Net NS + `pivot_root`** |
|---|---|---|---|
| **是否需要 root** | 需要 `CAP_SYS_CHROOT`（否则 `EPERM`） | **不需要**（仅需 `PR_SET_NO_NEW_PRIVS`） | **不需要**（需内核允许非特权 `CLONE_NEWUSER`） |
| **容器/受限环境兼容性** | 差 | **极高**（禁了 UserNS 的容器/Ubuntu AppArmor 下仍可用） | 中高（标准桌面/服务器 Linux 原生支持，嵌套受限容器可能受阻） |
| **挂载表组装成本** | 高（需拼装 `/usr`、`/lib` 等才能跑命令） | **零挂载**（直接复用宿主 `/` 视图，按路径白名单控权） | 中（只读 bind 系统目录 + 组装 `<repo>` 与 `.git` 视图） |
| **防逃逸强度** | **弱**（官方明确声明非安全边界） | **强**（内核 LSM 强制访问控制，不可撤销） | **极强**（旧根彻底 `MNT_DETACH` 卸载 + 视图完全隔离） |
| **同路径缓存命中（`<wt>` → `<repo>`）** | 不支持（除非先建 Mount NS） | 不支持（工作区仍为 `.tower/worktrees/wt-N`） | **完美支持**（`.venv` / Cargo / CMake 缓存 100% 原地命中） |
| **孤儿进程清理 & 端口隔离** | 无 | 无（可配合进程组信号尽力清理） | **内核级完美解决**（PID NS 原子收割 + Net NS 独立回环） |
| **单文件 `<wt>/.git` 防 `unlink`** | 弱 | 较难防同目录 `unlink`（强依赖宿主侧零信任校验兜底） | **完美锁定**（单文件 RO bind 挂载点内核禁 `unlink`） |

### 3.3 边界厘清：“禁止进程跑到外面去”在两档下的真实能力差异

“禁止进程跑到外面”包含**文件系统越界**、**IPC 借壳逃逸**与**后台进程残留**三个层面，两档的防护边界有本质区别，实施时必须明确：

1. **直接 `cd` / 读写沙箱外文件（两档均可拦住）**：
   - **Tier 2（Namespace + `pivot_root`）**：未挂载的宿主机路径（主仓、兄弟 `wt-*`、`~/.ssh`、其他工程目录）在沙箱挂载树中**物理不存在（`ENOENT`）**，既写不了也看不见。
   - **Tier 1（Landlock）**：未换根，但内核按白名单强制拦截（子孙进程终身继承、不可撤销）。只要读白名单仅精确放行 `/usr`、`/bin`、`/lib*`、`/etc`、必要工具链目录及当前 `<wt-N>`（**绝不粗暴放行整个 `/home/<user>`**），进程 `cd` 或读取外部工程目录同样直接返回 `EACCES`。

2. **不走文件修改、通过本地 IPC“借壳”在沙箱外执行命令（Tier 2 天然免疫，Tier 1 必须补齐加固项）**：
   同 UID 进程沙箱最经典的真实逃逸通道不是改文件，而是连接宿主机已有的控制通道“借刀杀人”：
   - `/run/user/<uid>/bus`（`systemd --user` D-Bus：发送 `StartTransientUnit` / `systemd-run --user` 可直接令宿主 `systemd` 在沙箱外拉起无限制进程）；
   - `/tmp/tmux-*`、VS Code IPC socket、`$SSH_AUTH_SOCK`、Docker socket；
   - 同 UID `ptrace` / `process_vm_writev` 注入宿主终端或 Agent 主进程；
   - 内核 Abstract Unix Socket（`@...`，不经过文件系统路径）及宿主 `127.0.0.1` 本地调试服务端口。
   - **Tier 2 的表现**：全新的空 `/run`、空 `/tmp` + `CLONE_NEWNET`（同时隔离本地端口与 Abstract Unix Socket）+ `CLONE_NEWPID`（看不见宿主 PID，无法 `ptrace`/发信号），**上述通道全部天然物理断联**。
   - **Tier 1 的加固底线**：若降级到 Landlock，**绝不能放行宿主 `/run/user/<uid>` 与共享 `/tmp`**（必须为沙箱分配独立私有 `TMPDIR`），必须清洗 `DBUS_*` / `TMUX` / `SSH_AUTH_SOCK` 环境变量，并叠加极简 `seccomp` 过滤器（禁 `ptrace` / `process_vm_writev`）及 Linux 6.12 Landlock ABI v6 的 `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET` 与 `LANDLOCK_SCOPE_SIGNAL`（低于 6.12 内核时 Landlock 无法独立拦截 Abstract Unix Socket）。

3. **双 `fork()` 脱离父进程留驻宿主机后台**：
   - **Tier 2**：`CLONE_NEWPID` 的 1 号进程退出时，内核强制 `SIGKILL` 清空命名空间内所有残余子孙进程，100% 无残留。
   - **Tier 1**：后台进程虽终身带着 Landlock 权限锁（无法破坏外部文件），但仍可在后台空转占 CPU 或占住 `<wt-N>` 文件句柄，需配合用户态 cgroup scope 或进程组追杀兜底。

---

## 4. Proposed Architecture（保持极简本色的分层可组合设计）

为坚守 Linux 版 `wtfs` **“无常驻守护进程、无死挂载点残留、零重型 C 依赖、纯 `rustix` 系统调用”** 的工程原则，沙箱集成绝不演变为重型容器运行时（不碰镜像分发、虚拟网桥或后台 daemon），而是作为一次性子进程生命周期包装器运行：

```
wtfs exec / wtfs try (宿主父进程，单次运行无驻留)
  │
  ├─ 1. Prepare (复用现有引擎 + Quarantine 初始化)
  │     ├─ worktree_add (FICLONE 源码树 + DIRC v2 + 产物预热)
  │     └─ 创建 <wt_gitdir>/sandbox-objects (准备隔离对象目录)
  │
  ├─ 2. Spawn Sandboxed Child
  │     ├─ [优先 Tier 2: Namespace + pivot_root] (或调用外部 bwrap / 内置 rustix mount)
  │     │    ├─ unshare(CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWPID | CLONE_NEWNET | CLONE_NEWIPC)
  │     │    ├─ 组装只读系统视图 + <wt-N> bind 到 <repo> 原路径
  │     │    ├─ 按 §2.6 矩阵锁定 <wt-N>/.git 与 <common>/ 各子目录权限
  │     │    └─ pivot_root(".", ".") + umount2(".", MNT_DETACH) + PR_SET_NO_NEW_PRIVS
  │     │
  │     └─ [回退 Tier 1: Landlock LSM] (当 CLONE_NEWUSER 被宿主策略禁止时自动降级)
  │          ├─ 全局默认 RO（放行编译器与工具链读取，禁读 $HOME/.ssh 等敏感凭据目录）
  │          ├─ 仅对 <wt-N>、<wt_gitdir>、sandbox-objects、/tmp 授予 Landlock RW 规则
  │          └─ prctl(PR_SET_NO_NEW_PRIVS) + landlock_restrict_self()
  │
  └─ 3. Harvest / Rollback (宿主侧零信任收尾)
        ├─ 子进程退出（PID NS 自动收割全部孙进程）
        ├─ 纯 Rust 校验 <wt-N>/.git 常规文件属性与字节内容未遭篡改
        ├─ 若采纳：校验并迁移 sandbox-objects 至主仓 objects，显式 --git-dir 提取 diff / 更新 ref
        └─ 若丢弃（如 wtfs try 失败）：worktree_remove 原子清除，主仓零分支/零对象残留
```

---

## 5. Open Questions（后续演进待决策项）

1. **内置 `rustix` Namespace 启动器 vs 生成配置驱动外部 `bwrap`**：
   - 外部调用 `bwrap`（Bubblewrap）：成熟度高、代码量极小，但引入外部二进制运行时依赖；
   - 内置 `rustix`（`unshare` + `mount` + `pivot_root` + `landlock`）：延续 `wtfs` 单静态二进制零外部依赖体验，核心代码约 400～600 行，但需维护 `/proc`、`/dev`、UID map 的边界兼容测试。
2. **网络策略默认值（已在主力档计划拍板）**：
   - 默认采用 `--net host`（通外网开箱即用，保障包管理器与外部测试接口丝滑运行；在 Linux `6.12+` 上 best-effort 叠加 `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET` 切断抽象套接字）；
   - 提供 `--offline`（`--net loopback`：断外网 + 独立 `127.0.0.1` 回环，供并发防撞端口与不可信脚本试跑）及 `WTFS_SANDBOX_NET` 环境变量全局覆盖（详见 `specs/20261225-sandbox-tier2-plan.md` §5）。
3. **宿主敏感目录黑名单（Tier 1 Landlock / Tier 2 系统只读挂载时）**：
   - `$HOME` 下既有工具链（`~/.cargo`、`~/.rustup`、`~/.local/share/mise`、`~/.npm`），又有高敏凭据（`~/.ssh`、`~/.aws`、`~/.config`、浏览器 Profile）。需定义清晰的默认遮蔽黑名单或工具链白名单策略。
