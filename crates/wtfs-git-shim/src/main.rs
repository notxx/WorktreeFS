//! `wtfs-git-shim`：PATH 前置的 `git` 透明包装。
//!
//! M1 阶段为最小占位实现：全部参数原样转发给真实 `git`，经 `execvp` 替换当前
//! 进程镜像（零进程驻留，退出码与信号语义与真实 git 完全一致）。
//! 针对参数匹配 `git worktree add|remove` 且目标位于 `*/.tower/worktrees/wt-*`
//! 的拦截转调 `wtfs` 逻辑按规格 §3.6 在 M4 实现。

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match real_git() {
        Some(git) => {
            let err = Command::new(git).args(&args).exec();
            eprintln!("wtfs-git-shim: 无法 exec 真实 git: {err}");
            std::process::exit(127);
        }
        None => {
            eprintln!("wtfs-git-shim: PATH 中找不到真实 git 可执行文件");
            std::process::exit(127);
        }
    }
}

/// 在 PATH 中查找真实 `git`：跳过当前可执行文件所在目录，避免 shim 以 `git`
/// 为名（含软链）安装时递归转发到自身。
fn real_git() -> Option<PathBuf> {
    let self_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if Some(&dir) == self_dir.as_ref() {
            continue;
        }
        let candidate = dir.join("git");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|md| md.is_file() && md.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}
