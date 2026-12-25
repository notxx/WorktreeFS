//! 沙箱根文件系统组装与 `pivot_root` 切换（主力档计划 §3.2）。
//!
//! 仅在纯净单线程的 `wtfs __sandbox-entry` PID 1 子进程中调用：
//! 1. 将宿主挂载传播设为 `MS_REC | MS_PRIVATE`，避免任何挂载泄露回宿主机；
//! 2. 在 `spec.sandbox_dir/mnt` 上挂载全新内存 `tmpfs` 作为 staging 新根；
//! 3. 按最小权限白名单组装：
//!    - 系统只读层（`/usr`、`/bin`、`/sbin`、`/lib*`、`/opt`、`/etc`，兼容 UsrMerge 软链）；
//!    - 内核虚拟层（全新 `/proc`、最小 `/dev` + `devpts` + `/dev/shm`、私有 `/tmp` 与 `/run`）；
//!    - `$HOME` 空 `tmpfs` 遮蔽 + 只读工具链白名单（`~/.cargo` 分层保留 `.package-cache` 可写且过滤 `credentials*`）；
//!    - 同路径工作区：`<wt-N>` → `<repo_root>`（RW，保活 `.venv`/Cargo/CMake 绝对路径缓存）；
//!    - 单文件 RO 锁：`<repo_root>/.git` → `ro/dot_git`（内核 VFS 禁 `unlink`/`rename`）；
//!    - `/run/wtfs/git-common` 严格白名单与 `/run/wtfs/sandbox-objects` 隔离对象目录；
//! 4. `pivot_root(".", ".")` + `umount2(".", MNT_DETACH)` 彻底剥离宿主机旧根。

use std::ffi::{CString, OsStr};
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use rustix::fs::StatVfsMountFlags;
use rustix::mount::{MountFlags, MountPropagationFlags, UnmountFlags};

use crate::error::{Result, WtfsError};
use crate::sandbox::{NetworkMode, SANDBOX_GIT_COMMON_DIR, SANDBOX_OBJECTS_DIR, SandboxSpec};

/// 默认只读挂载的宿主机系统顶层目录（兼容 Debian 13 UsrMerge 软链与非 UsrMerge 布局）。
const SYSTEM_TOP_ENTRIES: &[&str] = &[
    "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32", "/opt", "/etc",
];

/// 最小 `/dev` 设备节点列表（按 RW bind-mount 透传，供进程读写 `/dev/null`、`/dev/tty` 等）。
const MINIMAL_DEV_NODES: &[&str] = &["null", "zero", "full", "random", "urandom", "tty"];

/// `$HOME` 下默认只读放行的工具链子目录（其余含 `~/.ssh`、`~/.aws` 及其他代码仓一律不可见）。
const HOME_RO_TOOLCHAINS: &[&str] = &[
    ".rustup",
    ".local/bin",
    ".local/share/mise",
    ".local/share/uv",
    ".mise",
    ".nvm",
    ".volta",
    ".fnm",
    ".bun",
    ".deno",
    ".pyenv",
    ".gitconfig",
];

/// `~/.cargo` 分层白名单：仅只读挂载下列条目，自动过滤 `credentials` / `credentials.toml`，
/// 同时 `~/.cargo` 目录自身留在 `$HOME` 可写 `tmpfs` 上供 Cargo 创建 `.package-cache`。
const CARGO_RO_ENTRIES: &[&str] = &["bin", "registry", "git", "config.toml", "config"];

/// `<git_common_dir>` 下只读白名单文件。
const GIT_COMMON_RO_FILES: &[&str] = &["HEAD", "config", "packed-refs", "shallow"];

/// `<git_common_dir>` 下只读白名单目录。
const GIT_COMMON_RO_DIRS: &[&str] = &["objects", "info", "lfs", "modules"];

/// 在新 Mount + PID Namespace 的 PID 1 进程中完成根视图组装并切换至 `pivot_root`。
pub fn setup_rootfs(spec: &SandboxSpec, uid: u32) -> Result<()> {
    // 1. 切断向宿主机的挂载事件传播。
    rustix::mount::mount_change("/", MountPropagationFlags::REC | MountPropagationFlags::PRIVATE)
        .map_err(|err| sandbox_mount_err("mount_change / MS_PRIVATE", err))?;

    // 2. 在 staging 目录挂载全新内存 tmpfs 作为 new_root（确保是独立挂载点，满足 pivot_root 约束）。
    let stage = spec.sandbox_dir.join("mnt");
    fs::create_dir_all(&stage)?;
    mount_tmpfs(&stage, "mode=0755")?;

    // 3. 系统只读层（/usr, /bin, /lib*, /opt, /etc）。
    mount_system_dirs(&stage)?;

    // 4. 内核虚拟层：/proc、/dev、/tmp、/var/tmp、/run。
    mount_proc(&stage)?;
    mount_dev(&stage)?;
    mount_tmp_and_run(&stage, uid)?;

    // 若 --net host 且 /etc/resolv.conf 软链指向 /run/...（如 systemd-resolved），
    // 只读透传该单一解析文件，保证外网 DNS 正常且不暴露 /run/user/<uid>/bus。
    if spec.net_mode == NetworkMode::Host {
        preserve_resolv_conf_under_run(&stage);
    }

    // 5. $HOME 空 tmpfs 遮蔽 + 工具链白名单（含 ~/.cargo 分层）。
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        if home.is_absolute() && home != Path::new("/") {
            mount_home_overlay(&stage, &home)?;
        }
    }

    // 6. 用户显式追加的 --ro-bind 路径（避开系统关键前缀）。
    for extra in &spec.extra_ro_binds {
        if !extra.is_absolute() || is_reserved_mount_path(extra) {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(extra) {
            let dst = stage_path(&stage, extra)?;
            if meta.is_dir() {
                fs::create_dir_all(&dst)?;
                bind_mount_ro(extra, &dst, false)?;
            } else if meta.is_file() {
                bind_mount_ro(extra, &dst, true)?;
            }
        }
    }

    // 7. 同路径工作区挂载：<wt-N> -> <new_root>/<repo_root>（RW），
    //    随后将 <repo_root>/.git 以单文件 RO bind 锁定。
    let stage_repo = stage_path(&stage, &spec.repo_root)?;
    fs::create_dir_all(&stage_repo)?;
    bind_mount_rw(&spec.wt_path, &stage_repo, false)?;
    let ro_dir = spec.sandbox_dir.join("ro");
    bind_mount_ro(&ro_dir.join("dot_git"), &stage_repo.join(".git"), true)?;

    // 8. 组装 /run/wtfs/git-common 严格白名单与 /run/wtfs/sandbox-objects。
    mount_git_isolation(&stage, spec)?;

    // 9. pivot_root(".", ".") + umount2(".", MNT_DETACH) 彻底剥离宿主机旧根。
    pivot_and_detach(&stage)?;

    // 10. 切入沙箱内工作目录（默认即 <repo_root>）。
    std::env::set_current_dir(&spec.sandbox_cwd).map_err(|err| {
        WtfsError::SandboxFailed(format!(
            "沙箱内切入工作目录 {} 失败: {err}",
            spec.sandbox_cwd.display()
        ))
    })?;
    Ok(())
}

/// 轻量探针专用：`mount_change(PRIVATE)` + 独立 `tmpfs` + `pivot_root(".", ".")` + `MNT_DETACH`，
/// 零磁盘写入验证内核是否允许完整的主力档挂载与切根闭环。
pub fn probe_pivot_root_in_memory() -> Result<()> {
    rustix::mount::mount_change("/", MountPropagationFlags::REC | MountPropagationFlags::PRIVATE)
        .map_err(|err| sandbox_mount_err("probe mount_change PRIVATE", err))?;

    // 用宿主机已存在的 /tmp 作为挂载锚点（新 mount ns 内挂载 tmpfs 不会在宿主留下任何痕迹）。
    let anchor = Path::new("/tmp");
    mount_tmpfs(anchor, "mode=0755")?;
    let proc_dst = anchor.join("proc");
    fs::create_dir_all(&proc_dst)?;
    rustix::mount::mount(
        "proc",
        &proc_dst,
        "proc",
        MountFlags::NOSUID | MountFlags::NOEXEC | MountFlags::NODEV,
        None::<&std::ffi::CStr>,
    )
    .map_err(|err| sandbox_mount_err("probe mount proc", err))?;

    pivot_and_detach(anchor)?;
    Ok(())
}

fn mount_system_dirs(stage: &Path) -> Result<()> {
    for raw in SYSTEM_TOP_ENTRIES {
        let host = Path::new(raw);
        let Ok(meta) = fs::symlink_metadata(host) else {
            continue;
        };
        let dst = stage_path(stage, host)?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(host)?;
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            symlink(&target, &dst)?;
        } else if meta.is_dir() {
            fs::create_dir_all(&dst)?;
            bind_mount_ro(host, &dst, false)?;
        }
    }
    Ok(())
}

fn mount_proc(stage: &Path) -> Result<()> {
    let dst = stage.join("proc");
    fs::create_dir_all(&dst)?;
    rustix::mount::mount(
        "proc",
        &dst,
        "proc",
        MountFlags::NOSUID | MountFlags::NOEXEC | MountFlags::NODEV,
        None::<&std::ffi::CStr>,
    )
    .map_err(|err| sandbox_mount_err("mount /proc", err))?;
    Ok(())
}

fn mount_dev(stage: &Path) -> Result<()> {
    let dev = stage.join("dev");
    fs::create_dir_all(&dev)?;
    mount_tmpfs(&dev, "mode=0755")?;

    for node in MINIMAL_DEV_NODES {
        let src = Path::new("/dev").join(node);
        if fs::symlink_metadata(&src).is_err() {
            continue;
        }
        let dst = dev.join(node);
        bind_mount_rw(&src, &dst, true)?;
    }

    // 标准 fd 软链。
    let _ = symlink("/proc/self/fd", dev.join("fd"));
    let _ = symlink("/proc/self/fd/0", dev.join("stdin"));
    let _ = symlink("/proc/self/fd/1", dev.join("stdout"));
    let _ = symlink("/proc/self/fd/2", dev.join("stderr"));

    // /dev/shm 独立 tmpfs。
    let shm = dev.join("shm");
    fs::create_dir_all(&shm)?;
    mount_tmpfs(&shm, "mode=1777")?;

    // /dev/pts（best-effort，供测试框架分配伪终端；不支持时静默跳过）。
    let pts = dev.join("pts");
    fs::create_dir_all(&pts)?;
    let opts = CString::new("newinstance,ptmxmode=0666,mode=0620").expect("无 NUL");
    if rustix::mount::mount(
        "devpts",
        &pts,
        "devpts",
        MountFlags::NOSUID | MountFlags::NOEXEC,
        Some(opts.as_c_str()),
    )
    .is_ok()
    {
        let _ = symlink("pts/ptmx", dev.join("ptmx"));
    }
    Ok(())
}

fn mount_tmp_and_run(stage: &Path, uid: u32) -> Result<()> {
    let tmp = stage.join("tmp");
    fs::create_dir_all(&tmp)?;
    mount_tmpfs(&tmp, "mode=1777")?;

    let var_tmp = stage.join("var/tmp");
    fs::create_dir_all(&var_tmp)?;
    mount_tmpfs(&var_tmp, "mode=1777")?;

    let run = stage.join("run");
    fs::create_dir_all(&run)?;
    mount_tmpfs(&run, "mode=0755")?;

    let xdg_runtime = run.join("user").join(uid.to_string());
    fs::create_dir_all(&xdg_runtime)?;
    let _ = fs::set_permissions(&xdg_runtime, fs::Permissions::from_mode(0o700));
    Ok(())
}

fn preserve_resolv_conf_under_run(stage: &Path) {
    let Ok(canon) = fs::canonicalize("/etc/resolv.conf") else {
        return;
    };
    if !canon.starts_with("/run/") || !canon.is_file() {
        return;
    }
    if let Ok(dst) = stage_path(stage, &canon) {
        let _ = bind_mount_ro(&canon, &dst, true);
    }
}

fn mount_home_overlay(stage: &Path, home: &Path) -> Result<()> {
    let stage_home = stage_path(stage, home)?;
    fs::create_dir_all(&stage_home)?;
    mount_tmpfs(&stage_home, "mode=0755")?;

    for rel in HOME_RO_TOOLCHAINS {
        let src = home.join(rel);
        let Ok(meta) = fs::symlink_metadata(&src) else {
            continue;
        };
        let dst = stage_home.join(rel);
        if meta.is_dir() {
            fs::create_dir_all(&dst)?;
            bind_mount_ro(&src, &dst, false)?;
        } else if meta.is_file() {
            bind_mount_ro(&src, &dst, true)?;
        } else if meta.file_type().is_symlink() {
            if let Ok(canon) = fs::canonicalize(&src) {
                if canon.is_dir() {
                    fs::create_dir_all(&dst)?;
                    bind_mount_ro(&canon, &dst, false)?;
                } else if canon.is_file() {
                    bind_mount_ro(&canon, &dst, true)?;
                }
            }
        }
    }

    // ~/.cargo 特殊分层：目录自身留在可写 tmpfs，逐项只读挂载 bin/registry/git/config*，
    // 自动过滤 credentials / credentials.toml。
    let host_cargo = home.join(".cargo");
    if host_cargo.is_dir() {
        let stage_cargo = stage_home.join(".cargo");
        fs::create_dir_all(&stage_cargo)?;
        for item in CARGO_RO_ENTRIES {
            let src = host_cargo.join(item);
            let Ok(meta) = fs::symlink_metadata(&src) else {
                continue;
            };
            let dst = stage_cargo.join(item);
            if meta.is_dir() {
                fs::create_dir_all(&dst)?;
                bind_mount_ro(&src, &dst, false)?;
            } else if meta.is_file() {
                bind_mount_ro(&src, &dst, true)?;
            }
        }
    }
    Ok(())
}

fn mount_git_isolation(stage: &Path, spec: &SandboxSpec) -> Result<()> {
    let gc = stage_path(stage, Path::new(SANDBOX_GIT_COMMON_DIR))?;
    fs::create_dir_all(&gc)?;

    // 1. 只读白名单文件（HEAD/config/packed-refs/shallow）。
    for file in GIT_COMMON_RO_FILES {
        let src = spec.git_common_dir.join(file);
        if src.is_file() {
            bind_mount_ro(&src, &gc.join(file), true)?;
        }
    }

    // 2. 只读白名单目录（objects/info/lfs/modules）。
    for dir in GIT_COMMON_RO_DIRS {
        let src = spec.git_common_dir.join(dir);
        if src.is_dir() {
            let dst = gc.join(dir);
            fs::create_dir_all(&dst)?;
            bind_mount_ro(&src, &dst, false)?;
        }
    }

    // 3. 空只读 hooks 目录（屏蔽主仓钩子，防止外部副作用或逃逸）。
    let hooks_dst = gc.join("hooks");
    fs::create_dir_all(&hooks_dst)?;
    let ro_empty_dir = spec.sandbox_dir.join("ro").join("empty_dir");
    bind_mount_ro(&ro_empty_dir, &hooks_dst, false)?;

    // 4. 私有可写 refs 与 logs/refs（宿主侧启动前已从主仓复制，退出后受控归并）。
    let refs_dst = gc.join("refs");
    fs::create_dir_all(&refs_dst)?;
    bind_mount_rw(&spec.sandbox_dir.join("refs"), &refs_dst, false)?;

    let logs_refs_dst = gc.join("logs").join("refs");
    fs::create_dir_all(&logs_refs_dst)?;
    bind_mount_rw(&spec.sandbox_dir.join("logs_refs"), &logs_refs_dst, false)?;

    // 5. Worktree 私有管理目录（RW），再锁定 3 个控制文件为单文件 RO 挂载点。
    let wt_dst = gc.join("worktrees").join(&spec.wt_name);
    fs::create_dir_all(&wt_dst)?;
    bind_mount_rw(&spec.wt_gitdir, &wt_dst, false)?;

    let ro_dir = spec.sandbox_dir.join("ro");
    bind_mount_ro(&ro_dir.join("commondir"), &wt_dst.join("commondir"), true)?;
    bind_mount_ro(&ro_dir.join("gitdir"), &wt_dst.join("gitdir"), true)?;
    let host_wt_cfg = spec.wt_gitdir.join("config.worktree");
    let cfg_src = if host_wt_cfg.is_file() && !spec.created_config_worktree_sentinel {
        host_wt_cfg
    } else {
        ro_dir.join("empty_file")
    };
    bind_mount_ro(&cfg_src, &wt_dst.join("config.worktree"), true)?;

    // 6. Quarantine 隔离对象库（RW），配合 GIT_OBJECT_DIRECTORY 承接沙箱内新增对象。
    let obj_dst = stage_path(stage, Path::new(SANDBOX_OBJECTS_DIR))?;
    fs::create_dir_all(&obj_dst)?;
    bind_mount_rw(&spec.sandbox_dir.join("objects"), &obj_dst, false)?;

    Ok(())
}

fn pivot_and_detach(new_root: &Path) -> Result<()> {
    std::env::set_current_dir(new_root).map_err(|err| {
        WtfsError::SandboxFailed(format!("chdir {} 失败: {err}", new_root.display()))
    })?;
    let dot = c".";
    // SAFETY: 传入静态 C 字符串 "."，调用标准 Linux SYS_pivot_root。
    let rc = unsafe { libc::syscall(libc::SYS_pivot_root, dot.as_ptr(), dot.as_ptr()) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        return Err(WtfsError::SandboxFailed(format!(
            "pivot_root(\".\", \".\") 失败: {err}"
        )));
    }
    rustix::mount::unmount(".", UnmountFlags::DETACH)
        .map_err(|err| sandbox_mount_err("umount2(\".\", MNT_DETACH)", err))?;
    Ok(())
}

fn mount_tmpfs(dst: &Path, opts: &str) -> Result<()> {
    let data = CString::new(opts).expect("tmpfs 选项无 NUL");
    rustix::mount::mount(
        "tmpfs",
        dst,
        "tmpfs",
        MountFlags::NOSUID | MountFlags::NODEV,
        Some(data.as_c_str()),
    )
    .map_err(|err| sandbox_mount_err(&format!("mount tmpfs {}", dst.display()), err))
}

fn bind_mount_rw(src: &Path, dst: &Path, is_file: bool) -> Result<()> {
    if is_file {
        ensure_file_mountpoint(dst)?;
        rustix::mount::mount_bind(src, dst)
            .map_err(|err| sandbox_mount_err(&format!("bind(RW file) {}", dst.display()), err))?;
    } else {
        rustix::mount::mount_bind(src, dst)
            .map_err(|err| sandbox_mount_err(&format!("bind(RW dir) {}", dst.display()), err))?;
    }
    Ok(())
}

/// 在非特权 UserNS 下安全地将 `src` 以只读 bind-mount 挂到 `dst`：
/// 先 bind，再通过 `statvfs` 采集既有只读/安全标志并叠加 `MS_RDONLY` 执行 remount，
/// 避免内核因清除继承的 `nosuid`/`nodev`/`noexec` 返回 `EPERM`。
fn bind_mount_ro(src: &Path, dst: &Path, is_file: bool) -> Result<()> {
    if is_file {
        ensure_file_mountpoint(dst)?;
        rustix::mount::mount_bind(src, dst)
            .map_err(|err| sandbox_mount_err(&format!("bind(RO file) {}", dst.display()), err))?;
    } else {
        rustix::mount::mount_bind_recursive(src, dst)
            .map_err(|err| sandbox_mount_err(&format!("rbind(RO dir) {}", dst.display()), err))?;
    }
    remount_ro(dst)
}

fn remount_ro(dst: &Path) -> Result<()> {
    let st = rustix::fs::statvfs(dst)
        .map_err(|err| sandbox_mount_err(&format!("statvfs {}", dst.display()), err))?;
    let mut flags: libc::c_ulong =
        (libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY) as libc::c_ulong;
    if st.f_flag.contains(StatVfsMountFlags::NOSUID) {
        flags |= libc::MS_NOSUID as libc::c_ulong;
    }
    if st.f_flag.contains(StatVfsMountFlags::NODEV) {
        flags |= libc::MS_NODEV as libc::c_ulong;
    }
    if st.f_flag.contains(StatVfsMountFlags::NOEXEC) {
        flags |= libc::MS_NOEXEC as libc::c_ulong;
    }
    if st.f_flag.contains(StatVfsMountFlags::NOATIME) {
        flags |= libc::MS_NOATIME as libc::c_ulong;
    }
    if st.f_flag.contains(StatVfsMountFlags::NODIRATIME) {
        flags |= libc::MS_NODIRATIME as libc::c_ulong;
    }
    if st.f_flag.contains(StatVfsMountFlags::RELATIME) {
        flags |= libc::MS_RELATIME as libc::c_ulong;
    }

    let dst_c = path_to_cstring(dst)?;
    // SAFETY: `dst_c` 为有效 NUL 结尾路径，`source`/`fstype`/`data` 为空指针用于 REMOUNT。
    let rc = unsafe {
        libc::mount(
            std::ptr::null(),
            dst_c.as_ptr(),
            std::ptr::null(),
            flags,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        return Err(WtfsError::SandboxFailed(format!(
            "remount RO {} 失败: {err}",
            dst.display()
        )));
    }
    Ok(())
}

fn ensure_file_mountpoint(dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::symlink_metadata(dst).is_err() {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dst)?;
    }
    Ok(())
}

fn stage_path(stage: &Path, abs_path: &Path) -> Result<PathBuf> {
    let rel = abs_path.strip_prefix("/").map_err(|_| {
        WtfsError::SandboxFailed(format!("需要绝对路径，实际: {}", abs_path.display()))
    })?;
    Ok(stage.join(rel))
}

fn is_reserved_mount_path(path: &Path) -> bool {
    path == Path::new("/")
        || path.starts_with("/proc")
        || path.starts_with("/dev")
        || path.starts_with("/run/wtfs")
}

fn path_to_cstring(path: &Path) -> Result<CString> {
    let bytes = OsStr::as_bytes(path.as_os_str());
    CString::new(bytes).map_err(|_| {
        WtfsError::SandboxFailed(format!("路径含非法 NUL 字节: {}", path.display()))
    })
}

fn sandbox_mount_err(context: &str, err: rustix::io::Errno) -> WtfsError {
    WtfsError::SandboxFailed(format!("{context} 失败: {}", io::Error::from(err)))
}
