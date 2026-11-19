//! 子进程构造辅助。

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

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

/// git 预检失败：区分“git 不存在”和“路径不是仓库”。
#[derive(Debug)]
pub enum GitPreflightError {
    /// `git --version` 无法 spawn（PATH 里没有 git）。
    GitNotFound(String),
    /// `git -C <repo> rev-parse --git-dir` 非零退出。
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
/// 所有实质功能都依赖 git，没必要等到第一次 spawn git 才报错。
pub fn preflight_git(repo: &Path) -> Result<(), GitPreflightError> {
    let version = hidden_command("git")
        .arg("--version")
        .output()
        .map_err(|e| GitPreflightError::GitNotFound(e.to_string()))?;
    if !version.status.success() {
        return Err(GitPreflightError::GitNotFound(
            String::from_utf8_lossy(&version.stderr).trim().to_string(),
        ));
    }
    let out = hidden_command("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--git-dir"])
        .output()
        .map_err(|e| GitPreflightError::GitNotFound(e.to_string()))?;
    if !out.status.success() {
        return Err(GitPreflightError::NotARepository {
            repo: repo.to_path_buf(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(())
}
