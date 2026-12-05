//! `GIT_*` 环境变量隔离的进程级验证。
//!
//! 单独成进程运行：测试需要污染父进程环境（`set_var`），若与其它并发 git 测试
//! 共处一个进程会互相干扰，故放在 integration test 隔离。

use std::path::PathBuf;

use wtfs::git::{DEFAULT_GIT_TIMEOUT, git_output, git_run};

fn init_temp_repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git_run(
        &["init", "-q", "-b", "main", repo.to_str().unwrap()],
        None,
        DEFAULT_GIT_TIMEOUT,
    )
    .unwrap();
    git_run(
        &[
            "-c",
            "user.email=wtfs-test@example.invalid",
            "-c",
            "user.name=wtfs-test",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ],
        Some(&repo),
        DEFAULT_GIT_TIMEOUT,
    )
    .unwrap();
    (dir, repo)
}

#[test]
fn git_env_isolation_strips_parent_git_vars() {
    let (_dir, repo) = init_temp_repo();
    // 污染父进程环境：若受控调用未剥离 GIT_*，rev-parse 会指向无效 GIT_DIR/GIT_WORK_TREE
    // 而报 "this operation must be run in a work tree"。
    unsafe {
        std::env::set_var("GIT_DIR", "/nonexistent-wtfs-test.git");
        std::env::set_var("GIT_WORK_TREE", "/nonexistent-wtfs-test");
        std::env::set_var("GIT_INDEX_FILE", "/nonexistent-wtfs-test/index");
    }
    let toplevel = git_output(
        &["rev-parse", "--show-toplevel"],
        Some(&repo),
        DEFAULT_GIT_TIMEOUT,
    )
    .unwrap();
    assert_eq!(toplevel, repo.to_str().unwrap());
    unsafe {
        std::env::remove_var("GIT_DIR");
        std::env::remove_var("GIT_WORK_TREE");
        std::env::remove_var("GIT_INDEX_FILE");
    }
}
