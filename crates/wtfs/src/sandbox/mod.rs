//! WorktreeFS 主力档沙箱（Linux Namespace + `pivot_root`）编排层（主力档计划 §2/§3）。
//!
//! 对外提供三条核心能力：
//! - [`sandbox_detect`]：派生单线程探针子进程只读实测 User/Mount/PID/Net NS 与 `pivot_root`；
//! - [`sandbox_exec`]：在既有 CoW worktree 上以同路径挂载 + `.git` Quarantine 隔离执行命令，
//!   并在退出后按策略执行 SHA-1 校验归并与绑定分支 CAS 提升；
//! - [`sandbox_try`]：一键事务型投机执行（建临时 CoW worktree → 沙箱试跑 → 按成败提交或零残留回滚）。

pub mod ns_init;
pub mod quarantine;
pub mod rootfs;

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{Result, WtfsError};
use crate::fs_ops::{self, FileLock};
use crate::git;
use crate::types::{LOCKS_DIR, SANDBOX_DIR};
use crate::worktree::{self, WorktreeAddOptions};

/// 沙箱内受控公共 Git 目录挂载路径（与 `<repo_root>/.git` 单文件指针分离，根除 `ENOTDIR`）。
pub const SANDBOX_GIT_COMMON_DIR: &str = "/run/wtfs/git-common";

/// 沙箱内 Quarantine 可写对象目录挂载路径（注入至 `GIT_OBJECT_DIRECTORY`）。
pub const SANDBOX_OBJECTS_DIR: &str = "/run/wtfs/sandbox-objects";

/// 网络策略全局环境变量（`host` | `loopback` | `offline` | `none`）。
pub const SANDBOX_NET_ENV: &str = "WTFS_SANDBOX_NET";

/// 附加只读透传路径环境变量（冒号分隔绝对路径）。
pub const SANDBOX_RO_PATHS_ENV: &str = "WTFS_SANDBOX_RO_PATHS";

/// `wtfs try` 进程内临时 worktree 唯一序号。
static TRY_SEQ: AtomicU64 = AtomicU64::new(0);

/// 沙箱轮询子进程退出的间隔。
const EXEC_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// 沙箱网络策略（主力档计划 §5）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    /// 默认：共享宿主网络（通外网开箱即用；Linux 6.12+ best-effort 掐断宿主 Abstract Unix Socket）。
    #[default]
    Host,
    /// `--offline` / `--net loopback`：断外网 + 独立 `127.0.0.1` 回环（防多路端口冲突与数据外泄）。
    Loopback,
    /// `--net none`：独立 NetNS 且不拉起 `lo`，彻底断绝一切网络通信。
    None,
}

impl NetworkMode {
    /// 解析字符串（`host` | `loopback` | `offline` | `none`，忽略大小写与空白）。
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "host" => Ok(Self::Host),
            "loopback" | "offline" => Ok(Self::Loopback),
            "none" => Ok(Self::None),
            other => Err(WtfsError::Other(format!(
                "非法网络模式 {other:?}（可选: host / loopback / none）"
            ))),
        }
    }

    /// 按优先级“显式 CLI 参数 > `WTFS_SANDBOX_NET` > 默认 `Host`”解析最终策略。
    pub fn resolve(explicit: Option<Self>, offline_flag: bool) -> Result<Self> {
        if offline_flag {
            if let Some(mode) = explicit {
                if mode != Self::Loopback {
                    return Err(WtfsError::Other(
                        "--offline 与非 loopback 的 --net 参数冲突".into(),
                    ));
                }
            }
            return Ok(Self::Loopback);
        }
        if let Some(mode) = explicit {
            return Ok(mode);
        }
        if let Ok(env_val) = std::env::var(SANDBOX_NET_ENV) {
            if !env_val.trim().is_empty() {
                return Self::parse(&env_val);
            }
        }
        Ok(Self::Host)
    }
}

/// 沙箱退出后的 Quarantine Git 归并策略。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PromotePolicy {
    /// 退出后总是执行 SHA-1 校验归并与绑定分支 CAS 更新（`wtfs exec` 默认）。
    #[default]
    Always,
    /// 仅当命令退出码为 0 且未超时时归并（`wtfs try --branch` 事务分支）。
    OnSuccess,
    /// 永不归并（`--no-promote-git` 或纯试跑 `wtfs try`）。
    Never,
}

/// `wtfs sandbox-detect` 探针报告。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SandboxDetectReport {
    pub supported: bool,
    pub reason: Option<String>,
    pub user_ns: bool,
    pub mount_ns: bool,
    pub pid_ns: bool,
    pub net_ns: bool,
    pub pivot_root: bool,
    pub abstract_unix_scope: bool,
}

/// 经匿名管道传给单线程 `wtfs __sandbox-entry` 的执行规格。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SandboxSpec {
    pub repo_root: PathBuf,
    pub wt_path: PathBuf,
    pub git_common_dir: PathBuf,
    pub wt_gitdir: PathBuf,
    pub wt_name: String,
    pub sandbox_dir: PathBuf,
    pub sandbox_cwd: PathBuf,
    pub net_mode: NetworkMode,
    pub extra_ro_binds: Vec<PathBuf>,
    pub extra_env: Vec<(String, String)>,
    pub command: Vec<String>,
    pub inherit_stdin: bool,
    pub created_config_worktree_sentinel: bool,
}

/// `sandbox_exec` 输入参数。
#[derive(Clone, Debug)]
pub struct SandboxExecOptions<'a> {
    pub repo_root: &'a Path,
    pub git_common_dir: &'a Path,
    pub store_root: &'a Path,
    pub name: &'a str,
    pub net_mode: NetworkMode,
    pub rel_cwd: Option<&'a Path>,
    pub extra_ro_binds: Vec<PathBuf>,
    pub extra_env: Vec<(String, String)>,
    pub command: Vec<String>,
    pub timeout: Option<Duration>,
    pub promote: PromotePolicy,
    /// `true` 时捕获 stdout/stderr 存入结果（供 `--json` / 测试）；`false` 时直接继承终端流式输出。
    pub capture_output: bool,
    pub inherit_stdin: bool,
}

/// `sandbox_exec` 执行结果。
#[derive(Clone, Debug, Serialize)]
pub struct SandboxExecResult {
    pub ok: bool,
    pub name: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub net_mode: NetworkMode,
    pub promoted_objects: u64,
    pub updated_branch: Option<String>,
    pub blocked_ref_mutations: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
}

/// `sandbox_try` 输入参数。
#[derive(Clone, Debug)]
pub struct SandboxTryOptions<'a> {
    pub repo_root: &'a Path,
    pub git_common_dir: &'a Path,
    pub store_root: &'a Path,
    pub base: &'a str,
    pub branch: Option<&'a str>,
    pub create_branch: bool,
    pub keep: bool,
    pub net_mode: NetworkMode,
    pub rel_cwd: Option<&'a Path>,
    pub extra_ro_binds: Vec<PathBuf>,
    pub extra_env: Vec<(String, String)>,
    pub command: Vec<String>,
    pub timeout: Option<Duration>,
    pub capture_output: bool,
    pub inherit_stdin: bool,
}

/// `sandbox_try` 事务执行结果。
#[derive(Clone, Debug, Serialize)]
pub struct SandboxTryResult {
    pub ok: bool,
    pub name: String,
    pub kept: bool,
    pub rolled_back: bool,
    pub branch: Option<String>,
    pub diff_stat: Option<String>,
    pub exec: SandboxExecResult,
}

/// 只读探测当前宿主机是否支持主力档沙箱（派生纯净单线程 `__sandbox-entry --probe`）。
pub fn sandbox_detect() -> SandboxDetectReport {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            return SandboxDetectReport {
                supported: false,
                reason: Some(format!("current-exe-unavailable: {err}")),
                user_ns: false,
                mount_ns: false,
                pid_ns: false,
                net_ns: false,
                pivot_root: false,
                abstract_unix_scope: false,
            };
        }
    };

    let mut cmd = Command::new(exe);
    cmd.args(["__sandbox-entry", "--probe"]);
    match git::run_command_with_timeout(cmd, Duration::from_secs(10)) {
        Ok(out) if out.success() => serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
            SandboxDetectReport {
                supported: false,
                reason: Some(format!("probe-parse-failed: {err}")),
                user_ns: false,
                mount_ns: false,
                pid_ns: false,
                net_ns: false,
                pivot_root: false,
                abstract_unix_scope: false,
            }
        }),
        Ok(out) => SandboxDetectReport {
            supported: false,
            reason: Some(format!(
                "probe-exited-{:?}: {}",
                out.code,
                String::from_utf8_lossy(&out.stderr).trim()
            )),
            user_ns: false,
            mount_ns: false,
            pid_ns: false,
            net_ns: false,
            pivot_root: false,
            abstract_unix_scope: false,
        },
        Err(err) => SandboxDetectReport {
            supported: false,
            reason: Some(format!("probe-failed: {err}")),
            user_ns: false,
            mount_ns: false,
            pid_ns: false,
            net_ns: false,
            pivot_root: false,
            abstract_unix_scope: false,
        },
    }
}

/// 在已注册的 CoW worktree（`<repo>/.tower/worktrees/<name>`）中以主力档沙箱执行命令。
pub fn sandbox_exec(options: &SandboxExecOptions<'_>) -> Result<SandboxExecResult> {
    fs_ops::ensure_valid_worktree_name(options.name)?;
    if options.command.is_empty() {
        return Err(WtfsError::Other("必须提供要在沙箱内执行的命令".into()));
    }

    let wt_path = options
        .repo_root
        .join(".tower")
        .join("worktrees")
        .join(options.name);
    if !wt_path.is_dir() {
        return Err(WtfsError::Other(format!(
            "worktree 目录不存在: {}",
            wt_path.display()
        )));
    }

    // 1. 持单 worktree 执行排他锁，防止与并发 exec 或 gc/remove 竞争。
    let _exec_lock = FileLock::acquire_exclusive(
        &options
            .store_root
            .join(LOCKS_DIR)
            .join(format!("exec-{}.lock", options.name)),
    )?;

    // 2. 纯 Rust 零信任校验 <wt>/.git 指针与双向注册（不调用 git -C <wt>）。
    let wt_gitdir = quarantine::verify_worktree_dot_git(&wt_path, options.git_common_dir)?;
    let initial_head = quarantine::read_initial_head_state(&wt_gitdir, options.git_common_dir)?;

    // 3. 校验沙箱内相对工作目录（防 ".." 穿越）。
    let sandbox_cwd = resolve_sandbox_cwd(options.repo_root, options.rel_cwd)?;

    // 4. 准备宿主机隔离区（RAII Drop 保证异常退出同样彻底清理）。
    let sandbox_dir = options.store_root.join(SANDBOX_DIR).join(options.name);
    let prepared = quarantine::prepare_sandbox_dir(
        &sandbox_dir,
        options.repo_root,
        options.git_common_dir,
        &wt_gitdir,
        options.name,
    )?;

    let mut extra_ro_binds = options.extra_ro_binds.clone();
    if let Ok(env_paths) = std::env::var(SANDBOX_RO_PATHS_ENV) {
        for raw in env_paths.split(':') {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                extra_ro_binds.push(PathBuf::from(trimmed));
            }
        }
    }

    let spec = SandboxSpec {
        repo_root: options.repo_root.to_path_buf(),
        wt_path: wt_path.clone(),
        git_common_dir: options.git_common_dir.to_path_buf(),
        wt_gitdir: wt_gitdir.clone(),
        wt_name: options.name.to_owned(),
        sandbox_dir: sandbox_dir.clone(),
        sandbox_cwd,
        net_mode: options.net_mode,
        extra_ro_binds,
        extra_env: options.extra_env.clone(),
        command: options.command.clone(),
        inherit_stdin: options.inherit_stdin,
        created_config_worktree_sentinel: prepared.created_config_worktree_sentinel,
    };

    // 5. 拉起纯净单线程 `wtfs __sandbox-entry --spec-fd 3` 执行命令。
    let started = Instant::now();
    let run = spawn_sandbox_entry(&spec, options.timeout, options.capture_output)?;
    let duration_ms = started.elapsed().as_millis() as u64;

    // 6. 退出后再次零信任校验工作区 .git 指针完整性。
    let _ = quarantine::verify_worktree_dot_git(&wt_path, options.git_common_dir)?;

    // 7. 按策略执行 Quarantine 归并。
    let should_promote = match options.promote {
        PromotePolicy::Always => !run.timed_out,
        PromotePolicy::OnSuccess => !run.timed_out && run.exit_code == Some(0),
        PromotePolicy::Never => false,
    };
    let promo = if should_promote {
        quarantine::promote_sandbox_git(
            &sandbox_dir,
            options.git_common_dir,
            &wt_gitdir,
            &initial_head,
        )?
    } else {
        quarantine::PromotionReport::default()
    };

    // 显式释放隔离区与哨兵文件（Drop 兜底）。
    drop(prepared);

    Ok(SandboxExecResult {
        ok: !run.timed_out && run.exit_code == Some(0),
        name: options.name.to_owned(),
        exit_code: run.exit_code,
        signal: run.signal,
        timed_out: run.timed_out,
        duration_ms,
        net_mode: options.net_mode,
        promoted_objects: promo.promoted_objects,
        updated_branch: promo.updated_branch,
        blocked_ref_mutations: promo.blocked_ref_mutations,
        stdout: run.stdout,
        stderr: run.stderr,
    })
}

/// 一键事务型投机执行：创建临时 CoW worktree → 沙箱试跑 → 按成败与 `--keep`/`--branch` 决定保留或零残留回滚。
pub fn sandbox_try(options: &SandboxTryOptions<'_>) -> Result<SandboxTryResult> {
    if options.command.is_empty() {
        return Err(WtfsError::Other("必须提供要在沙箱内试跑的命令".into()));
    }
    let seq = TRY_SEQ.fetch_add(1, Ordering::Relaxed);
    let wt_name = format!("wt-try-{}-{seq}", std::process::id());

    let add_opts = WorktreeAddOptions {
        repo_root: options.repo_root,
        git_common_dir: options.git_common_dir,
        store_root: options.store_root,
        name: &wt_name,
        base: options.base,
        branch: options.branch,
        create_branch: options.create_branch,
    };
    let added = worktree::worktree_add(&add_opts)?;
    let wt_path = added.path.clone();

    // 是否以“成功才保留分支/对象”的事务语义运行。
    let promote = if options.keep {
        PromotePolicy::Always
    } else if options.branch.is_some() {
        PromotePolicy::OnSuccess
    } else {
        PromotePolicy::Never
    };

    let exec_opts = SandboxExecOptions {
        repo_root: options.repo_root,
        git_common_dir: options.git_common_dir,
        store_root: options.store_root,
        name: &wt_name,
        net_mode: options.net_mode,
        rel_cwd: options.rel_cwd,
        extra_ro_binds: options.extra_ro_binds.clone(),
        extra_env: options.extra_env.clone(),
        command: options.command.clone(),
        timeout: options.timeout,
        promote,
        capture_output: options.capture_output,
        inherit_stdin: options.inherit_stdin,
    };

    let exec_res = sandbox_exec(&exec_opts);
    let exec = match exec_res {
        Ok(res) => res,
        Err(err) => {
            rollback_try_worktree(
                options.repo_root,
                &wt_name,
                options.branch,
                options.create_branch,
            );
            return Err(err);
        }
    };

    // 在销毁前采集工作区 diff 摘要（经显式 --git-dir / --work-tree，零信任工作区 .git 指针）。
    let diff_stat = collect_diff_stat_safe(options.git_common_dir, &wt_path);

    let keep_worktree = options.keep;
    let keep_branch = options.branch.is_some() && (options.keep || exec.ok);
    let rolled_back = !keep_worktree && !keep_branch;

    if !keep_worktree {
        let _ = worktree::worktree_remove(options.repo_root, &wt_name);
        if options.create_branch && !keep_branch {
            if let Some(branch) = options.branch {
                let _ = git::git_run(
                    &["branch", "-D", branch],
                    Some(options.repo_root),
                    git::DEFAULT_GIT_TIMEOUT,
                );
            }
        }
    }

    Ok(SandboxTryResult {
        ok: exec.ok,
        name: wt_name,
        kept: keep_worktree,
        rolled_back,
        branch: if keep_branch {
            options.branch.map(str::to_owned)
        } else {
            None
        },
        diff_stat,
        exec,
    })
}

fn rollback_try_worktree(
    repo_root: &Path,
    wt_name: &str,
    branch: Option<&str>,
    create_branch: bool,
) {
    let _ = worktree::worktree_remove(repo_root, wt_name);
    if create_branch {
        if let Some(branch) = branch {
            let _ = git::git_run(
                &["branch", "-D", branch],
                Some(repo_root),
                git::DEFAULT_GIT_TIMEOUT,
            );
        }
    }
}

fn collect_diff_stat_safe(git_common_dir: &Path, wt_path: &Path) -> Option<String> {
    let wt_gitdir = quarantine::verify_worktree_dot_git(wt_path, git_common_dir).ok()?;
    let mut cmd = git::git_command();
    cmd.arg("--git-dir")
        .arg(&wt_gitdir)
        .arg("--work-tree")
        .arg(wt_path)
        .args(["status", "--short"]);
    let out = git::run_command_with_timeout(cmd, Duration::from_secs(10)).ok()?;
    if !out.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if text.is_empty() { None } else { Some(text) }
}

fn resolve_sandbox_cwd(repo_root: &Path, rel_cwd: Option<&Path>) -> Result<PathBuf> {
    let Some(rel) = rel_cwd else {
        return Ok(repo_root.to_path_buf());
    };
    if rel.is_absolute() {
        return Err(WtfsError::Other(format!(
            "--cwd 必须是相对仓库根的路径: {}",
            rel.display()
        )));
    }
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => {
                return Err(WtfsError::Other(format!(
                    "--cwd 禁止包含路径穿越组件: {}",
                    rel.display()
                )));
            }
        }
    }
    Ok(repo_root.join(clean))
}

struct EntryRunOutput {
    exit_code: Option<i32>,
    signal: Option<i32>,
    timed_out: bool,
    stdout: Option<String>,
    stderr: Option<String>,
}

/// 通过匿名管道（fd 3）将 `SandboxSpec` JSON 传给 `wtfs __sandbox-entry` 并监控退出/超时。
fn spawn_sandbox_entry(
    spec: &SandboxSpec,
    timeout: Option<Duration>,
    capture_output: bool,
) -> Result<EntryRunOutput> {
    let exe = std::env::current_exe()
        .map_err(|err| WtfsError::SandboxFailed(format!("无法定位当前 wtfs 可执行文件: {err}")))?;
    let spec_bytes = serde_json::to_vec(spec)
        .map_err(|err| WtfsError::SandboxFailed(format!("序列化 SandboxSpec 失败: {err}")))?;

    let (read_fd, write_fd) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
        .map_err(|err| WtfsError::SandboxFailed(format!("创建配置管道失败: {err}")))?;
    let read_raw = read_fd.as_raw_fd();

    let mut cmd = Command::new(exe);
    cmd.args(["__sandbox-entry", "--spec-fd", "3"]);
    if spec.inherit_stdin {
        cmd.stdin(Stdio::inherit());
    } else {
        cmd.stdin(Stdio::null());
    }
    if capture_output {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    }

    // SAFETY: pre_exec 仅调用 async-signal-safe 的 POSIX dup2 / fcntl，
    // 将管道读端映射至 fd 3 并清除 FD_CLOEXEC，不涉及堆分配或锁。
    unsafe {
        cmd.pre_exec(move || {
            if read_raw != 3 && libc::dup2(read_raw, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| WtfsError::SandboxFailed(format!("启动 __sandbox-entry 失败: {err}")))?;

    // 父进程关闭读端，向写端写入配置 JSON 后立即关闭写端触发子进程 EOF。
    drop(read_fd);
    let mut writer: std::fs::File = write_fd.into();
    writer
        .write_all(&spec_bytes)
        .map_err(|err| WtfsError::SandboxFailed(format!("写入沙箱配置管道失败: {err}")))?;
    drop(writer);

    // 捕获模式：独立线程并发排空 stdout/stderr，防 64KiB pipe 写满死锁。
    let mut io_receivers = None;
    if capture_output {
        let mut out_pipe = child.stdout.take().expect("stdout piped");
        let mut err_pipe = child.stderr.take().expect("stderr piped");
        let (out_tx, out_rx) = mpsc::channel();
        let (err_tx, err_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out_pipe.read_to_end(&mut buf);
            let _ = out_tx.send(buf);
        });
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err_pipe.read_to_end(&mut buf);
            let _ = err_tx.send(buf);
        });
        io_receivers = Some((out_rx, err_rx));
    }

    let started = Instant::now();
    let mut timed_out = false;
    let status = if let Some(limit) = timeout {
        loop {
            match child.try_wait()? {
                Some(status) => break status,
                None => {
                    if started.elapsed() >= limit {
                        timed_out = true;
                        let _ = child.kill();
                        break child.wait()?;
                    }
                    thread::sleep(EXEC_POLL_INTERVAL);
                }
            }
        }
    } else {
        child.wait()?
    };

    let (stdout, stderr) = if let Some((out_rx, err_rx)) = io_receivers {
        let drain_wait = Duration::from_secs(2);
        let out_bytes = out_rx.recv_timeout(drain_wait).unwrap_or_default();
        let err_bytes = err_rx.recv_timeout(drain_wait).unwrap_or_default();
        (
            Some(String::from_utf8_lossy(&out_bytes).into_owned()),
            Some(String::from_utf8_lossy(&err_bytes).into_owned()),
        )
    } else {
        (None, None)
    };

    Ok(EntryRunOutput {
        exit_code: status.code(),
        signal: status.signal(),
        timed_out,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_mode_parse_and_resolve_precedence() {
        assert_eq!(NetworkMode::parse("host").unwrap(), NetworkMode::Host);
        assert_eq!(
            NetworkMode::parse("LOOPBACK").unwrap(),
            NetworkMode::Loopback
        );
        assert_eq!(
            NetworkMode::parse("offline").unwrap(),
            NetworkMode::Loopback
        );
        assert_eq!(NetworkMode::parse("none").unwrap(), NetworkMode::None);
        assert!(NetworkMode::parse("invalid").is_err());

        // --offline 与显式 --net host 冲突应报错。
        assert!(NetworkMode::resolve(Some(NetworkMode::Host), true).is_err());
        assert_eq!(
            NetworkMode::resolve(None, true).unwrap(),
            NetworkMode::Loopback
        );
        assert_eq!(
            NetworkMode::resolve(Some(NetworkMode::None), false).unwrap(),
            NetworkMode::None
        );
    }

    #[test]
    fn resolve_sandbox_cwd_rejects_traversal_and_absolute() {
        let repo = Path::new("/home/user/repo");
        assert_eq!(resolve_sandbox_cwd(repo, None).unwrap(), repo);
        assert_eq!(
            resolve_sandbox_cwd(repo, Some(Path::new("crates/wtfs"))).unwrap(),
            Path::new("/home/user/repo/crates/wtfs")
        );
        assert!(resolve_sandbox_cwd(repo, Some(Path::new("../escape"))).is_err());
        assert!(resolve_sandbox_cwd(repo, Some(Path::new("/etc"))).is_err());
    }
}
