//! 多项目并发与跨仓库防护集成测试（spec §3.5，不依赖 WinFSP / 真实 wtfsd）。
//!
//! 用 [`wtfs_daemon::pipe::PipeServer`] 在本地起 mock daemon 模拟各仓库的
//! 控制管道（应答里带各自的 repo_root），再驱动真实 `wtfs` 二进制验证：
//!
//! 1. `detect --json` 暴露 `repo_id` / `pipe_name`，子目录归一到主仓库根；
//! 2. `.gitattributes` 命中 LFS / working-tree-encoding → `lfs-not-supported`；
//! 3. 管道被其他仓库占用时 `mount` 拒绝（防串台）；
//! 4. `worktree-status` 只信归属一致的 daemon 应答，跨仓应答回退离线判定；
//! 5. `worktree-remove` 拒绝非法名；真实目录删不掉时如实报错；可删时清干净；
//! 6. `status --all --json` 输出 `{"ok":true,"daemons":[...]}`。
//!
//! 测试经 `CARGO_BIN_EXE_wtfs` 走生产 CLI 路径；管道名带 pid 保证互不干扰。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use serde_json::Value;
use wtfs_daemon::config;
use wtfs_daemon::pipe::{ok_value, Handler, PipeControl, PipeRequest, PipeServer};

fn run_wtfs(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_wtfs"))
        .args(args)
        .output()
        .expect("run wtfs");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// 运行 `--json` 命令并解析 stdout 的（唯一一段）JSON。
fn run_wtfs_json(args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_wtfs"))
        .args(args)
        .output()
        .expect("run wtfs");
    assert!(
        out.status.success(),
        "wtfs {args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json = stdout.trim_start_matches(|c: char| c != '{');
    serde_json::from_str(json).unwrap_or_else(|e| panic!("decode json from {stdout:?}: {e}"))
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 带真 Git 仓库与 `.tower/comms`（Tower workspace 标记）的临时项目。
fn init_repo(base: &Path, name: &str) -> PathBuf {
    let repo = base.join(name);
    std::fs::create_dir_all(repo.join(".tower").join("comms")).unwrap();
    git(&repo, &["init", "-q"]);
    repo
}

fn test_pipe(tag: &str) -> String {
    format!(r"\\.\pipe\wtfs-mp-{}-{tag}", std::process::id())
}

/// 起一个 mock daemon：Status 应答带自己的 repo_root 与 worktrees 路由表
/// （与真实 daemon 的响应同形），其余请求一律 ok。
fn spawn_mock_daemon(pipe_name: String, repo_root: String, worktrees: &[&str]) -> PipeControl {
    let worktrees: Vec<Value> = worktrees
        .iter()
        .map(|name| serde_json::json!({ "name": name, "state": "ready", "worktree_id": 1 }))
        .collect();
    let status_pipe_name = pipe_name.clone();
    let handler: Handler = Arc::new(move |request| match request {
        PipeRequest::Status => ok_value(serde_json::json!({
            "status": {
                "pid": std::process::id(),
                "uptime_ms": 0,
                "mounted": true,
                "mount_point": repo_root.clone(),
                "repo_root": repo_root.clone(),
                "store_root": "",
                "pipe_name": status_pipe_name.clone(),
                "dedupe_enabled": true,
                "common_git_dir": "",
                "worktrees": worktrees,
            }
        })),
        PipeRequest::Stop => ok_value(serde_json::json!({})),
        _ => ok_value(serde_json::json!({})),
    });
    let (control, _join) = PipeServer::spawn(pipe_name, handler).expect("spawn mock daemon");
    control
}

#[test]
fn detect_json_exposes_repo_id_pipe_name_and_main_root() {
    let base = tempfile::tempdir().unwrap();
    let repo = init_repo(base.path(), "alpha");
    let value = run_wtfs_json(&["detect", "--repo", repo.to_str().unwrap(), "--json"]);

    let id = config::repo_id(&repo);
    assert_eq!(value["repo_id"].as_str(), Some(id.as_str()), "detect: {value}");
    assert_eq!(
        value["pipe_name"].as_str(),
        Some(format!(r"\\.\pipe\wtfs-{id}").as_str()),
        "管道必须按仓库派生（多项目隔离的关键字段）: {value}"
    );
    let printed_root = value["repo_root"].as_str().expect("repo_root present");
    assert_eq!(
        config::normalize_root(Path::new(printed_root)),
        config::normalize_root(&repo),
        "detect: {value}"
    );
    if wtfs_daemon::preflight_winfsp().is_ok() {
        assert_eq!(value["supported"], Value::Bool(true), "detect: {value}");
    }

    // 子目录必须归一到同一主仓库根。
    let sub = repo.join("deep").join("nested");
    std::fs::create_dir_all(&sub).unwrap();
    let value = run_wtfs_json(&["detect", "--repo", sub.to_str().unwrap(), "--json"]);
    let printed_root = value["repo_root"].as_str().expect("repo_root present");
    assert_eq!(
        config::normalize_root(Path::new(printed_root)),
        config::normalize_root(&repo),
        "子目录必须解析到同一主仓库根: {value}"
    );
}

#[test]
fn detect_reports_lfs_and_encoding_as_unsupported() {
    let base = tempfile::tempdir().unwrap();
    let repo = init_repo(base.path(), "attrs");
    std::fs::write(
        repo.join(".gitattributes"),
        "*.psd filter=lfs\n*.csv working-tree-encoding=UTF-16\n",
    )
    .unwrap();
    let value = run_wtfs_json(&["detect", "--repo", repo.to_str().unwrap(), "--json"]);
    assert_eq!(value["supported"], Value::Bool(false), "detect: {value}");
    assert_eq!(
        value["reason"].as_str(),
        Some("lfs-not-supported"),
        "detect: {value}"
    );
    // 新字段在任何判定下都要暴露（Kimi Code 用它路由管道）。
    assert!(value["repo_id"].as_str().is_some(), "detect: {value}");
    assert!(value["pipe_name"].as_str().is_some(), "detect: {value}");
}

#[test]
fn mount_refuses_pipe_served_by_another_repo() {
    let base = tempfile::tempdir().unwrap();
    let alpha = init_repo(base.path(), "alpha");
    let beta = init_repo(base.path(), "beta");
    let pipe = test_pipe("cross");
    let _control = spawn_mock_daemon(pipe.clone(), beta.to_string_lossy().into_owned(), &[]);
    let (ok, out) = run_wtfs(&[
        "mount",
        "--repo",
        alpha.to_str().unwrap(),
        "--pipe",
        &pipe,
        "--wait-secs",
        "3",
    ]);
    assert!(!ok, "mount 必须拒绝被其他仓库占用的管道: {out}");
    assert!(out.contains("already served"), "错误需指明占用者: {out}");
}

#[test]
fn worktree_status_uses_own_daemon_and_ignores_foreign() {
    let base = tempfile::tempdir().unwrap();
    let alpha = init_repo(base.path(), "alpha");
    let beta = init_repo(base.path(), "beta");
    let pipe = test_pipe("beta");
    let _control = spawn_mock_daemon(pipe.clone(), beta.to_string_lossy().into_owned(), &["wt-1"]);

    // 本仓管道：daemon 路由命中。
    let value = run_wtfs_json(&[
        "worktree-status",
        "--repo",
        beta.to_str().unwrap(),
        "--pipe",
        &pipe,
        "--name",
        "wt-1",
        "--json",
    ]);
    assert_eq!(value["registered"], Value::Bool(true), "{value}");
    assert_eq!(value["source"].as_str(), Some("daemon"), "{value}");

    // alpha 查 beta 的管道：绝不能误报 beta 的注册状态（回退离线判定）。
    let value = run_wtfs_json(&[
        "worktree-status",
        "--repo",
        alpha.to_str().unwrap(),
        "--pipe",
        &pipe,
        "--name",
        "wt-1",
        "--json",
    ]);
    assert_eq!(value["registered"], Value::Bool(false), "{value}");
    assert_eq!(value["source"].as_str(), Some("offline"), "{value}");
}

#[test]
fn worktree_remove_rejects_invalid_names() {
    let base = tempfile::tempdir().unwrap();
    let repo = init_repo(base.path(), "alpha");
    for bad in ["", ".", "..", "a/b", "a\\b", "wt/../../escape"] {
        let (ok, out) = run_wtfs(&[
            "worktree-remove",
            "--repo",
            repo.to_str().unwrap(),
            "--name",
            bad,
        ]);
        assert!(!ok, "非法名 {bad:?} 必须被拒绝: {out}");
        assert!(out.contains("invalid worktree name"), "{bad:?}: {out}");
    }
}

#[test]
fn worktree_remove_fails_loudly_when_real_dir_survives() {
    let base = tempfile::tempdir().unwrap();
    let repo = init_repo(base.path(), "alpha");
    let store = base.path().join("store");
    let real = store.join("cas-wt").join("wt-stuck");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(real.join("busy.txt"), "data").unwrap();
    // 无 FILE_SHARE_DELETE 的打开句柄（share_mode(0)）：目录删除必然失败。
    use std::os::windows::fs::OpenOptionsExt;
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(real.join("busy.txt"))
        .unwrap();
    let pipe = test_pipe("mock");
    let _control = spawn_mock_daemon(pipe.clone(), repo.to_string_lossy().into_owned(), &[]);
    let (ok, out) = run_wtfs(&[
        "worktree-remove",
        "--repo",
        repo.to_str().unwrap(),
        "--store-root",
        store.to_str().unwrap(),
        "--pipe",
        &pipe,
        "--name",
        "wt-stuck",
    ]);
    assert!(!ok, "真实目录残留时必须报错而非虚报成功: {out}");
    assert!(real.exists(), "真实目录必须仍在");
    assert!(out.contains("still present"), "错误需说明残留: {out}");
    drop(held);
    let _ = std::fs::remove_dir_all(&real);
}

#[test]
fn worktree_remove_clears_real_dir_when_free() {
    let base = tempfile::tempdir().unwrap();
    let repo = init_repo(base.path(), "alpha");
    let store = base.path().join("store");
    let real = store.join("cas-wt").join("wt-gone");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(real.join("file.txt"), "data").unwrap();
    // 不传 --pipe：RemoveCas 管道不可达（daemon 离线）必须被忽略，
    // 随后重试删除 + prune 兜底把真实目录清干净。
    let (ok, out) = run_wtfs(&[
        "worktree-remove",
        "--repo",
        repo.to_str().unwrap(),
        "--store-root",
        store.to_str().unwrap(),
        "--name",
        "wt-gone",
    ]);
    assert!(ok, "无句柄占用时必须删除成功: {out}");
    assert!(!real.exists(), "真实目录必须被清理");
}

#[test]
fn status_all_lists_live_daemons_json() {
    let (ok, out) = run_wtfs(&["status", "--all", "--json"]);
    assert!(ok, "status --all --json failed: {out}");
    let value: Value =
        serde_json::from_str(out.trim()).expect("stdout must be a single JSON document");
    assert_eq!(value["ok"], Value::Bool(true), "{value}");
    assert!(value["daemons"].is_array(), "{value}");
}

#[test]
fn fallback_git_worktree_is_recognized_and_removed_cleanly() {
    let base = tempfile::tempdir().unwrap();
    let repo = init_repo(base.path(), "fallback");
    let store = base.path().join("store");
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "init"]);

    let wt_path = repo.join(".tower").join("worktrees").join("wt-fallback");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/fallback",
            wt_path.to_str().unwrap(),
            "HEAD",
        ],
    );
    assert!(wt_path.join(".git").is_file());

    // 其他仓库的伪造 .git 文件绝不能通过本仓校验。
    let other = init_repo(base.path(), "other");
    git(&other, &["config", "user.email", "test@example.com"]);
    git(&other, &["config", "user.name", "Test"]);
    std::fs::write(other.join("a.txt"), "x\n").unwrap();
    git(&other, &["add", "a.txt"]);
    git(&other, &["commit", "-q", "-m", "init"]);
    let foreign_wt = repo.join(".tower").join("worktrees").join("wt-foreign");
    git(
        &other,
        &[
            "worktree",
            "add",
            "-b",
            "feat/foreign",
            foreign_wt.to_str().unwrap(),
            "HEAD",
        ],
    );

    let status = run_wtfs_json(&[
        "worktree-status",
        "--repo",
        repo.to_str().unwrap(),
        "--store-root",
        store.to_str().unwrap(),
        "--name",
        "wt-fallback",
        "--json",
    ]);
    assert_eq!(status["registered"], Value::Bool(true), "{status}");
    assert_eq!(status["source"].as_str(), Some("git-fallback"), "{status}");

    let foreign_status = run_wtfs_json(&[
        "worktree-status",
        "--repo",
        repo.to_str().unwrap(),
        "--store-root",
        store.to_str().unwrap(),
        "--name",
        "wt-foreign",
        "--json",
    ]);
    assert_eq!(
        foreign_status["registered"],
        Value::Bool(false),
        "{foreign_status}"
    );
    git(&other, &["worktree", "remove", "--force", foreign_wt.to_str().unwrap()]);

    let (ok, out) = run_wtfs(&[
        "worktree-remove",
        "--repo",
        repo.to_str().unwrap(),
        "--store-root",
        store.to_str().unwrap(),
        "--name",
        "wt-fallback",
    ]);
    assert!(ok, "worktree-remove 必须清掉回退 git worktree: {out}");
    assert!(!wt_path.exists(), "回退目录必须已删除");

    let status_after = run_wtfs_json(&[
        "worktree-status",
        "--repo",
        repo.to_str().unwrap(),
        "--store-root",
        store.to_str().unwrap(),
        "--name",
        "wt-fallback",
        "--json",
    ]);
    assert_eq!(status_after["registered"], Value::Bool(false), "{status_after}");
}
