//! git 命令执行辅助：模板创建/解析专用（crate 内部使用，不对外承诺稳定）。
//!
//! spec §6.2：模板 = 正常 checkout + `update-index --refresh` + index 快照；
//! 本模块只封装子进程调用与少量 rev-parse/ls-files 解析。所有调用经
//! [`crate::git_command`]（受控环境）并限时执行。

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{Error, Result};

/// 单条 git 命令上限：模板 checkout 可达数十秒，120s 覆盖大仓库冷构建。
const GIT_TIMEOUT: Duration = Duration::from_secs(120);

/// SHA-1 十六进制宽度；sha256 仓库（64 位 oid）v1 不支持，显式拒绝。
const SHA1_HEX_LEN: usize = 40;

/// 一次 git 调用的结果；`stdout` 保留原始字节（`ls-files -z` 需要按字节切分）。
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

/// `git -C <repo> <args>`；git 不在 PATH 或超时时报 [`Error::Template`]。
pub(crate) fn run_git(repo: &Path, args: &[&str]) -> Result<GitOutput> {
    let mut cmd = crate::git_command();
    cmd.arg("-C").arg(repo).args(args);
    let output = crate::run_command_with_timeout(&mut cmd, GIT_TIMEOUT).map_err(|e| {
        Error::Template(format!(
            "git {} failed: {e}",
            args.first().unwrap_or(&"")
        ))
    })?;
    Ok(GitOutput {
        status: output.status.code(),
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// 非 0 退出码转 [`Error::Template`]（带 stderr）。
pub(crate) fn require_ok(out: &GitOutput, what: &str) -> Result<()> {
    if out.ok() {
        Ok(())
    } else {
        Err(Error::Template(format!(
            "{what} failed (exit {:?}): {}",
            out.status,
            out.stderr.trim()
        )))
    }
}

/// 把 ref（branch / tag / 裸 sha）解析为完整 commit sha。
pub(crate) fn rev_parse_commit(repo: &Path, base_ref: &str) -> Result<String> {
    let out = run_git(
        repo,
        &["rev-parse", "--verify", &format!("{base_ref}^{{commit}}")],
    )?;
    require_ok(&out, "git rev-parse")?;
    let sha = out.stdout_lossy().trim().to_string();
    let is_hex = sha.bytes().all(|b| b.is_ascii_hexdigit());
    if is_hex && sha.len() == SHA1_HEX_LEN {
        Ok(sha)
    } else if is_hex && sha.len() == 64 {
        Err(Error::Template(format!(
            "sha256 object format unsupported (ref {base_ref} resolved to {sha})"
        )))
    } else {
        Err(Error::Template(format!(
            "unexpected rev-parse output for {base_ref}: {sha:?}"
        )))
    }
}

/// 主仓库公共 git 目录（`<repo>/.git`）；linked worktree 场景返回绝对路径。
pub(crate) fn git_common_dir(repo: &Path) -> Result<PathBuf> {
    let out = run_git(repo, &["rev-parse", "--git-common-dir"])?;
    require_ok(&out, "git rev-parse --git-common-dir")?;
    let p = PathBuf::from(out.stdout_lossy().trim());
    if p.is_absolute() {
        Ok(p)
    } else {
        Ok(repo.join(p))
    }
}

/// linked worktree（模板树）的私有 gitdir，index 位于 `<gitdir>/index`。
pub(crate) fn worktree_git_dir(tree: &Path) -> Result<PathBuf> {
    let out = run_git(tree, &["rev-parse", "--git-dir"])?;
    require_ok(&out, "git rev-parse --git-dir")?;
    let p = PathBuf::from(out.stdout_lossy().trim());
    if p.is_absolute() {
        Ok(p)
    } else {
        Ok(tree.join(p))
    }
}

/// 传给 git 的路径字符串：统一正斜杠。
pub(crate) fn git_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}
