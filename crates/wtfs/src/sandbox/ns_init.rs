//! 单线程沙箱引导子进程（`wtfs __sandbox-entry`，主力档计划 §2/§3.1）。
//!
//! 绝不触碰 `rayon` 等多线程池，确保 Linux `unshare(CLONE_NEWUSER)` 在纯净单线程
//! 进程内调用成功；负责：
//! - `--probe`：零磁盘写入的只读能力探针，输出 [`SandboxDetectReport`] JSON；
//! - `--spec-fd <fd>`：读取 [`SandboxSpec`]，创建 User/Mount/PID/IPC/UTS/(Net)
//!   Namespace，1:1 映射 UID/GID，按需拉起独立 `lo`，`fork()` 进入 PID 1 完成
//!   `rootfs::setup_rootfs` + `pivot_root` + 全 Capabilities 清零 + `NO_NEW_PRIVS` +
//!   best-effort `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET`，随后派生 PID 2 执行目标命令。

use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{self, Read};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicI32, Ordering};

use crate::error::{Result, WtfsError};
use crate::sandbox::rootfs;
use crate::sandbox::{
    NetworkMode, SANDBOX_GIT_COMMON_DIR, SANDBOX_OBJECTS_DIR, SandboxDetectReport, SandboxSpec,
};

/// 沙箱内 PID 1 转发信号时记录的 PID 2 子进程号（0 表示尚未启动或已结束）。
static TARGET_CHILD_PID: AtomicI32 = AtomicI32::new(0);

/// 外层 `__sandbox-entry` 转发信号时记录的 PID 1 子进程号。
static OUTER_INIT_PID: AtomicI32 = AtomicI32::new(0);

/// Linux `capset(2)` V3 魔数（`_LINUX_CAPABILITY_VERSION_3`）。
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

/// Linux Landlock ABI v6：`LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET`。
const LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;

/// 需要从沙箱环境中彻底剥离的宿主 IPC / 会话变量前缀或全名。
const STRIPPED_ENV_KEYS: &[&str] = &[
    "DBUS_SESSION_BUS_ADDRESS",
    "DBUS_SYSTEM_BUS_ADDRESS",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GPG_AGENT_INFO",
    "TMUX",
    "TMUX_PANE",
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
];

#[repr(C)]
struct CapUserHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapUserData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

#[repr(C)]
struct LandlockRulesetAttrV6 {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

/// `wtfs __sandbox-entry` 入口函数：根据参数分派探针或执行流程，直接以目标退出码结束进程。
pub fn run_entry(probe: bool, spec_fd: Option<i32>) -> Result<()> {
    if probe {
        let report = run_probe_single_threaded();
        println!(
            "{}",
            serde_json::to_string(&report)
                .map_err(|err| WtfsError::SandboxFailed(format!("序列化探针报告失败: {err}")))?
        );
        return Ok(());
    }

    let fd = spec_fd.ok_or_else(|| {
        WtfsError::SandboxFailed("__sandbox-entry 必须指定 --probe 或 --spec-fd <fd>".into())
    })?;
    let spec = read_and_close_spec_fd(fd)?;
    let code = exec_sandboxed(&spec)?;
    std::process::exit(code);
}

fn read_and_close_spec_fd(fd: i32) -> Result<SandboxSpec> {
    if fd < 3 {
        return Err(WtfsError::SandboxFailed(format!(
            "非法 --spec-fd: {fd}（必须 >= 3）"
        )));
    }
    // SAFETY: 父进程通过 pre_exec 将管道读端 dup2 至 fd（且仅由本单线程入口消费一次）。
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    let mut raw = Vec::new();
    file.read_to_end(&mut raw).map_err(|err| {
        WtfsError::SandboxFailed(format!("读取沙箱配置管道 fd {fd} 失败: {err}"))
    })?;
    drop(file);
    serde_json::from_slice(&raw)
        .map_err(|err| WtfsError::SandboxFailed(format!("解析 SandboxSpec JSON 失败: {err}")))
}

/// 纯净单线程探针：不写宿主磁盘，逐项实测 UserNS / MountNS / PIDNS / NetNS / pivot_root / Landlock v6。
fn run_probe_single_threaded() -> SandboxDetectReport {
    let mut report = SandboxDetectReport {
        supported: false,
        reason: None,
        user_ns: false,
        mount_ns: false,
        pid_ns: false,
        net_ns: false,
        pivot_root: false,
        abstract_unix_scope: probe_landlock_abstract_unix_scope(),
    };

    let uid = rustix::process::getuid().as_raw();
    let gid = rustix::process::getgid().as_raw();

    // 1. 探测 User Namespace。
    if let Err(err) = unshare_flags(libc::CLONE_NEWUSER) {
        report.reason = Some(classify_unshare_errno("userns", err));
        return report;
    }
    if let Err(err) = write_uid_gid_maps(uid, gid) {
        report.reason = Some(format!("uid-map-failed: {err}"));
        return report;
    }
    report.user_ns = true;

    // 2. 探测 Mount Namespace。
    if let Err(err) = unshare_flags(libc::CLONE_NEWNS) {
        report.reason = Some(classify_unshare_errno("mountns", err));
        return report;
    }
    report.mount_ns = true;

    // 3. 探测 Net Namespace（不阻断默认 --net host，但记录是否可用供 --offline 参考）。
    if unshare_flags(libc::CLONE_NEWNET).is_ok() && bring_up_loopback().is_ok() {
        report.net_ns = true;
    }

    // 4. 探测 PID Namespace + 内存 tmpfs pivot_root。
    if let Err(err) = unshare_flags(libc::CLONE_NEWPID) {
        report.reason = Some(classify_unshare_errno("pidns", err));
        return report;
    }

    // SAFETY: 当前进程为纯净单线程，fork 后子进程进入新 PID NS 测试 mount proc + pivot_root。
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        report.reason = Some(format!("fork-failed: {}", io::Error::last_os_error()));
        return report;
    }
    if pid == 0 {
        let code = match rootfs::probe_pivot_root_in_memory() {
            Ok(()) => 0,
            Err(_) => 2,
        };
        // SAFETY: 探针子进程直接 _exit，不刷父进程 stdio 缓冲。
        unsafe { libc::_exit(code) };
    }

    let mut status: libc::c_int = 0;
    // SAFETY: 等待刚 fork 的探针子进程。
    let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
    if waited == pid && libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
        report.pid_ns = true;
        report.pivot_root = true;
        report.supported = true;
    } else {
        report.pid_ns = true;
        report.reason = Some("pivot-root-denied".into());
    }
    report
}

fn classify_unshare_errno(kind: &str, err: io::Error) -> String {
    match err.raw_os_error() {
        Some(libc::EPERM) | Some(libc::EACCES) | Some(libc::ENOSYS) => {
            format!("{kind}-disabled")
        }
        _ => format!("{kind}-failed: {err}"),
    }
}

/// 完整主力档沙箱执行流程：返回目标命令的退出码（信号终止按 `128 + sig` 编码）。
fn exec_sandboxed(spec: &SandboxSpec) -> Result<i32> {
    if spec.command.is_empty() {
        return Err(WtfsError::SandboxFailed("沙箱命令不能为空".into()));
    }

    let uid = rustix::process::getuid().as_raw();
    let gid = rustix::process::getgid().as_raw();

    let mut ns_flags =
        libc::CLONE_NEWUSER | libc::CLONE_NEWNS | libc::CLONE_NEWPID | libc::CLONE_NEWIPC | libc::CLONE_NEWUTS;
    if spec.net_mode != NetworkMode::Host {
        ns_flags |= libc::CLONE_NEWNET;
    }
    unshare_flags(ns_flags).map_err(|err| {
        let hint = match err.raw_os_error() {
            Some(libc::EPERM) | Some(libc::EACCES) | Some(libc::ENOSYS) => {
                "当前环境禁止非特权 User/Mount/PID Namespace（如受限容器或 AppArmor 策略）"
            }
            _ => "unshare 创建命名空间失败",
        };
        WtfsError::SandboxUnsupported(format!("{hint}: {err}"))
    })?;

    write_uid_gid_maps(uid, gid)?;

    if spec.net_mode == NetworkMode::Loopback {
        bring_up_loopback()?;
    }

    // 在新 UTS 命名空间内设置隔离主机名（best-effort）。
    let hostname = b"wtfs-sandbox";
    // SAFETY: 指针与长度有效。
    let _ = unsafe { libc::sethostname(hostname.as_ptr().cast(), hostname.len()) };

    // fork 进入新的 PID Namespace：子进程即沙箱 PID 1。
    // SAFETY: 当前进程为纯净单线程。
    let init_pid = unsafe { libc::fork() };
    if init_pid < 0 {
        return Err(WtfsError::SandboxFailed(format!(
            "fork 沙箱 PID 1 失败: {}",
            io::Error::last_os_error()
        )));
    }

    if init_pid == 0 {
        // 子进程（PID 1）：出错时将原因打印到 stderr 并 _exit(126)。
        let code = match run_sandbox_pid1(spec, uid) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("wtfs sandbox init error: {err}");
                126
            }
        };
        // SAFETY: PID 1 退出时由内核原子 SIGKILL 命名空间内全部残余进程。
        unsafe { libc::_exit(code) };
    }

    // 外层引导进程：转发 SIGTERM/SIGINT 给沙箱 PID 1，阻塞等待其结束。
    OUTER_INIT_PID.store(init_pid, Ordering::SeqCst);
    install_signal_forwarder(forward_to_outer_init);

    let exit_code = wait_for_pid_exit(init_pid)?;
    OUTER_INIT_PID.store(0, Ordering::SeqCst);
    Ok(exit_code)
}

/// 沙箱内 PID 1：完成 `rootfs` + `pivot_root` + 降权，派生 PID 2 执行目标命令并收割孤儿。
fn run_sandbox_pid1(spec: &SandboxSpec, uid: u32) -> Result<i32> {
    // 1. 绑定父进程死亡信号：宿主父进程被强杀或超时崩溃时，PID 1 立即被 SIGKILL，
    //    进而由内核原子销毁整个 PID Namespace 内的全部子孙进程。
    // SAFETY: 标准 Linux prctl。
    let _ = unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) };

    // 2. 脱离宿主机控制终端会话，彻底阻断 TIOCSTI 终端按键注入。
    // SAFETY: 刚 fork 的进程不是进程组长，setsid 必然成功。
    let _ = unsafe { libc::setsid() };

    // 3. 组装根文件系统并执行 pivot_root(".", ".") + umount2(".", MNT_DETACH)。
    rootfs::setup_rootfs(spec, uid)?;

    // 4. 清空 UserNS 内全部 Linux Capabilities，并设 PR_SET_NO_NEW_PRIVS=1，
    //    杜绝沙箱负载利用虚拟 CAP_SYS_ADMIN 卸载只读挂载锁。
    drop_all_capabilities()?;
    // SAFETY: 标准 Linux prctl。
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(WtfsError::SandboxFailed(format!(
            "prctl(PR_SET_NO_NEW_PRIVS) 失败: {}",
            io::Error::last_os_error()
        )));
    }

    // 5. 当 --net host 时，在 Linux 6.12+ 上 best-effort 启用
    //    LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET 掐断跨沙箱抽象套接字。
    if spec.net_mode == NetworkMode::Host {
        let _ = apply_landlock_abstract_unix_scope();
    }

    // 6. 派生 PID 2 执行用户命令，PID 1 负责转发信号、收割孤儿并在 PID 2 退出时立即退出。
    // SAFETY: 单线程 PID 1 fork PID 2。
    let child_pid = unsafe { libc::fork() };
    if child_pid < 0 {
        return Err(WtfsError::SandboxFailed(format!(
            "PID 1 fork 目标命令失败: {}",
            io::Error::last_os_error()
        )));
    }

    if child_pid == 0 {
        exec_target_command(spec, uid);
    }

    TARGET_CHILD_PID.store(child_pid, Ordering::SeqCst);
    install_signal_forwarder(forward_to_target_child);

    // 循环收割所有子孙进程，直到 PID 2（目标命令）退出为止。
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: PID 1 循环 waitpid(-1) 收割所有退出子进程。
        let waited = unsafe { libc::waitpid(-1, &mut status, 0) };
        if waited < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(WtfsError::SandboxFailed(format!("PID 1 waitpid 失败: {err}")));
        }
        if waited == child_pid {
            TARGET_CHILD_PID.store(0, Ordering::SeqCst);
            return Ok(status_to_exit_code(status));
        }
    }
}

/// PID 2：清洗环境变量并 `execvp` 执行目标命令（永不返回）。
fn exec_target_command(spec: &SandboxSpec, uid: u32) -> ! {
    // 若非交互式调用，将 stdin 重定向至 /dev/null。
    if !spec.inherit_stdin {
        let dev_null = c"/dev/null";
        // SAFETY: 打开 /dev/null 并 dup2 至 stdin。
        let fd = unsafe { libc::open(dev_null.as_ptr(), libc::O_RDONLY) };
        if fd >= 0 && fd != libc::STDIN_FILENO {
            unsafe {
                libc::dup2(fd, libc::STDIN_FILENO);
                libc::close(fd);
            }
        }
    }

    // 清洗宿主机敏感 IPC 与全部既有 GIT_* 环境变量。
    let keys_to_remove: Vec<_> = std::env::vars_os()
        .filter_map(|(k, _)| {
            let bytes = k.as_bytes();
            let is_git = bytes.starts_with(b"GIT_");
            let is_vscode = bytes.starts_with(b"VSCODE_IPC_HOOK");
            let is_stripped = STRIPPED_ENV_KEYS
                .iter()
                .any(|name| name.as_bytes() == bytes);
            if is_git || is_vscode || is_stripped {
                Some(k)
            } else {
                None
            }
        })
        .collect();
    for key in keys_to_remove {
        // SAFETY: PID 2 为单线程进程，修改自身环境无数据竞争。
        unsafe { std::env::remove_var(key) };
    }

    // 注入受控 Quarantine Git 环境、临时目录与 XDG 运行目录。
    let controlled = [
        ("GIT_OBJECT_DIRECTORY", SANDBOX_OBJECTS_DIR.to_owned()),
        (
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            format!("{SANDBOX_GIT_COMMON_DIR}/objects"),
        ),
        ("GIT_TERMINAL_PROMPT", "0".to_owned()),
        ("GIT_CONFIG_COUNT", "2".to_owned()),
        ("GIT_CONFIG_KEY_0", "gc.auto".to_owned()),
        ("GIT_CONFIG_VALUE_0", "0".to_owned()),
        ("GIT_CONFIG_KEY_1", "maintenance.auto".to_owned()),
        ("GIT_CONFIG_VALUE_1", "false".to_owned()),
        ("TMPDIR", "/tmp".to_owned()),
        ("XDG_RUNTIME_DIR", format!("/run/user/{uid}")),
        ("PWD", spec.sandbox_cwd.display().to_string()),
    ];
    for (k, v) in controlled {
        // SAFETY: 单线程 PID 2。
        unsafe { std::env::set_var(k, v) };
    }

    // 用户显式 --env 覆盖。
    for (k, v) in &spec.extra_env {
        // SAFETY: 单线程 PID 2。
        unsafe { std::env::set_var(k, v) };
    }

    let c_args: Vec<CString> = match spec
        .command
        .iter()
        .map(|arg| CString::new(OsStr::new(arg).as_bytes()))
        .collect()
    {
        Ok(args) => args,
        Err(err) => {
            eprintln!("wtfs sandbox: 命令参数含 NUL 字节: {err}");
            unsafe { libc::_exit(126) };
        }
    };
    let mut ptrs: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(std::ptr::null());

    // SAFETY: `ptrs` 以空指针结尾，`c_args` 存活至 execvp 替换进程映像。
    unsafe {
        libc::execvp(ptrs[0], ptrs.as_ptr());
    }
    let err = io::Error::last_os_error();
    let code = if err.raw_os_error() == Some(libc::ENOENT) {
        127
    } else {
        126
    };
    eprintln!("wtfs sandbox: exec '{}' 失败: {err}", spec.command[0]);
    // SAFETY: execvp 失败直接 _exit。
    unsafe { libc::_exit(code) };
}

fn unshare_flags(flags: libc::c_int) -> io::Result<()> {
    // SAFETY: 单线程进程调用标准 Linux unshare(2)。
    let rc = unsafe { libc::unshare(flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn write_uid_gid_maps(uid: u32, gid: u32) -> Result<()> {
    // 必须先写 setgroups="deny"，内核才允许非特权进程写 gid_map。
    if let Err(err) = fs::write("/proc/self/setgroups", b"deny") {
        if err.kind() != io::ErrorKind::NotFound {
            return Err(WtfsError::SandboxFailed(format!(
                "写入 /proc/self/setgroups 失败: {err}"
            )));
        }
    }
    fs::write("/proc/self/uid_map", format!("{uid} {uid} 1\n"))
        .map_err(|err| WtfsError::SandboxFailed(format!("写入 /proc/self/uid_map 失败: {err}")))?;
    fs::write("/proc/self/gid_map", format!("{gid} {gid} 1\n"))
        .map_err(|err| WtfsError::SandboxFailed(format!("写入 /proc/self/gid_map 失败: {err}")))?;
    Ok(())
}

/// 在新 `CLONE_NEWNET` 命名空间内通过 `SIOCGIFFLAGS`/`SIOCSIFFLAGS` 拉起 `lo` 网卡（`127.0.0.1`）。
fn bring_up_loopback() -> Result<()> {
    // SAFETY: 创建临时 AF_INET SOCK_DGRAM 套接字用于 ioctl 配置 lo 标志。
    let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if sock < 0 {
        return Err(WtfsError::SandboxFailed(format!(
            "创建 netns 套接字失败: {}",
            io::Error::last_os_error()
        )));
    }

    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    ifr.ifr_name[0] = b'l' as libc::c_char;
    ifr.ifr_name[1] = b'o' as libc::c_char;

    // SAFETY: ifr 已清零并填入 "lo\0"。
    let rc_get = unsafe { libc::ioctl(sock, libc::SIOCGIFFLAGS, &mut ifr) };
    if rc_get != 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(sock) };
        return Err(WtfsError::SandboxFailed(format!(
            "ioctl(SIOCGIFFLAGS, lo) 失败: {err}"
        )));
    }
    unsafe {
        ifr.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
    }
    let rc_set = unsafe { libc::ioctl(sock, libc::SIOCSIFFLAGS, &mut ifr) };
    let set_err = if rc_set != 0 {
        Some(io::Error::last_os_error())
    } else {
        None
    };
    unsafe { libc::close(sock) };

    if let Some(err) = set_err {
        return Err(WtfsError::SandboxFailed(format!(
            "ioctl(SIOCSIFFLAGS, lo, IFF_UP) 失败: {err}"
        )));
    }
    Ok(())
}

/// 清空当前进程在 UserNS 内的 bounding / ambient / effective / permitted / inheritable 全部能力。
fn drop_all_capabilities() -> Result<()> {
    for cap in 0..=63_i32 {
        // SAFETY: PR_CAPBSET_DROP 逐位清空 bounding set；超出 CAP_LAST_CAP 返回 EINVAL 忽略。
        let rc = unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINVAL) {
                break;
            }
        }
    }
    // SAFETY: 清空 ambient capability 集合。
    let _ = unsafe {
        libc::prctl(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong,
            0,
            0,
            0,
        )
    };

    let mut hdr = CapUserHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let data = [CapUserData::default(); 2];
    // SAFETY: V3 capset 接收 2 个 CapUserData 元素。
    let rc = unsafe { libc::syscall(libc::SYS_capset, &mut hdr as *mut _, data.as_ptr()) };
    if rc != 0 {
        return Err(WtfsError::SandboxFailed(format!(
            "capset 清空 capabilities 失败: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

/// 探测内核是否支持 Linux 6.12+ Landlock ABI v6 的 `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET`。
fn probe_landlock_abstract_unix_scope() -> bool {
    let attr = LandlockRulesetAttrV6 {
        handled_access_fs: 0,
        handled_access_net: 0,
        scoped: LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET,
    };
    // SAFETY: 只创建并立即关闭 ruleset fd，不限制当前进程。
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const _,
            std::mem::size_of::<LandlockRulesetAttrV6>(),
            0u32,
        )
    };
    if fd >= 0 {
        unsafe { libc::close(fd as libc::c_int) };
        true
    } else {
        false
    }
}

/// 在 `--net host` 模式下 best-effort 启用 Landlock ABI v6 抽象套接字作用域隔离，
/// 掐断沙箱连接宿主机 Abstract Unix Socket 的通道（低版本内核不支持时静默返回 Ok(false)）。
fn apply_landlock_abstract_unix_scope() -> bool {
    let attr = LandlockRulesetAttrV6 {
        handled_access_fs: 0,
        handled_access_net: 0,
        scoped: LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET,
    };
    // SAFETY: 已在前置步骤设置 PR_SET_NO_NEW_PRIVS=1，满足 landlock_restrict_self 要求。
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const _,
            std::mem::size_of::<LandlockRulesetAttrV6>(),
            0u32,
        )
    };
    if fd < 0 {
        return false;
    }
    let rc = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, fd as libc::c_int, 0u32) };
    unsafe { libc::close(fd as libc::c_int) };
    rc == 0
}

fn wait_for_pid_exit(pid: libc::pid_t) -> Result<i32> {
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: 等待直接子进程退出。
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        if waited < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(WtfsError::SandboxFailed(format!("waitpid 失败: {err}")));
        }
        return Ok(status_to_exit_code(status));
    }
}

fn status_to_exit_code(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

fn install_signal_forwarder(handler: extern "C" fn(libc::c_int)) {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: 注册仅做原子读 + kill 的 async-signal-safe 信号处理器。
        unsafe {
            libc::signal(sig, handler as *const () as libc::sighandler_t);
        }
    }
}

extern "C" fn forward_to_target_child(sig: libc::c_int) {
    let pid = TARGET_CHILD_PID.load(Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: kill(2) 为 async-signal-safe。
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

extern "C" fn forward_to_outer_init(sig: libc::c_int) {
    let pid = OUTER_INIT_PID.load(Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: kill(2) 为 async-signal-safe。
        unsafe {
            libc::kill(pid, sig);
        }
    }
}
