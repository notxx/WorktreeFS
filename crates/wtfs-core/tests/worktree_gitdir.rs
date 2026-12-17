//! `worktree_gitdir` 账本往返：真实落盘目录 ↔ 挂载视图路径。
//!
//! CAS 视图的完整内容只在挂载点上，真实 `cas-wt/<name>` 是稀疏目录。账本
//! 指向视图时 `git worktree list` 报视图路径、prune 不误删；改回真实目录
//! 后列表恢复，`worktree remove` 才能按真实路径匹配。

use std::path::Path;
use std::process::Command;

use tempfile::TempDir;
use wtfs_core::worktree_gitdir::{recorded_worktree_path, set_recorded_worktree_path};

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=wtfs-gitdir-test",
            "-c",
            "user.email=wtfs-gitdir-test@example.com",
            "-C",
        ])
        .arg(repo)
        .args(args)
        .output()
        .expect("git CLI must be available");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn as_git_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[test]
fn recorded_path_round_trips_between_real_dir_and_view() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("a.txt"), "hi\n").unwrap();
    git(&repo, &["init", "-b", "master"]);
    git(&repo, &["config", "core.autocrlf", "false"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "init", "-q"]);

    let real = dir.path().join("store").join("cas-wt").join("wt-1");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    git(
        &repo,
        &[
            "worktree",
            "add",
            "--no-checkout",
            real.to_str().unwrap(),
            "-b",
            "feat",
        ],
    );

    // 新 worktree：账本记录真实目录。
    assert_eq!(
        recorded_worktree_path(&real).unwrap().as_deref(),
        Some(real.as_path()),
        "默认账本指向真实目录"
    );

    // 模拟挂载成功：指向视图，并让视图里能看到真实 upper 的 `.git` gitfile
    // （挂载视图正是这样透出它，git 据它判断工作树是否有效）。
    let view = repo.join(".tower").join("worktrees").join("wt-1");
    std::fs::create_dir_all(&view).unwrap();
    let admin = git(&real, &["rev-parse", "--absolute-git-dir"])
        .trim()
        .to_string();
    std::fs::write(
        view.join(".git"),
        format!("gitdir: {}\n", as_git_path(Path::new(&admin))),
    )
    .unwrap();
    set_recorded_worktree_path(&real, &view).unwrap();
    assert_eq!(
        recorded_worktree_path(&real).unwrap().as_deref(),
        Some(view.as_path()),
        "改写后账本指向视图"
    );
    let listed = git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(
        listed.contains(&as_git_path(&view)),
        "git worktree list 必须报视图路径: {listed}"
    );

    // 视图可达时 prune 不得清掉元数据。
    git(&repo, &["worktree", "prune"]);
    let listed = git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(
        listed.contains("refs/heads/feat"),
        "prune 后 worktree 必须仍在: {listed}"
    );

    // 真实目录里的普通 git 命令不受影响（.git gitfile 未动）。
    assert!(
        git(&real, &["rev-parse", "--git-dir"]).contains("worktrees"),
        "真实目录仍是可用的 git 工作树"
    );

    // 改回真实目录：列表恢复，remove 能按真实路径匹配。
    set_recorded_worktree_path(&real, &real).unwrap();
    assert_eq!(
        recorded_worktree_path(&real).unwrap().as_deref(),
        Some(real.as_path()),
        "改回后账本指向真实目录"
    );
    let listed = git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(
        listed.contains(&as_git_path(&real)),
        "改回后 list 报真实路径: {listed}"
    );
}

#[test]
fn recorded_path_is_none_for_plain_repo() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "master"]);
    assert_eq!(
        recorded_worktree_path(&repo).unwrap(),
        None,
        "主仓库没有 worktrees/<name>/gitdir 账本行"
    );
}
