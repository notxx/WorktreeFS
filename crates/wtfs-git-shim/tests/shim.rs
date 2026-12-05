//! M1 占位 shim 的端到端转发验证。

use std::process::Command;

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
