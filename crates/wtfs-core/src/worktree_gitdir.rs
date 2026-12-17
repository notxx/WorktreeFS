//! linked worktree 的 git 账本指针（`<gitdir>/gitdir`）读写。
//!
//! `git worktree add` 会在公共 git 目录的 `worktrees/<name>/gitdir` 里写下
//! 工作树的绝对路径；`git worktree list`、编辑器、构建脚本等所有从 git
//! 派生路径的工具都读这一行。wtfs 的 CAS 视图把完整视图挂在
//! `<repo>/.tower/worktrees` 下，真正落盘的 `cas-wt/<name>` 只含按需
//! hydrate 过的文件——账本若仍指真实目录，这些工具会在稀疏目录里找文件
//! （`include_bytes!` 报"找不到文件"即此）。
//!
//! 这两个函数在"真实目录"与"挂载视图"之间来回切换账本：挂载服务后指向
//! 视图，卸载、注销或删除前改回真实目录。真实目录里的 `.git` gitfile 不
//! 动，因此即便账本指向视图，在真实目录里跑普通 git 命令仍然可用。

use std::path::{Path, PathBuf};

use crate::{Error, Result};

/// `<gitdir>/gitdir` 里记录的工作树绝对路径（worktree 根，去掉 `.git` 尾）。
///
/// 账本文件不存在时返回 `Ok(None)`；读失败或 git 调用失败返回 `Err`。
pub fn recorded_worktree_path(worktree: &Path) -> Result<Option<PathBuf>> {
    let pointer = admin_dir(worktree)?.join("gitdir");
    let text = match std::fs::read_to_string(&pointer) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Io(e)),
    };
    let line = text.trim();
    if line.is_empty() {
        return Ok(None);
    }
    let file = PathBuf::from(line);
    Ok(Some(match file.file_name() {
        Some(name) if name == std::ffi::OsStr::new(".git") => {
            file.parent().map(Path::to_path_buf).unwrap_or(file)
        }
        _ => file,
    }))
}

/// 把账本改指 `target`（worktree 根）：内容写入 `<target>/.git`（正斜杠）。
///
/// 幂等。调用方负责保证 `target` 此刻可达：改指视图必须在挂载服务之后，
/// 改回真实目录必须在卸载之前。
pub fn set_recorded_worktree_path(worktree: &Path, target: &Path) -> Result<()> {
    let pointer = admin_dir(worktree)?.join("gitdir");
    let mut text = crate::gitx::git_path(&target.join(".git"));
    text.push('\n');
    std::fs::write(&pointer, text)?;
    Ok(())
}

/// linked worktree 的私有 git 目录（`<common>/worktrees/<name>`）。
///
/// 走 `--absolute-git-dir`：账本指向不存在的视图时该命令仍可用（真实目录
/// 里的 `.git` gitfile 不受影响），正是恢复路径需要的性质。
fn admin_dir(worktree: &Path) -> Result<PathBuf> {
    let out = crate::gitx::run_git(worktree, &["rev-parse", "--absolute-git-dir"])?;
    crate::gitx::require_ok(&out, "git rev-parse --absolute-git-dir")?;
    let dir = PathBuf::from(out.stdout_lossy().trim());
    if !dir.is_absolute() {
        return Err(Error::Template(format!(
            "git rev-parse --absolute-git-dir returned a relative path: {dir:?}"
        )));
    }
    Ok(dir)
}
