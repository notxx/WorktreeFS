//! M1 占位 shim 的端到端转发验证。

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn forwards_all_invocations_to_real_git() {
    let out = Command::new(env!("CARGO_BIN_EXE_wtfs-git-shim"))
        .arg("--version")
        .output()
        .expect("运行 wtfs-git-shim");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("git version"),
        "shim 应原样转发真实 git 的输出，实际得到: {stdout}"
    );
}

/// 符号链接安装场景（`binA/git -> binB/wtfs-git-shim`）：shim 的 PATH 查找必须
/// 经 `(dev, ino)` 识别出候选就是自身并跳过，否则会无限 exec 自递归（P2-3）。
#[test]
fn symlinked_as_git_does_not_recurse() {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_wtfs-git-shim"));
    let dir = tempfile::tempdir().expect("创建临时目录");
    std::os::unix::fs::symlink(&exe, dir.path().join("git")).expect("创建符号链接");
    let orig_path = std::env::var_os("PATH").expect("PATH 应存在");
    let new_path = std::env::join_paths(
        std::iter::once(dir.path().to_path_buf()).chain(std::env::split_paths(&orig_path)),
    )
    .expect("拼接 PATH");

    let mut child = Command::new(&exe)
        .arg("--version")
        .env("PATH", &new_path)
        .stdout(Stdio::piped())
        .spawn()
        .expect("运行 shim");

    // 看门狗：一旦回归为自递归 exec，shim 永不退出，避免测试无限挂死。
    let started = Instant::now();
    let mut status = None;
    while started.elapsed() < Duration::from_secs(15) {
        match child.try_wait() {
            Ok(Some(s)) => {
                status = Some(s);
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(err) => panic!("等待 shim 失败: {err}"),
        }
    }
    let status = status.unwrap_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        panic!("shim 在符号链接 PATH 下未及时退出（疑似自递归 exec）");
    });
    assert!(status.success(), "应成功转发真实 git，实际: {status:?}");
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .expect("stdout 已置为 piped")
        .read_to_string(&mut stdout)
        .expect("读取 stdout");
    assert!(
        stdout.contains("git version"),
        "应转发真实 git，实际: {stdout}"
    );
}
