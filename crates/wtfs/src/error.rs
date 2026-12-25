//! 统一错误类型。

use std::path::PathBuf;

/// wtfs 全流程统一结果类型。
pub type Result<T> = std::result::Result<T, WtfsError>;

/// WorktreeFS 统一错误。
#[derive(Debug, thiserror::Error)]
pub enum WtfsError {
    /// PATH 中找不到 `git` 可执行文件。
    #[error("git executable not found in PATH")]
    GitNotFound,

    /// 目标路径不是 Git 仓库（`git rev-parse --show-toplevel` 失败）。
    #[error("not a git repository: {0}")]
    NotARepository(PathBuf),

    /// `git` 子进程非零退出。
    #[error("git command failed: {command} (exit {status:?}): {stderr}")]
    GitFailed {
        command: String,
        status: Option<i32>,
        stderr: String,
    },

    /// `git` 子进程超出时限被强杀。
    #[error("git command timed out after {timeout_secs}s: {command}")]
    GitTimeout { command: String, timeout_secs: u64 },

    /// worktree 名称不是合法的单级目录名。
    #[error("invalid worktree name: {0:?}")]
    InvalidWorktreeName(String),

    /// 当前文件系统/内核不支持 FICLONE（reflink CoW）。
    #[error("CoW (FICLONE) not supported: {0}")]
    CowNotSupported(String),

    /// 源与目标位于不同文件系统（`EXDEV`），FICLONE 无法跨挂载点。
    #[error("cross-device operation (EXDEV): {0}")]
    CrossDevice(String),

    /// 模板清单 `manifest.bin` 损坏或格式不符。
    #[error("invalid template manifest: {0}")]
    InvalidManifest(String),

    /// 当前宿主环境不支持主力档沙箱（User/Mount/PID Namespace）。
    #[error("sandbox not supported: {0}")]
    SandboxUnsupported(String),

    /// 沙箱启动或执行阶段出错。
    #[error("sandbox error: {0}")]
    SandboxFailed(String),

    /// 沙箱执行超出时限被强杀。
    #[error("sandbox command timed out after {timeout_secs}s")]
    SandboxTimeout { timeout_secs: u64 },

    /// 透传子命令的退出码（不向 stderr 打印额外 `wtfs:` 错误前缀）。
    #[error("process exited with status {0}")]
    ExitCode(i32),

    /// 其余带上下文的错误。
    #[error("{0}")]
    Other(String),

    /// 底层 I/O 错误（rustix errno 已先经 `std::io::Error` 归一）。
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl WtfsError {
    /// 构造 [`WtfsError::Other`] 的便捷函数。
    pub fn other(msg: impl Into<String>) -> Self {
        WtfsError::Other(msg.into())
    }
}

impl From<rustix::io::Errno> for WtfsError {
    fn from(err: rustix::io::Errno) -> Self {
        WtfsError::Io(std::io::Error::from(err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_error_auto_converts() {
        let err: WtfsError = std::io::Error::from(std::io::ErrorKind::NotFound).into();
        assert!(matches!(err, WtfsError::Io(_)));
    }

    #[test]
    fn rustix_errno_converts_to_io_variant() {
        let err: WtfsError = rustix::io::Errno::XDEV.into();
        assert!(matches!(err, WtfsError::Io(_)));
    }

    #[test]
    fn display_messages_are_stable() {
        assert_eq!(
            WtfsError::GitNotFound.to_string(),
            "git executable not found in PATH"
        );
        assert_eq!(
            WtfsError::InvalidWorktreeName("a/b".into()).to_string(),
            "invalid worktree name: \"a/b\""
        );
    }
}
