//! `wtfs` CLI 二进制入口：薄壳委托 [`wtfs::cli::run`] 解析 argv 并执行；
//! 失败时向 stderr 打印错误并以退出码 1 结束。全部子命令（detect /
//! worktree-add / worktree-remove / worktree-status / status / gc / template /
//! mount / unmount）与 JSON 输出契约的实现见 [`wtfs::cli`]。

fn main() {
    match wtfs::cli::run() {
        Ok(()) => {}
        Err(wtfs::error::WtfsError::ExitCode(code)) => std::process::exit(code),
        Err(err) => {
            eprintln!("wtfs: {err}");
            std::process::exit(1);
        }
    }
}
