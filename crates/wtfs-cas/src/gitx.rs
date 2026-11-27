//! git 命令执行辅助（crate 内部使用，不对外承诺稳定）。
//!
//! 封装 `git -C <repo>` 子进程调用：manifest 装载（`ls-tree -r -l -z`）、
//! 索引种子（`read-tree` / `ls-files -z` → `update-index --stdin`）、
//! cat-file 常驻进程的拉起参数校验。stdout 保留原始字节（`-z` 输出含 NUL）。
//!
//! 所有调用统一走 [`wtfs_core::git_command`]（剥离继承的 `GIT_*` 环境
//! 变量、禁交互提示、Windows 不闪窗）并带超时护栏：普通调用经
//! [`wtfs_core::run_command_with_timeout`]，带 stdin 的调用由本模块自行
//! 并发排空管道 + 限时回收，大仓库输出/输入超 OS 管道缓冲不再死锁。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::{Error, Result};

/// try_wait 轮询间隔（带 stdin 调用的超时检测粒度）。
const GIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 一次 git 调用的结果；`stdout` 保留原始字节（`-z` 输出按 NUL 切分）。
pub(crate) struct GitOutput {
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl GitOutput {
    pub fn ok(&self) -> bool {
        self.status == Some(0)
    }

    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// `git -C <repo> <args>`；git 不在 PATH 或超时（`DEFAULT_GIT_TIMEOUT`）
/// 时报 [`Error::Git`]。
pub(crate) fn run_git(repo: &Path, args: &[&str]) -> Result<GitOutput> {
    let mut cmd = wtfs_core::git_command();
    cmd.arg("-C").arg(repo).args(args);
    let output = wtfs_core::run_command_with_timeout(&mut cmd, wtfs_core::DEFAULT_GIT_TIMEOUT)
        .map_err(|e| Error::Git(format!("git {:?} failed: {e}", args.first().unwrap_or(&""))))?;
    Ok(GitOutput {
        status: output.status.code(),
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// `git -C <repo> <args>`，把 `input` 灌入 stdin（批量 `update-index
/// --stdin`）。
///
/// stdin 由独立线程写入并关闭，stdout/stderr 由独立线程并发排空——任一
/// 管道超 OS 缓冲都不阻塞其他管道；总时长受 `wtfs_core::DEFAULT_GIT_TIMEOUT`
/// 限制，超时 kill 并回收子进程。
pub(crate) fn run_git_with_stdin(repo: &Path, args: &[&str], input: &[u8]) -> Result<GitOutput> {
    let mut child = wtfs_core::git_command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Git(format!("spawn git failed: {e}")))?;

    let stdin = child.stdin.take();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        if let Some(mut stdin) = stdin {
            // git 提前退出时写端 EPIPE：静默（退出码/stderr 已表达失败）。
            let _ = stdin.write_all(&input);
        }
    });

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_drain = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_drain = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    enum Exit {
        Done(ExitStatus),
        TimedOut,
    }
    let deadline = Instant::now() + wtfs_core::DEFAULT_GIT_TIMEOUT;
    let exit = loop {
        match child
            .try_wait()
            .map_err(|e| Error::Git(format!("wait git failed: {e}")))?
        {
            Some(status) => break Exit::Done(status),
            None if Instant::now() >= deadline => break Exit::TimedOut,
            None => std::thread::sleep(GIT_POLL_INTERVAL),
        }
    };
    if matches!(exit, Exit::TimedOut) {
        let _ = child.kill();
        let _ = child.wait();
    }
    // 子进程终止后管道随即 EOF，排空/写入线程在毫秒级收尾。
    let stdout = stdout_drain.join().unwrap_or_default();
    let stderr = stderr_drain.join().unwrap_or_default();
    let _ = writer.join();
    match exit {
        Exit::Done(status) => Ok(GitOutput {
            status: status.code(),
            stdout,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }),
        Exit::TimedOut => Err(Error::Git(format!(
            "git {:?} timed out after {:?}: {}",
            args.first().unwrap_or(&""),
            wtfs_core::DEFAULT_GIT_TIMEOUT,
            String::from_utf8_lossy(&stderr).trim()
        ))),
    }
}

/// 非 0 退出码转 [`Error::Git`]（带 stderr）。
pub(crate) fn require_ok(out: &GitOutput, what: &str) -> Result<()> {
    if out.ok() {
        Ok(())
    } else {
        Err(Error::Git(format!(
            "{what} failed (exit {:?}): {}",
            out.status,
            out.stderr.trim()
        )))
    }
}

/// 校验完整 40 位小写十六进制 sha1（MVP 仅支持 sha1 仓库）。
pub(crate) fn validate_oid(oid: &str) -> Result<()> {
    if oid.len() == 40 && oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(Error::NotFound(format!(
            "invalid object id {oid:?} (expected 40-char hex sha1)"
        )))
    }
}

/// 校验并规范化 oid：64 位 hex 明确报错（sha256 仓库暂不支持），40 位 hex
/// 统一小写返回——manifest/缓存键与分片文件名全链路大小写无关化。
pub(crate) fn normalize_oid(oid: &str) -> Result<String> {
    if oid.len() == 64 && oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Cas("sha256 object ids are not supported yet".into()));
    }
    validate_oid(oid)?;
    Ok(oid.to_ascii_lowercase())
}

/// 该 worktree/repo 的绝对 git dir（linked worktree 返回主仓库
/// `.git/worktrees/<name>`；`--absolute-git-dir` 需要 git ≥ 2.13）。
pub(crate) fn absolute_git_dir(repo: &Path) -> Result<PathBuf> {
    let out = run_git(repo, &["rev-parse", "--absolute-git-dir"])?;
    require_ok(&out, "git rev-parse --absolute-git-dir")?;
    let p = PathBuf::from(out.stdout_lossy().trim());
    if p.is_absolute() {
        Ok(p)
    } else {
        Err(Error::Git(format!("git dir not absolute: {p:?}")))
    }
}

/// 解析当前 HEAD commit（完整 sha）；manifest 刷新（M18）用它检测 HEAD
/// 前进。 unborn HEAD（空仓库）报 [`Error::Git`]。
pub(crate) fn head_commit(repo: &Path) -> Result<String> {
    let out = run_git(repo, &["rev-parse", "HEAD"])?;
    require_ok(&out, "git rev-parse HEAD")?;
    let s = out.stdout_lossy().trim().to_string();
    validate_oid(&s)?;
    Ok(s)
}
