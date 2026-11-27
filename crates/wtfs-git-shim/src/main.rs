//! wtfs-git-shim —— `git.exe` 兼容兜底（安装时重命名/前置 PATH 为 `git.exe`）。
//!
//! 当前架构已改由 Kimi Code 直接调用 `wtfs worktree-add/remove`（CAS 后端）
//! 创建/删除 worktree，shim 不再拦截或改写任何 git 命令，只保留安全兜底：
//!
//! * 设置了 `WTFS_REAL_GIT`（且归一化路径不是 shim 自己，防自递归）→
//!   透明转发全部命令行参数与标准流（stdin/stdout/stderr 均继承）给真实
//!   git，并原样返回其退出码；
//! * 未设置 → stderr 说明现状与两条出路（设 `WTFS_REAL_GIT` 指向真实
//!   git.exe，或把 `wtfs-git-shim` 移出 PATH），退出码 2。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let argv = args.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" ");

    let real = match std::env::var_os("WTFS_REAL_GIT") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => {
            eprintln!(
                "wtfs-git-shim: shim 已退役，不能代替 git 执行: git {argv}\n\
                 当前架构已改用 `wtfs worktree-add/remove`（CAS 后端）管理 worktree。\n\
                 要把命令转发给真实 git，请设置环境变量 WTFS_REAL_GIT 指向 git.exe；\n\
                 否则请把 wtfs-git-shim 从 PATH 移除（或删除其 git.exe 别名），直接使用系统 git。"
            );
            std::process::exit(2);
        }
    };

    if let Some(self_exe) = std::env::current_exe().ok() {
        if same_path(&real, &self_exe) {
            eprintln!(
                "wtfs-git-shim: WTFS_REAL_GIT ({}) 指向 shim 自身，拒绝自递归: git {argv}",
                real.display()
            );
            std::process::exit(2);
        }
    }

    // status() 默认继承 stdin/stdout/stderr，参数原样透传，退出码原样返回。
    match Command::new(&real).args(&args).status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(2)),
        Err(e) => {
            eprintln!("wtfs-git-shim: 无法启动真实 git ({}): {e}", real.display());
            std::process::exit(2);
        }
    }
}

/// 归一化后比较两路径：优先 `canonicalize`（解析符号链接与 `\\?\` 前缀），
/// 失败退回词法归一（统一 `\` 分隔、剥尾部分隔符、ASCII 小写折叠）。
fn same_path(a: &Path, b: &Path) -> bool {
    fn normalize(p: &Path) -> String {
        let resolved = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let mut s = resolved.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
        while s.len() > 3 && s.ends_with('\\') {
            s.pop();
        }
        s
    }
    normalize(a) == normalize(b)
}
