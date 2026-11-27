//! 子进程构造辅助：受控 git 命令、限时执行与跨进程文件锁。

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// git 预检（`--version` + `rev-parse --git-dir`）单条命令的超时。
const PREFLIGHT_GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// [`run_command_with_timeout`] 的子进程存活轮询间隔。
const COMMAND_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// [`FileLock::acquire_timeout`] 的重试退避。
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// git 默认超时；长操作（模板 checkout、`worktree add`）可显式传更长时长。
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// 必须从父进程环境剥离的 `GIT_*` 变量：daemon/CLI 可能从已设置 `GIT_DIR`
/// 的外壳或 git hook 里拉起，继承值会让所有 git 调用指向错误仓库。
const GIT_ENV_KEYS: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

/// 构造一个不弹控制台窗口的子进程命令。
///
/// daemon 以 `DETACHED_PROCESS` 运行、没有控制台；此时 Windows 会为
/// console 子进程（git.exe）分配新的控制台窗口。统一带 `CREATE_NO_WINDOW`，
/// 避免 daemon 每次跑 git 闪窗；普通 CLI 场景同样无副作用。
pub fn hidden_command(program: impl AsRef<OsStr>) -> Command {
    let cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW（winbase.h）。
        let mut cmd = cmd;
        cmd.creation_flags(0x0800_0000);
        cmd
    }
    #[cfg(not(windows))]
    {
        cmd
    }
}

/// 受控 git 子进程命令：隐藏窗口 + 剥离继承的 `GIT_*` 环境 + 禁止交互式
/// 凭据提示。crate 内所有 git 调用必须经此构造。
pub fn git_command() -> Command {
    let mut cmd = hidden_command("git");
    for key in GIT_ENV_KEYS {
        cmd.env_remove(key);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GCM_INTERACTIVE", "never");
    cmd
}

/// spawn 并限时等待子进程完成。
///
/// stdin 置空、stdout/stderr 走管道并由两个后台线程并发排空（防管道写满
/// 死锁）；主线程轮询退出状态直至完成或超时。超时路径 `kill()` + `wait()`
/// 后返回 [`std::io::ErrorKind::TimedOut`]。
pub fn run_command_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().map(spawn_drain);
    let stderr = child.stderr.take().map(spawn_drain);

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            // kill 关闭管道写端后排空线程自然返回。
            let _ = join_drain(stdout);
            let _ = join_drain(stderr);
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "command timed out after {timeout:?}: {}",
                    cmd.get_program().to_string_lossy()
                ),
            ));
        }
        std::thread::sleep(COMMAND_POLL_INTERVAL);
    };

    Ok(std::process::Output {
        status,
        stdout: join_drain(stdout).unwrap_or_default(),
        stderr: join_drain(stderr).unwrap_or_default(),
    })
}

fn spawn_drain<R>(mut pipe: R) -> std::thread::JoinHandle<Vec<u8>>
where
    R: std::io::Read + Send + 'static,
{
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        // 管道写端关闭（进程退出）后 read_to_end 自然返回。
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

fn join_drain(handle: Option<std::thread::JoinHandle<Vec<u8>>>) -> Option<Vec<u8>> {
    handle.and_then(|h| h.join().ok())
}

/// 跨进程排他文件锁：`LockFileEx` 锁住锁文件第 1 字节。
///
/// 同一锁路径同一时刻只有一个持有者（跨进程，进程内跨线程同样互斥——
/// 第二个句柄的锁请求立即失败）。用于 daemon 单实例、CLI 冷启动单飞、
/// 模板构建与缓存 GC 互斥。锁文件本身保留不删，供下一个持有者复用。
#[derive(Debug)]
pub struct FileLock {
    path: PathBuf,
    file: std::fs::File,
}

impl FileLock {
    /// 非阻塞尝试获取；锁被占用返回 `Ok(None)`。父目录自动创建。
    pub fn try_acquire(path: &Path) -> std::io::Result<Option<Self>> {
        let file = open_lock_file(path)?;
        match lock_exclusive(&file) {
            Ok(()) => Ok(Some(Self {
                path: path.to_path_buf(),
                file,
            })),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// 轮询 [`FileLock::try_acquire`]（25ms 退避）直至获取或超时；
    /// 超时返回 [`std::io::ErrorKind::TimedOut`]。
    pub fn acquire_timeout(path: &Path, timeout: Duration) -> std::io::Result<Self> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(lock) = Self::try_acquire(path)? {
                return Ok(lock);
            }
            if Instant::now() >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("lock {} not acquired within {timeout:?}", path.display()),
                ));
            }
            std::thread::sleep(LOCK_POLL_INTERVAL);
        }
    }

    /// 锁文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unlock_file(&self.file);
    }
}

fn open_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

/// 排他锁锁住字节区间 [0,1)；已被占用时返回 [`std::io::ErrorKind::WouldBlock`]。
#[cfg(windows)]
fn lock_exclusive(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows::Win32::System::IO::OVERLAPPED;
    use windows::core::HRESULT;

    let handle = HANDLE(file.as_raw_handle());
    let mut overlapped = OVERLAPPED::default();
    unsafe {
        LockFileEx(
            handle,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            None,
            1,
            0,
            &mut overlapped,
        )
    }
    .map_err(|e| {
        if e.code() == HRESULT::from_win32(ERROR_LOCK_VIOLATION.0) {
            std::io::Error::from(std::io::ErrorKind::WouldBlock)
        } else {
            std::io::Error::other(format!("LockFileEx failed: {e}"))
        }
    })
}

/// 显式解锁第 1 字节（文件关闭同样会释放锁，这里保证 `Drop` 即时释放）。
#[cfg(windows)]
fn unlock_file(file: &std::fs::File) {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::UnlockFileEx;
    use windows::Win32::System::IO::OVERLAPPED;

    let handle = HANDLE(file.as_raw_handle());
    let mut overlapped = OVERLAPPED::default();
    unsafe {
        let _ = UnlockFileEx(handle, None, 1, 0, &mut overlapped);
    }
}

/// 非 Windows 目标仅为可编译占位：无 OS 级跨进程互斥（产物只面向 Windows）。
#[cfg(not(windows))]
fn lock_exclusive(_file: &std::fs::File) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
fn unlock_file(_file: &std::fs::File) {}

/// git 预检失败：区分“git 不存在”和“路径不是仓库”。
#[derive(Debug)]
pub enum GitPreflightError {
    /// `git --version` 无法 spawn（PATH 里没有 git）。
    GitNotFound(String),
    /// `git -C <repo> rev-parse --git-dir` 非零退出或执行失败。
    NotARepository { repo: PathBuf, stderr: String },
}

impl fmt::Display for GitPreflightError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitNotFound(detail) => write!(f, "git not found on PATH: {detail}"),
            Self::NotARepository { repo, stderr } => {
                if stderr.is_empty() {
                    write!(f, "not a git repository: {}", repo.display())
                } else {
                    write!(f, "not a git repository: {} ({stderr})", repo.display())
                }
            }
        }
    }
}

impl std::error::Error for GitPreflightError {}

/// 启动即失败：先确认 git 在 PATH，再确认 repo 是有效仓库。
///
/// 所有实质功能都依赖 git，没必要等到第一次 spawn git 才报错；
/// 两条命令都限时执行（挂起的 git 不阻塞 daemon 启动）。第二条命令执行
/// 失败（目录不存在/超时等）映射为 [`GitPreflightError::NotARepository`]。
pub fn preflight_git(repo: &Path) -> Result<(), GitPreflightError> {
    let mut version_cmd = git_command();
    version_cmd.arg("--version");
    let version = run_command_with_timeout(&mut version_cmd, PREFLIGHT_GIT_TIMEOUT)
        .map_err(|e| GitPreflightError::GitNotFound(e.to_string()))?;
    if !version.status.success() {
        return Err(GitPreflightError::GitNotFound(
            String::from_utf8_lossy(&version.stderr).trim().to_string(),
        ));
    }

    let mut parse_cmd = git_command();
    parse_cmd.arg("-C").arg(repo).args(["rev-parse", "--git-dir"]);
    let out = run_command_with_timeout(&mut parse_cmd, PREFLIGHT_GIT_TIMEOUT).map_err(|e| {
        GitPreflightError::NotARepository {
            repo: repo.to_path_buf(),
            stderr: e.to_string(),
        }
    })?;
    if !out.status.success() {
        return Err(GitPreflightError::NotARepository {
            repo: repo.to_path_buf(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 向 stdout 写入约 `lines` × 18 字节（远超管道缓冲）的 cmd 命令。
    fn large_stdout_cmd(lines: u32) -> Command {
        let mut cmd = hidden_command("cmd");
        cmd.args([
            "/C",
            &format!("for /L %i in (1,1,{lines}) do @echo 0123456789ABCDEF"),
        ]);
        cmd
    }

    #[test]
    fn git_command_strips_inherited_git_env_and_disables_prompts() {
        let cmd = git_command();
        let envs: std::collections::HashMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        for key in GIT_ENV_KEYS {
            assert_eq!(envs.get(OsStr::new(key)), Some(&None), "{key} must be removed");
        }
        assert_eq!(
            envs.get(OsStr::new("GIT_TERMINAL_PROMPT")).and_then(|v| *v),
            Some(OsStr::new("0"))
        );
        assert_eq!(
            envs.get(OsStr::new("GCM_INTERACTIVE")).and_then(|v| *v),
            Some(OsStr::new("never"))
        );
    }

    #[test]
    fn run_command_with_timeout_captures_output_of_git_version() {
        let mut cmd = git_command();
        cmd.arg("--version");
        let out = run_command_with_timeout(&mut cmd, Duration::from_secs(15)).unwrap();
        assert!(out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stdout).starts_with("git version"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// 回归：大输出命令必须在超时内正常返回——stdout/stderr 无并发排空时
    /// 管道写满会永久阻塞子进程。
    #[test]
    fn run_command_with_timeout_drains_large_stdout_without_deadlock() {
        let mut cmd = large_stdout_cmd(20_000);
        let out = run_command_with_timeout(&mut cmd, Duration::from_secs(60)).unwrap();
        assert!(out.status.success());
        assert!(out.stdout.len() >= 300_000, "{} bytes", out.stdout.len());
    }

    #[test]
    fn run_command_with_timeout_kills_and_reports_timed_out() {
        let mut cmd = hidden_command("cmd");
        cmd.args(["/C", "ping -n 30 127.0.0.1 > nul"]);
        let err = run_command_with_timeout(&mut cmd, Duration::from_millis(300)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn file_lock_is_exclusive_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        // 父目录不存在：try_acquire 自动创建。
        let lock_path = dir.path().join("locks").join("single.lock");

        let first = FileLock::try_acquire(&lock_path).unwrap();
        assert!(first.is_some(), "首次获取应成功");
        assert_eq!(first.as_ref().unwrap().path(), lock_path);
        assert!(
            FileLock::try_acquire(&lock_path).unwrap().is_none(),
            "持有期间必须互斥"
        );

        drop(first);
        assert!(
            FileLock::try_acquire(&lock_path).unwrap().is_some(),
            "释放后可重新获取"
        );
    }

    #[test]
    fn file_lock_acquire_timeout_times_out_while_held_then_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("held.lock");

        let holder = FileLock::try_acquire(&lock_path).unwrap().unwrap();
        let err = FileLock::acquire_timeout(&lock_path, Duration::from_millis(100)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

        drop(holder);
        FileLock::acquire_timeout(&lock_path, Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn preflight_git_maps_broken_paths_to_not_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let mut init = git_command();
        init.arg("-C").arg(&repo).args(["init", "-q"]);
        let out = run_command_with_timeout(&mut init, DEFAULT_GIT_TIMEOUT).unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(preflight_git(&repo).is_ok());

        // 空目录（非仓库）与不存在目录都必须是 NotARepository，而非 GitNotFound。
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(matches!(
            preflight_git(&plain),
            Err(GitPreflightError::NotARepository { .. })
        ));
        assert!(matches!(
            preflight_git(&dir.path().join("nope")),
            Err(GitPreflightError::NotARepository { .. })
        ));
    }
}
