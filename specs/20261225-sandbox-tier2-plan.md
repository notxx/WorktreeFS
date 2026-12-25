# WorktreeFS 主力档沙箱（Namespace + `pivot_root`）实施计划

- 日期：2026-12-25
- 状态：Draft
- 范围：Linux 无特权 User / Mount / PID / Net / IPC Namespace + `pivot_root` 沙箱执行引擎、同路径构建缓存保活、`.git` Quarantine 隔离闭环与 `wtfs exec` / `wtfs try` CLI
- 目标仓库：`WorktreeFS`（`linux` 分支）
- 设计依据：`specs/20261225-sandbox-integration-design.md`、`specs/20261205-linux-cow-plan.md`、`docs/20261205-linux-cow-facts.md`

---

## 1. Context & Design Decisions（背景与关键工程决策）

本机实测确认（Linux `6.12.117+deb13-amd64`、XFS）：
1. 内核原生开启非特权命名空间（`unprivileged_userns_clone = 1`、`max_user_namespaces = 2147483647`）；
2. 系统**未预装**外部 `bwrap`（Bubblewrap）二进制；
3. 当前工作区 `Cargo.lock` 已锁定 `rustix 1.1.6`（底层直连 `linux-raw-sys` 与 `libc`）及 `sha1 0.10`。

基于上述客观事实，主力档实施作出四项核心架构决策：

1. **零新增第三方依赖、零外部 `bwrap` 依赖**：直接开启现有 `rustix` 的 `mount` / `process` / `thread` / `net` / `system` feature，在单二进制 `wtfs` 内实现命名空间隔离，维持无常驻守护进程、静态可分发的极简架构。
2. **自重入单线程初始化（`wtfs __sandbox-entry`）规避多线程 `unshare` 陷阱**：
   Linux 内核规定多线程进程调用 `unshare(CLONE_NEWUSER)` 直接返回 `EINVAL`（而父进程在 `clone.rs` / `warmup.rs` 中会初始化 `rayon` 全局线程池；多线程进程 `fork` 后在 `exec` 前执行复杂逻辑亦有死锁风险）。因此父进程完成 CoW 准备后，通过 `current_exe()` 启动隐藏子命令 `wtfs __sandbox-entry`，确保在**纯净单线程进程**内执行 `unshare`、挂载组装与 `pivot_root`。
3. **虚拟化分离 `.git` 挂载点（`/run/wtfs/git-common`），根除同路径覆盖冲突**：
   当把 `<wt-N>` 同路径 `bind-mount` 到 `<repo_root>` 时，`<repo_root>/.git` 在沙箱内必须表现为 worktree 的**单文件指针**；若仍指向原本位于 `<repo_root>/.git/worktrees/<name>` 的路径，会因 `<repo_root>/.git` 是普通文件而非目录触发 `ENOTDIR`。因此沙箱内统一将受控的公共 Git 目录组装在 **`/run/wtfs/git-common/`**，并用只读单文件挂载将 `<repo_root>/.git` 锁定指向 `/run/wtfs/git-common/worktrees/<name>`——宿主磁盘上的 `<wt-N>/.git` 一字不改，沙箱内路径零冲突。
4. **宿主持久化 Quarantine + 退出后 SHA-1 校验归并**：
   沙箱内新增对象写入 `<store_root>/sandbox/<name>/objects`，引用变更写入私有副本 `<store_root>/sandbox/<name>/refs`。运行期间主仓 `.git/objects` 与 `.git/refs` 100% 零写入；沙箱退出后由宿主父进程在纯 Rust 中校验对象 SHA-1 完整性并以 `O_CREAT | O_EXCL`（绝不覆盖既有对象）归并，且**仅允许更新该 worktree 绑定的目标分支**，彻底封死篡改 `main` 分支与对象投毒。

---

## 2. Architecture & Lifecycle（总体架构与执行流水线）

```
宿主父进程: wtfs exec / wtfs try
  │
  ├─ 1. 前置锁与校验
  │     ├─ 持 flock(<store_root>/locks/exec-<name>.lock) 串行化同 worktree 执行与 GC/remove
  │     ├─ 纯 Rust 零信任校验 <wt-N>/.git 为常规文件且字节精确匹配预期 gitdir
  │     └─ 初始化 <store_root>/sandbox/<name>/{objects, refs, logs_refs, synthetic_files}
  │
  ├─ 2. 拉起单线程沙箱引导子进程: wtfs __sandbox-entry (经匿名管道传入 SandboxSpec JSON)
  │     │
  │     ├─ [引导进程] 记录宿主 uid/gid → unshare(NEWUSER | NEWNS | NEWPID | NEWIPC | NEWUTS [| NEWNET])
  │     ├─ [引导进程] 写入 /proc/self/{setgroups, uid_map, gid_map} (1:1 映射原 uid/gid)
  │     ├─ [引导进程] 若启用 NEWNET：ioctl(SIOCSIFFLAGS, IFF_UP) 拉起独立 lo (127.0.0.1)
  │     └─ [引导进程] fork() 进入新 PID Namespace
  │           │
  │           └─ [沙箱 PID 1 Init]
  │                ├─ prctl(PR_SET_PDEATHSIG, SIGKILL) + setsid() (防 TIOCSTI 终端注入)
  │                ├─ mount("/", MS_REC | MS_PRIVATE) 切断向宿主的挂载传播
  │                ├─ 在 staging tmpfs 组装新根视图：
  │                │    ├─ 系统只读层 (/usr, /bin, /lib*, /opt, /etc) + UsrMerge 软链还原
  │                │    ├─ 内核虚拟层 (新 /proc, 最小 /dev + devpts + shm, 私有 /tmp 与 /run)
  │                │    ├─ $HOME 空 tmpfs 遮蔽 + 工具链只读白名单 (~/.rustup, ~/.cargo 分层等)
  │                │    ├─ 同路径工作区: <wt-N> --bind(RW)--> <new_root>/<repo_root>
  │                │    └─ Git 隔离矩阵: /run/wtfs/git-common 白名单组装 + 单文件 RO 锁
  │                ├─ pivot_root(".", ".") + umount2(".", MNT_DETACH) 彻底剥离旧宿主机根
  │                ├─ 清零 UserNS 内全部 Linux Capabilities + prctl(PR_SET_NO_NEW_PRIVS, 1)
  │                ├─ [当 --net host 时] best-effort 启用 LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET 切断宿主抽象套接字
  │                └─ fork() + execvp(用户命令, PID 2)；PID 1 转发信号并收割孤儿直至退出
  │
  └─ 3. 宿主零信任收尾 (Harvest / Rollback)
        ├─ 再次纯 Rust 校验 <wt-N>/.git 未遭异常破坏
        ├─ [采纳模式] SHA-1 校验归并 sandbox/<name>/objects → 主仓 objects；CAS 更新绑定分支 ref
        ├─ [丢弃模式] 直接删除 sandbox/<name>/（wtfs try 默认/失败时连同临时 worktree 一并回滚）
        └─ 释放 exec-<name>.lock，透传退出码或输出 JSON 报告
```

### 2.1 Store 新增目录布局

在既有 `<store_root>/`（默认 `<repo>/.git/wtfs/`）下扩展 `sandbox/` 与对应执行锁：

```
<store_root>/
├─ locks/
│  ├─ template-<commit>.lock          # [既有]
│  ├─ worktree-<name>.lock            # [既有]
│  ├─ exec-<name>.lock                # [新增] 单 worktree 沙箱执行排他锁
│  └─ gc.lock                         # [既有]
├─ templates/                         # [既有]
└─ sandbox/
   └─ <name>/                         # 单次 wtfs exec 生命周期内的宿主持久化隔离区
      ├─ objects/                     # RW 挂载至沙箱 /run/wtfs/sandbox-objects
      ├─ refs/                        # 启动前从主仓复制，RW 挂载至 /run/wtfs/git-common/refs
      ├─ logs_refs/                   # 启动前按需初始化，RW 挂载至 /run/wtfs/git-common/logs/refs
      └─ ro/                          # 宿主生成的只读合成控制文件（供单文件 RO bind 锁定）
         ├─ dot_git                   # "gitdir: /run/wtfs/git-common/worktrees/<name>\n"
         ├─ gitdir                    # "<repo_root>/.git\n"
         ├─ commondir                 # "../..\n"
         └─ empty_file                # 空文件（用于锁死不存在的 config.worktree）
```

---

## 3. Detailed Module Design（分模块核心设计）

### 3.1 Workspace 依赖与模块划分

- **`Cargo.toml` 调整**：仅扩展既有 `rustix` 的 features（`["fs", "mount", "process", "thread", "net", "system"]`），**不新增任何外部 crate**，`Cargo.lock` 零新增包。
- **`crates/wtfs/src/` 新增模块**：
  - `sandbox/mod.rs`：对外 API（`sandbox_detect`、`sandbox_exec`、`sandbox_try`）、锁协调与生命周期编排；
  - `sandbox/ns_init.rs`：`__sandbox-entry` 单线程命名空间创建、UID/GID 映射、`lo` 网卡激活、PID 1 信号转发与进程收割、Capability 全清零；
  - `sandbox/rootfs.rs`：新根挂载树拼装、保留挂载标志的只读重挂载（`bind_mount_ro`）、`$HOME` 工具链白名单、`<repo_root>` 同路径挂载与 `/run/wtfs` Git 矩阵组装、`pivot_root`；
  - `sandbox/quarantine.rs`：`<wt-N>/.git` 纯 Rust 零信任校验、隔离对象 SHA-1 校验与无覆盖迁移、受限分支引用 CAS 提升（Promote）。

### 3.2 `rootfs.rs`：挂载组装与内核边界细节

1. **非特权 UserNS 下的只读 Bind Mount 规范（防 `EPERM` 关键约束）**：
   Linux 内核在 `unshare(CLONE_NEWUSER)` 内禁止清除继承自宿主挂载点的 `MS_NOSUID` / `MS_NODEV` / `MS_NOEXEC` 标志，且单次 `mount(MS_BIND | MS_RDONLY)` 不会使挂载点只读。必须封装统一的 `bind_mount_ro(src, dst)`：
   - 第一步：`mount(src, dst, MS_BIND | MS_REC)`；
   - 第二步：`statvfs(dst)` 读取现有 `ST_NOSUID` / `ST_NODEV` / `ST_NOEXEC` / `ST_RELATIME` 等标志并映射回 `MountFlags`；
   - 第三步：`mount(None, dst, MS_BIND | MS_REMOUNT | existing_flags | MS_RDONLY)`。
   *注意*：对于需要锁死在其内部子路径之上的目录（如 `/run/wtfs/git-common/worktrees/<name>` 内部还要先挂三个 RO 单文件），遵循**先挂载内层只读单文件、或父目录保持 RW 而精确锁定敏感单文件**的顺序。

2. **系统层与 UsrMerge 兼容**：
   遍历 `["/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32", "/opt", "/etc"]`：
   - 若宿主路径是符号链接（如 Debian 13 UsrMerge 下 `/bin -> usr/bin`）：在 `new_root` 内 `read_link` + `symlink` 原样重建软链；
   - 若是真实目录：`mkdir_all` 后调用 `bind_mount_ro`。

3. **`$HOME` 遮蔽与工具链分层白名单（兼顾 Cargo 锁文件兼容与凭据防泄）**：
   - 将 `new_root/<HOME>` 挂载为空 `tmpfs`（默认彻底隐藏 `~/.ssh`、`~/.aws`、`~/.gnupg`、`~/.config`、`~/.git-credentials`、`~/.netrc` 及 `$HOME` 下所有其他代码仓库）；
   - **只读工具链白名单**（存在则 `bind_mount_ro`）：`~/.rustup`、`~/.local/bin`、`~/.local/share/mise`、`~/.local/share/uv`、`~/.mise`、`~/.nvm`、`~/.volta`、`~/.fnm`、`~/.bun`、`~/.deno`、`~/.pyenv`、`~/.gitconfig`；
   - **`~/.cargo` 特殊分层处理**：Cargo 即使在缓存命中或离线构建时仍会尝试以写模式打开 `~/.cargo/.package-cache` 加锁。因此 `new_root/<HOME>/.cargo` 保持在 `$HOME` 的可写 `tmpfs` 上，仅对宿主存在的 `~/.cargo/{bin,registry,git,config.toml,config}` 逐项执行 `bind_mount_ro`——既使 Cargo 建 `.package-cache` 零报错，又自动剥离了 `~/.cargo/credentials.toml` 发布令牌，同时保护宿主 `~/.cargo/bin` 不被篡改；
   - 支持通过 `--ro-bind <abs_path>` / `WTFS_SANDBOX_RO_PATHS` 追加自定义只读工具链路径。

4. **同路径工作区与 `/run/wtfs` Git 权限矩阵组装**：
   - 在 `new_root` 中创建 `<repo_root>` 空目录骨架，将宿主 `<wt-N>` 以 **RW** `bind-mount` 到 `new_root/<repo_root>`（保持底层 XFS 原始 `st_dev` 与 `st_ino` 不变，`DIRC` v2 index 100% 免重哈希）；
   - 将 `<store_root>/sandbox/<name>/ro/dot_git` 以 **单文件 `bind_mount_ro`** 覆盖挂载到 `new_root/<repo_root>/.git`（活跃挂载点在内核 VFS 层禁止 `unlink` 与 `rename`，彻底锁死工作区指针）；
   - 在 `new_root/run/wtfs/git-common/`（位于 `/run` `tmpfs` 上）按**严格白名单**挂载主仓元数据：
     - 从宿主 `<git_common_dir>` 只读挂载（存在则挂）：`HEAD`、`config`、`objects/`、`info/`、`packed-refs`、`shallow`、`lfs/`、`modules/`；
     - 创建空只读目录 `/run/wtfs/git-common/hooks`（默认屏蔽宿主钩子，防逃逸与外部副作用）；
     - **完全不挂载** `<git_common_dir>/wtfs`（模板池）与任何兄弟 `worktrees/<other>`；
     - 将 `<store_root>/sandbox/<name>/refs` 与 `logs_refs` 以 **RW** 挂载至 `/run/wtfs/git-common/refs` 与 `logs/refs`；
     - 将宿主 `<git_common_dir>/worktrees/<name>` 以 **RW** 挂载至 `/run/wtfs/git-common/worktrees/<name>`，随后在其上对 `commondir`、`gitdir`、`config.worktree`（宿主存在则挂宿主文件，不存在则挂 `ro/empty_file`）逐个执行**单文件 `bind_mount_ro`**；
     - 将 `<store_root>/sandbox/<name>/objects` 以 **RW** 挂载至 `/run/wtfs/sandbox-objects`。

5. **Capability 清零防卸载（关键加固点）**：
   若保留 UserNS 内的 `CAP_SYS_ADMIN` 进入用户命令，恶意负载可调用 `umount2` 卸掉沙箱内部刚挂上的单文件只读锁（如 `<repo_root>/.git` 或 `config.worktree`）。因此在 `pivot_root(".", ".")` + `umount2(".", MNT_DETACH)` 完成后、`execvp` 用户命令前，**必须通过 `capset` / `prctl(PR_CAPBSET_DROP)` 清空 UserNS 内的全部 capability 集合，并置 `PR_SET_NO_NEW_PRIVS = 1`**，使挂载表对沙箱负载 100% 不可逆。

### 3.3 `quarantine.rs`：零信任校验与对象/引用安全归并

1. **宿主侧 `<wt-N>/.git` 纯 Rust 预检（同时加固现有 `worktree.rs`）**：
   提取公共函数 `verify_worktree_dot_git(wt_path, git_common_dir, name)`：
   - 使用 `fs::symlink_metadata` 确认 `<wt-N>/.git` 是常规文件（拒绝符号链接与目录，上限读取 4KiB 防大文件 DoS）；
   - 解析 `gitdir: <target>` 文本，规范化后必须精确等于 `<git_common_dir>/worktrees/<name>`；
   - 同步用该纯 Rust 预检加固 `worktree.rs::is_registered_cow_worktree`（在调用任何 `git -C <wt>` 子进程前先做纯字节校验）。

2. **Quarantine 对象归并（`promote_quarantine_objects`）**：
   - 扫描 `<store_root>/sandbox/<name>/objects`：
     - **松散对象（`[0-9a-f]{2}/[0-9a-f]{38}`）**：读取 zlib 解压后的字节流（或经受控 `git --git-dir=... cat-file` / `zlib` 校验；为保持零新增依赖，可直接对隔离目录调用一次环境隔离的 `git --git-dir=/empty -c ... fsck` 或 `git index-pack` 校验，更简洁的方案是：以主仓 `objects` 为 `GIT_ALTERNATE_OBJECT_DIRECTORIES`、隔离目录为 `GIT_OBJECT_DIRECTORY` 运行 `git fsck --no-dangling --connectivity-only` 校验对象格式完整性，再逐个将松散对象以硬链接 `fs::hard_link(src, dst)` 迁入 `<git_common_dir>/objects/xx/yyyy...`——`hard_link` 在目标已存在时天然返回 `AlreadyExists` 绝不覆盖主仓既有对象，且同分区零拷贝！）；
     - **Pack 文件（`pack/pack-*.pack`）**：若沙箱内命令生成了 pack，先执行 `git index-pack --verify` 校验通过后再以不覆盖模式迁入。

3. **受限分支引用提升（`promote_worktree_ref`）**：
   - 读取 `<git_common_dir>/worktrees/<name>/HEAD`：
     - 若为 detached HEAD（40 位十六进制 commit sha）：在对象归并后用 `git cat-file -e <sha>^{commit}` 确认 commit 有效即可，不触碰主仓任何 `refs/heads/*`；
     - 若为符号引用 `ref: refs/heads/<branch>`：
       1. 校验 `<branch>` 与沙箱启动前记录的该 worktree 绑定分支**逐字一致**（若沙箱篡改了 `<wt_gitdir>/HEAD` 指向 `refs/heads/main`，拒绝提升并恢复原 `HEAD`！）；
       2. 读取 `sandbox/<name>/refs/heads/<branch>` 中的 `<new_sha>`；若与启动前 `<old_sha>` 不同，验证 `<new_sha>^{commit}` 存在后，在宿主侧执行原子 CAS：`git update-ref refs/heads/<branch> <new_sha> <old_sha>`；
       3. `sandbox/<name>/refs/` 下其他任何分支（如 `main`、tags）的改动全部丢弃。

### 3.4 CLI 子命令扩展契约（`cli.rs`）

保持现有 9 个子命令（`detect`、`worktree-add`、`worktree-remove`、`worktree-status`、`status`、`gc`、`template`、`mount`、`unmount`）参数与 JSON 输出 **100% 向后兼容**，新增以下入口：

1. **`wtfs sandbox-detect [--repo <path>] [--json]`**：
   只读实测当前宿主环境的主力档沙箱能力（派生单线程探针子进程实测 `unshare(NEWUSER|NEWNS|NEWPID|NEWNET)` + `pivot_root` 最小闭环并立即退出），退出码恒 0，返回 JSON：
   `{"supported": true|false, "reason": null|"userns-disabled"|"mount-denied"|"netns-denied"|..., "net_ns": true|false, "pid_ns": true|false, ...}`。

2. **`wtfs exec`（在已有 CoW worktree 中受控执行命令）**：
   ```bash
   wtfs exec [--repo <repo>] --name <wt-N> \
     [--net host|loopback|none] \     # 默认 host（通外网开箱即用；可通过 WTFS_SANDBOX_NET 全局覆盖）
     [--offline] \                    # --net loopback 的语义短别名（断外网 + 独立 127.0.0.1 回环）
     [--cwd <rel_dir>] \              # 沙箱内工作子目录（相对 <repo_root>）
     [--env <KEY=VAL>]... \           # 显式注入环境变量
     [--ro-bind <abs_path>]... \      # 额外只读挂载工具链路径
     [--timeout-secs <secs>] \        # 超时强杀整棵 PID NS 进程树
     [--no-promote-git] \             # 退出后不归并 Quarantine 对象与分支 ref
     [--json] \
     -- <command> [args...]
   ```
   - 文本模式：直接透传子进程 `stdout`/`stderr`，并以子进程退出码退出（信号终止为 `128 + sig`，超时返回专用错误码）；
   - `--json` 模式：捕获输出并打印结构化执行摘要（`exit_code`、`timed_out`、`duration_ms`、`promoted_objects`、`updated_branch`、`stdout`、`stderr`）。

3. **`wtfs try`（一键事务型投机执行：建临时 CoW 树 → 沙箱试跑 → 事务收尾）**：
   ```bash
   wtfs try [--repo <repo>] [--base <ref>] \
     [--branch <b> [--create-branch]] \
     [--keep] \                       # 跑完保留临时 worktree（默认不传 --branch 时自动销毁）
     [--net host|loopback|none] \     # 默认 host；支持 WTFS_SANDBOX_NET 覆盖
     [--offline] \                    # --net loopback 短别名
     [--timeout-secs <secs>] \
     [--json] \
     -- <command> [args...]
   ```
   - **默认无 `--branch`（纯试跑验证）**：自动创建 `.tower/worktrees/wt-try-<pid>-<seq>` → 预热缓存并进同路径沙箱运行 `<command>` → 汇总变更摘要后自动彻底清理 worktree 与 Quarantine，主仓零痕迹；
   - **指定 `--branch <b> --create-branch`（成功才落盘的事务分支）**：仅当 `<command>` 以退出码 `0` 成功结束时才归并对象、提交/保留分支（或按 `--keep` 保留 worktree）；一旦命令非零退出或超时，自动触发原子回滚（删 worktree、删新建分支、丢弃 Quarantine 对象）。

4. **`wtfs __sandbox-entry`（`#[command(hide = true)]` 内部单线程入口）**：
   仅由父进程通过匿名管道传入配置调用，不对外暴露文档。

---

## 4. Milestones & Verification（里程碑与验证计划）

### 4.1 实施里程碑

| 阶段 | 交付内容 | 完成判据 |
|---|---|---|
| **S1：单线程 Namespace 引导与 `pivot_root` 根组装** | `rustix` features 扩展、`ns_init.rs`（`unshare` + 1:1 UID/GID 映射 + `lo` 拉起 + PID 1 收割 + `setsid` + Capabilities 全清零）、`rootfs.rs` 基础系统层与 `$HOME` 白名单、`wtfs sandbox-detect` | `sandbox-detect` 在本机返回 `supported: true`；沙箱内访问 `~/.ssh` 与兄弟目录报 `ENOENT`；沙箱内双 `fork` 后台进程在主命令退出瞬间 100% 消失；两并发沙箱同时绑定 `127.0.0.1:<同端口>` 均成功 |
| **S2：同路径挂载与 `.git` Quarantine 安全闭环** | `<wt-N>` → `<repo_root>` 同路径挂载、`/run/wtfs/git-common` 白名单组装与单文件 RO 锁、`quarantine.rs`（纯 Rust `.git` 预检、对象 `hard_link` 无覆盖归并、绑定分支 CAS 提升）、加固 `worktree.rs` | 沙箱内 `pwd` 等于 `<repo_root>` 且 `git status` 零重哈希；预热的 `.venv` 硬编码主仓路径 shebang 在沙箱内命中 CoW 副本而非宿主主仓；沙箱内 `git add/commit` 退出后宿主可见提交；篡改 `.git` / `config` / `config.worktree` / `main` 分支全部被拦截或丢弃 |
| **S3：`wtfs exec` / `wtfs try` CLI 与超时事务回滚** | `cli.rs` 接入 `exec` 与 `try`、`exec-<name>.lock` 并发互斥、`--timeout-secs` 整树强杀、`wtfs try` 失败零残留事务回滚、`--json` 契约 | 超时测试不留孤儿孙进程；`wtfs try --branch feat/x --create-branch -- false` 失败后主仓零目录、零分支、零新增松散对象残留 |
| **S4：GC 联动、性能基准与端到端验收** | `gc.rs` 清理崩溃遗留的 `<store_root>/sandbox/<orphan>`（避开持 `exec-<name>.lock` 的活跃任务）；端到端延迟与增量构建缓存命中率实测 | 实测沙箱额外启动开销 `< 30ms`；对比“同路径沙箱 `cargo check`”与“偏移路径 `.tower/worktrees/wt-N` `cargo check`”，验证 workspace 本地 crate 指纹无需重编 |

### 4.2 安全与正确性必测矩阵（自动化集成测试）

在 `crates/wtfs/tests/sandbox_e2e.rs` 中固化以下对抗性回归用例：

1. **防逃逸与视野隔离测试**：
   - 沙箱内读取宿主主仓独有未提交文件、兄弟 `wt-2` 文件、模拟 `$HOME/.ssh/id_rsa`、`/run/user/<uid>/bus`、宿主 `/tmp` 哨兵文件 → 全部 `ENOENT`。
2. **防挂载卸载对抗测试（Capability Drop 验证）**：
   - 沙箱内调用 `umount <repo_root>/.git` 或 `umount /run/wtfs/git-common/config` → 返回 `EPERM`；
   - 沙箱内尝试 `unlink` 或 `rename` 覆盖 `<repo_root>/.git` 与 `config.worktree` → 返回 `EBUSY` / `EROFS`。
3. **Git Quarantine 防污染与防越权测试**：
   - 沙箱内执行 `git checkout -B main && git commit --allow-empty -m hijack` → 沙箱内看似成功，退出后宿主 `main` 分支 commit 纹丝不动，且原绑定分支不受污染；
   - 沙箱内创建大量未提交垃圾松散对象后 `wtfs try -- false` 失败退出 → 宿主 `<repo>/.git/objects` 文件数零增长。
4. **同路径构建缓存保活实测**：
   - 主仓生成含绝对路径 shebang（`#!/<repo_root>/.venv/bin/...`）或 Cargo 增量 `target/` 产物 → `wtfs exec` 内直接运行脚本确认落点为 `<wt-N>` 副本（修改里面文件不影响宿主主仓 `.venv`），Cargo 增量 `cargo check -v` 零本地 crate `Compiling` 重编。
5. **孤儿进程树与并发端口隔离实测**：
   - 沙箱内启动脱离会话的后台 `sleep 300` 子孙进程后主脚本立即退出 → `wtfs exec` 返回瞬间宿主 `/proc` 中无该进程存活；
   - 两个 `wtfs exec --offline`（`--net loopback`）线程并发在各自沙箱绑定同一固定端口 `127.0.0.1:18923` 通信 → 100% 并发通过无冲突。

---

## 5. Key Assumptions & Defaults（默认策略约定）

1. **默认网络策略为 `host`（通外网开箱即用，支持 `--offline` 与环境变量全局收紧）**：
   - 日常开发与 Coding Agent 构建测试高频依赖拉包（`cargo` / `npm` / `uv`）与外部测试接口，而高敏凭据（`~/.ssh`、`~/.aws`、`~/.cargo/credentials.toml`）及其他代码仓已在 `$HOME` `tmpfs` 层彻底隐藏（`ENOENT`），文件路径型 IPC（`/run/user/<uid>/bus`、`/tmp/tmux-*`）亦已由 `pivot_root` 物理断联；
   - 因此默认采用 `--net host`（并在 Linux `6.12+` 上 best-effort 启用 `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET` 顺手掐断跨沙箱抽象套接字）；
   - 多路并发防端口冲突或高危脚本离线试跑时，显式传 `--offline`（等价 `--net loopback`：断外网 + 独立 `127.0.0.1` 回环）或 `--net none`；自动化评测集群可通过环境变量 `WTFS_SANDBOX_NET=loopback|none|host` 一键切换全局默认策略。
2. **默认屏蔽仓库 Git Hooks**：沙箱内 `/run/wtfs/git-common/hooks` 默认为空只读目录，避免宿主配置的外部通知/GPG/SSH 类 hook 在断网隔离环境中报错或引发意外副作用。
3. **主仓本身无需 `.tower` 目录即可使用 `wtfs try`**：对于普通开发者日常调用 `wtfs try`，若 `<repo>/.tower/worktrees` 尚不存在则按需自动创建（或在 `<store_root>/try-worktrees/` 下托管临时树），但 `wtfs detect` 仍严格维持只读不建目录的既有契约。
