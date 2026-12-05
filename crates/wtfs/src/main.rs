//! `wtfs` CLI 二进制入口。
//!
//! M1 为骨架：完整子命令（detect / worktree-add / worktree-remove / worktree-status /
//! status / gc / template / mount / unmount）与 JSON 输出契约在 M2 于 [`wtfs::cli`] 落地。

fn main() {
    if let Err(err) = wtfs::cli::run() {
        eprintln!("wtfs: {err}");
        std::process::exit(1);
    }
}
