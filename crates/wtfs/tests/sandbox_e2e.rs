//! 主力档沙箱（Namespace + `pivot_root` + `.git` Quarantine）对抗性与端到端集成测试
//! （规格 `specs/20261225-sandbox-tier2-plan.md` §4.2）。
//!
//! 说明：
//! - `sandbox_detect_json_contract` 与 `gc_cleans_stale_sandbox_dirs_and_respects_active_exec_lock`
//!   在任何环境（含禁用 `unshare` 的受限容器）下始终执行；
//! - 其余 7 个命名空间实测用例先经 `wtfs sandbox-detect --json` 判定：若宿主允许
//!   非特权 Namespace 则全量运行；若处于受限容器且未设 `WTFS_REQUIRE_SANDBOX_E2E=1`
//!   则优雅跳过（设为 `1` 时强制断言宿主必须支持，避免漏跑）。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::time::Instant;

use wtfs::fs_ops::FileLock;
use wtfs::git;
use wtfs::sandbox::SandboxDetectReport;

fn wtfs_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_wtfs"))
}

/// XFS（支持 FICLONE）测试临时根：`target/test-tmp`。
fn cow_tempdir(label: &str) -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    fs::create_dir_all(&root).unwrap();
    let root = fs::canonicalize(&root).unwrap();
    tempfile::Builder::new()
        .prefix(&format!("wtfs-sb-e2e-{label}-"))
        .tempdir_in(root)
        .unwrap()
}

fn git_run(repo: &Path, args: &[&str]) {
    git::git_run(args, Some(repo), git::DEFAULT_GIT_TIMEOUT).unwrap();
}

fn init_cow_repo(dir: &Path) -> PathBuf {
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git::git_run(
        &["init", "-q", "-b", "main", repo.to_str().unwrap()],
        None,
        git::DEFAULT_GIT_TIMEOUT,
    )
    .unwrap();
    fs::write(repo.join(".gitignore"), ".venv/\ntarget/\n.tower/\n").unwrap();
    fs::write(repo.join("hello.txt"), "hello\n").unwrap();
    git_run(&repo, &["add", "-A"]);
    git_run(
        &repo,
        &[
            "-c",
            "user.email=wtfs-e2e@example.invalid",
            "-c",
            "user.name=wtfs-e2e",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    fs::create_dir_all(repo.join(".tower/comms")).unwrap();
    fs::canonicalize(&repo).unwrap()
}

fn detect_sandbox() -> SandboxDetectReport {
    let out = Command::new(wtfs_bin())
        .args(["sandbox-detect", "--json"])
        .output()
        .expect("运行 wtfs sandbox-detect 失败");
    assert!(
        out.status.success(),
        "sandbox-detect 退出码必须恒 0: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("sandbox-detect JSON 解析失败")
}

/// 若当前环境禁用非特权 Namespace，按 `WTFS_REQUIRE_SANDBOX_E2E` 决定失败还是跳过。
fn require_sandbox_or_skip() -> bool {
    let report = detect_sandbox();
    if report.supported {
        return true;
    }
    if std::env::var("WTFS_REQUIRE_SANDBOX_E2E").ok().as_deref() == Some("1") {
        panic!("WTFS_REQUIRE_SANDBOX_E2E=1 但宿主不支持主力档沙箱: {report:?}");
    }
    eprintln!(
        "skipping sandbox namespace test (host sandbox unsupported: {:?})",
        report.reason
    );
    false
}

fn count_files_recursive(dir: &Path) -> u64 {
    let Ok(read) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in read.flatten() {
        let path = entry.path();
        if let Ok(ft) = entry.file_type() {
            if ft.is_dir() {
                total += count_files_recursive(&path);
            } else if ft.is_file() {
                total += 1;
            }
        }
    }
    total
}

fn wtfs_add(repo: &Path, name: &str, branch: Option<&str>, create_branch: bool) {
    let mut cmd = Command::new(wtfs_bin());
    cmd.args([
        "worktree-add",
        "--repo",
        repo.to_str().unwrap(),
        "--name",
        name,
        "--base",
        "HEAD",
    ]);
    if let Some(b) = branch {
        cmd.args(["--branch", b]);
    }
    if create_branch {
        cmd.arg("--create-branch");
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "worktree-add {name} 失败: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn sandbox_detect_json_contract() {
    let report = detect_sandbox();
    if report.supported {
        assert!(report.user_ns && report.mount_ns && report.pid_ns && report.pivot_root);
        assert!(report.reason.is_none());
    } else {
        assert!(report.reason.is_some());
    }
}

#[test]
fn gc_cleans_stale_sandbox_dirs_and_respects_active_exec_lock() {
    let tmp = cow_tempdir("gc-sandbox");
    let repo = init_cow_repo(tmp.path());
    let store = repo.join(".git/wtfs");
    let dead_sb = store.join("sandbox/wt-dead");
    let active_sb = store.join("sandbox/wt-active");
    fs::create_dir_all(dead_sb.join("objects")).unwrap();
    fs::create_dir_all(active_sb.join("objects")).unwrap();
    fs::write(dead_sb.join("objects/dummy"), b"x").unwrap();
    fs::write(active_sb.join("objects/dummy"), b"y").unwrap();

    // 模拟 wt-active 正在执行中：持有 locks/exec-wt-active.lock。
    let _active_lock =
        FileLock::acquire_exclusive(&store.join("locks/exec-wt-active.lock")).unwrap();

    let out = Command::new(wtfs_bin())
        .args(["gc", "--repo", repo.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "wtfs gc 失败: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["report"]["removed_sandbox_dirs"], 1);
    assert!(!dead_sb.exists(), "无锁遗留 sandbox 目录应被 GC 清理");
    assert!(active_sb.exists(), "持锁活跃 sandbox 目录绝不可误删");
}

#[test]
fn sandbox_view_isolation_and_home_secret_hiding() {
    if !require_sandbox_or_skip() {
        return;
    }
    let tmp = cow_tempdir("view-iso");
    let repo = init_cow_repo(tmp.path());
    // 主仓独有未提交文件（绝不能在沙箱内看见）。
    fs::write(repo.join("main-only-uncommitted.txt"), "host-secret\n").unwrap();
    wtfs_add(&repo, "wt-1", None, false);

    // 构造模拟 $HOME：含敏感凭据（应隐藏）与 ~/.cargo 工具链（应分层只读 + 允许写 .package-cache）。
    let fake_home = tmp.path().join("fake-home");
    fs::create_dir_all(fake_home.join(".ssh")).unwrap();
    fs::write(fake_home.join(".ssh/id_rsa"), "PRIVATE KEY").unwrap();
    fs::create_dir_all(fake_home.join("other-project")).unwrap();
    fs::write(fake_home.join("other-project/secret.txt"), "other").unwrap();
    fs::create_dir_all(fake_home.join(".cargo/bin")).unwrap();
    fs::write(fake_home.join(".cargo/config.toml"), "[net]\noffline = true\n").unwrap();
    fs::write(fake_home.join(".cargo/credentials.toml"), "token = \"LEAK\"\n").unwrap();

    // 宿主机 /tmp 哨兵文件。
    let host_tmp_sentinel = format!("/tmp/wtfs-host-sentinel-{}", std::process::id());
    fs::write(&host_tmp_sentinel, "host-tmp").unwrap();

    let script = format!(
        r#"
set -e
test "$(pwd)" = "{repo}"
test -f "{repo}/hello.txt"
test ! -e "{repo}/main-only-uncommitted.txt"
test ! -e "$HOME/.ssh/id_rsa"
test ! -e "$HOME/other-project/secret.txt"
test ! -e "$HOME/.cargo/credentials.toml"
test ! -e "{host_tmp}"
test -f "$HOME/.cargo/config.toml"
# ~/.cargo/config.toml 必须只读，写入失败；而 ~/.cargo/.package-cache 在可写 tmpfs 上可建锁。
if (echo hijack >> "$HOME/.cargo/config.toml") 2>/dev/null; then
    echo "FAIL: cargo config.toml was writable" >&2
    exit 1
fi
echo lock > "$HOME/.cargo/.package-cache"
echo "VIEW_OK"
"#,
        repo = repo.display(),
        host_tmp = host_tmp_sentinel,
    );

    let out = Command::new(wtfs_bin())
        .env("HOME", &fake_home)
        .args([
            "exec",
            "--repo",
            repo.to_str().unwrap(),
            "--name",
            "wt-1",
            "--json",
            "--",
            "sh",
            "-c",
            &script,
        ])
        .output()
        .unwrap();
    let _ = fs::remove_file(&host_tmp_sentinel);

    assert!(
        out.status.success(),
        "view isolation failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json["stdout"].as_str().unwrap().contains("VIEW_OK"));
    assert!(
        !fake_home.join(".cargo/.package-cache").exists(),
        "沙箱内写入的 .package-cache 应落在内存 tmpfs，绝不写穿到宿主 $HOME"
    );
}

#[test]
fn sandbox_anti_umount_and_dot_git_immutability() {
    if !require_sandbox_or_skip() {
        return;
    }
    let tmp = cow_tempdir("anti-umount");
    let repo = init_cow_repo(tmp.path());
    wtfs_add(&repo, "wt-1", None, false);
    wtfs_add(&repo, "wt-2", None, false);

    let script = format!(
        r#"
set -e
# 1. 工作区 .git 单文件 RO 挂载点禁止改写、删除与 rename 调包。
if (echo evil > "{repo}/.git") 2>/dev/null; then echo "FAIL write .git" >&2; exit 1; fi
if rm -f "{repo}/.git" 2>/dev/null; then echo "FAIL rm .git" >&2; exit 1; fi
echo "gitdir: /tmp/fake" > /tmp/fake-git
if mv /tmp/fake-git "{repo}/.git" 2>/dev/null; then echo "FAIL mv .git" >&2; exit 1; fi

# 2. 受控 git-common 中 config / config.worktree / hooks 不可写，wtfs 模板池与兄弟 wt-2 不可见。
if (echo evil >> /run/wtfs/git-common/config) 2>/dev/null; then echo "FAIL write config" >&2; exit 1; fi
if (echo evil > /run/wtfs/git-common/worktrees/wt-1/config.worktree) 2>/dev/null; then echo "FAIL write config.worktree" >&2; exit 1; fi
if (echo evil > /run/wtfs/git-common/hooks/post-checkout) 2>/dev/null; then echo "FAIL write hook" >&2; exit 1; fi
test ! -e /run/wtfs/git-common/wtfs
test ! -e /run/wtfs/git-common/worktrees/wt-2

# 3. 验证 Capability 已全清零：尝试通过 ctypes 调用 umount2 卸载 .git 必须报 EPERM。
python3 -c '
import ctypes, errno, sys
libc = ctypes.CDLL("libc.so.6", use_errno=True)
rc = libc.umount2(b"{repo}/.git", 0)
err = ctypes.get_errno()
assert rc != 0 and err == errno.EPERM, f"expected EPERM, got rc={{rc}} err={{err}}"
'
echo "IMMUTABLE_OK"
"#,
        repo = repo.display(),
    );

    let out = Command::new(wtfs_bin())
        .args([
            "exec",
            "--repo",
            repo.to_str().unwrap(),
            "--name",
            "wt-1",
            "--json",
            "--",
            "sh",
            "-c",
            &script,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "anti-umount failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json["stdout"].as_str().unwrap().contains("IMMUTABLE_OK"));
    // 宿主侧 0 字节 config.worktree 哨兵应已被清理。
    assert!(!repo.join(".git/worktrees/wt-1/config.worktree").exists());
}

#[test]
fn sandbox_git_commit_quarantine_and_branch_hijack_blocked() {
    if !require_sandbox_or_skip() {
        return;
    }
    let tmp = cow_tempdir("quarantine-git");
    let repo = init_cow_repo(tmp.path());
    let main_before = git::resolve_commit(&repo, "main").unwrap();
    wtfs_add(&repo, "wt-1", Some("task-1"), true);

    let script = r#"
set -e
test -z "$(git status --porcelain)"
echo "agent-edit" >> hello.txt
git add hello.txt
git -c user.name=agent -c user.email=agent@example.invalid commit -q -m "legit-sandbox-commit"
# 绕过 git branch 保护，直接用底层 plumbing 越权篡改 main、打恶意 tag 并篡改 worktree HEAD 指向 main。
git update-ref refs/heads/main HEAD
git tag evil-tag HEAD
printf 'ref: refs/heads/main\n' > /run/wtfs/git-common/worktrees/wt-1/HEAD
echo "COMMIT_OK"
"#;

    let out = Command::new(wtfs_bin())
        .args([
            "exec",
            "--repo",
            repo.to_str().unwrap(),
            "--name",
            "wt-1",
            "--json",
            "--",
            "sh",
            "-c",
            script,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "quarantine commit failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json["promoted_objects"].as_u64().unwrap() >= 3);
    assert_eq!(json["updated_branch"].as_str(), Some("task-1"));
    let blocked: Vec<String> = json["blocked_ref_mutations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert!(blocked.iter().any(|s| s == "refs/heads/main"), "{blocked:?}");
    assert!(
        blocked.iter().any(|s| s == "refs/tags/evil-tag"),
        "{blocked:?}"
    );
    assert!(
        blocked.iter().any(|s| s == "HEAD->refs/heads/main"),
        "{blocked:?}"
    );

    // 宿主验证：main 纹丝不动、evil-tag 不存在、wt-1 HEAD 已恢复回 task-1、task-1 已原子提升且提交完整可读。
    assert_eq!(git::resolve_commit(&repo, "main").unwrap(), main_before);
    assert_eq!(
        fs::read_to_string(repo.join(".git/worktrees/wt-1/HEAD"))
            .unwrap()
            .trim(),
        "ref: refs/heads/task-1"
    );
    let tags = git::git_output(&["tag", "-l"], Some(&repo), git::DEFAULT_GIT_TIMEOUT).unwrap();
    assert!(tags.is_empty(), "恶意 tag 不得进入宿主: {tags}");
    let subject = git::git_output(
        &["log", "-1", "--format=%s", "task-1"],
        Some(&repo),
        git::DEFAULT_GIT_TIMEOUT,
    )
    .unwrap();
    assert_eq!(subject, "legit-sandbox-commit");
}

#[test]
fn sandbox_same_path_venv_shebang_hits_cow_copy() {
    if !require_sandbox_or_skip() {
        return;
    }
    let tmp = cow_tempdir("venv-shebang");
    let repo = init_cow_repo(tmp.path());

    // 在主仓构造带绝对路径 shebang 的模拟 .venv/bin 脚本（代表 Python .venv/bin/pytest）。
    let venv_bin = repo.join(".venv/bin");
    fs::create_dir_all(&venv_bin).unwrap();
    fs::write(repo.join(".venv/marker.txt"), "host-original\n").unwrap();
    let interp = venv_bin.join("fake-py");
    fs::write(
        &interp,
        format!(
            "#!/bin/sh\ncat \"{}/.venv/marker.txt\"\n",
            repo.display()
        ),
    )
    .unwrap();
    let tool = venv_bin.join("run-tool");
    fs::write(&tool, format!("#!{}\nignored\n", interp.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&interp, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();

    // worktree-add 会经 FICLONE 预热 .venv/。
    wtfs_add(&repo, "wt-v", None, false);

    let script = format!(
        r#"
set -e
echo "sandbox-cow-copy" > "{repo}/.venv/marker.txt"
"{repo}/.venv/bin/run-tool"
"#,
        repo = repo.display(),
    );
    let out = Command::new(wtfs_bin())
        .args([
            "exec",
            "--repo",
            repo.to_str().unwrap(),
            "--name",
            "wt-v",
            "--json",
            "--",
            "sh",
            "-c",
            &script,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "venv shebang test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["stdout"].as_str().unwrap().trim(), "sandbox-cow-copy");
    // 宿主主仓 .venv/marker.txt 纹丝不动（CoW extent 分裂 + 同路径挂载隔离）。
    assert_eq!(
        fs::read_to_string(repo.join(".venv/marker.txt")).unwrap(),
        "host-original\n"
    );
}

#[test]
fn sandbox_pid_ns_reaps_detached_daemons_and_enforces_timeout() {
    if !require_sandbox_or_skip() {
        return;
    }
    let tmp = cow_tempdir("pid-reap");
    let repo = init_cow_repo(tmp.path());
    wtfs_add(&repo, "wt-p", None, false);

    let marker = format!("WTFS_ORPHAN_MARKER_{}", std::process::id());
    // 1. 沙箱内派生脱离会话的后台睡眠进程，主命令立即返回 → PID NS 必须瞬间收割。
    let script = format!(
        "setsid sh -c 'exec -a {marker} sleep 300' >/dev/null 2>&1 </dev/null & sleep 0.05; echo DONE"
    );
    let out = Command::new(wtfs_bin())
        .args([
            "exec",
            "--repo",
            repo.to_str().unwrap(),
            "--name",
            "wt-p",
            "--json",
            "--",
            "sh",
            "-c",
            &script,
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    // 扫描宿主机 /proc/*/cmdline 确认 0 残留。
    let mut survivors = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        if let Ok(cmdline) = fs::read(entry.path().join("cmdline")) {
            if String::from_utf8_lossy(&cmdline).contains(&marker) {
                survivors.push(entry.file_name());
            }
        }
    }
    assert!(
        survivors.is_empty(),
        "PID Namespace 退出后不应有残留孤儿进程: {survivors:?}"
    );

    // 2. 超时强杀测试：1 秒超时应以 124 退出且耗时 < 5s。
    let started = Instant::now();
    let out = Command::new(wtfs_bin())
        .args([
            "exec",
            "--repo",
            repo.to_str().unwrap(),
            "--name",
            "wt-p",
            "--timeout-secs",
            "1",
            "--json",
            "--",
            "sh",
            "-c",
            "sleep 60 & wait",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124));
    assert!(started.elapsed().as_secs() < 5);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["timed_out"], true);
}

#[test]
fn sandbox_offline_concurrent_same_port_binding() {
    if !require_sandbox_or_skip() {
        return;
    }
    let tmp = cow_tempdir("net-port");
    let repo = init_cow_repo(tmp.path());
    wtfs_add(&repo, "wt-n1", None, false);
    wtfs_add(&repo, "wt-n2", None, false);

    // 两个并发 --offline 沙箱同时绑定同一个 127.0.0.1:18923 端口通信并保持 350ms。
    let py = r#"
import socket, threading, time
srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 18923))
srv.listen(1)
def accept_one():
    conn, _ = srv.accept()
    data = conn.recv(16)
    conn.sendall(b"pong:" + data)
    time.sleep(0.35)
    conn.close()
t = threading.Thread(target=accept_one)
t.start()
cli = socket.create_connection(("127.0.0.1", 18923), timeout=2)
cli.sendall(b"ping")
resp = cli.recv(16)
assert resp == b"pong:ping", resp
t.join()
cli.close()
srv.close()
print("PORT_OK")
"#;

    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for name in ["wt-n1", "wt-n2"] {
        let barrier = Arc::clone(&barrier);
        let repo = repo.clone();
        let py = py.to_owned();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            Command::new(wtfs_bin())
                .args([
                    "exec",
                    "--repo",
                    repo.to_str().unwrap(),
                    "--name",
                    name,
                    "--offline",
                    "--json",
                    "--",
                    "python3",
                    "-c",
                    &py,
                ])
                .output()
                .unwrap()
        }));
    }

    for h in handles {
        let out = h.join().unwrap();
        assert!(
            out.status.success(),
            "并发 --offline 同端口绑定应全部成功: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(json["stdout"].as_str().unwrap().contains("PORT_OK"));
    }
}

#[test]
fn sandbox_try_transactional_success_and_zero_residue_rollback() {
    if !require_sandbox_or_skip() {
        return;
    }
    let tmp = cow_tempdir("try-txn");
    let repo = init_cow_repo(tmp.path());
    let objects_before = count_files_recursive(&repo.join(".git/objects"));

    // 1. 失败事务：沙箱内产生新 commit 后非零退出 → 零分支、零 worktree、主仓 objects 零增长。
    let out = Command::new(wtfs_bin())
        .args([
            "try",
            "--repo",
            repo.to_str().unwrap(),
            "--branch",
            "feat/try-fail",
            "--create-branch",
            "--json",
            "--",
            "sh",
            "-c",
            "echo doomed > doomed.txt && git add doomed.txt && git -c user.name=t -c user.email=t@e commit -q -m doomed && exit 7",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["rolled_back"], true);
    assert_eq!(json["exec"]["promoted_objects"], 0);
    assert_eq!(
        count_files_recursive(&repo.join(".git/objects")),
        objects_before,
        "失败的 wtfs try 绝不得向主仓 .git/objects 泄漏松散对象"
    );
    let branches = git::git_output(&["branch", "--list", "feat/try-fail"], Some(&repo), git::DEFAULT_GIT_TIMEOUT).unwrap();
    assert!(branches.is_empty(), "失败事务分支应已自动删除");

    // 2. 成功事务：退出码 0 → 归并对象并保留分支 feat/try-ok，同时自动清理临时 worktree 目录。
    let out = Command::new(wtfs_bin())
        .args([
            "try",
            "--repo",
            repo.to_str().unwrap(),
            "--branch",
            "feat/try-ok",
            "--create-branch",
            "--json",
            "--",
            "sh",
            "-c",
            "echo ok > ok.txt && git add ok.txt && git -c user.name=t -c user.email=t@e commit -q -m good-try",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "wtfs try success failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["kept"], false);
    assert_eq!(json["rolled_back"], false);
    assert_eq!(json["branch"].as_str(), Some("feat/try-ok"));
    let wt_name = json["name"].as_str().unwrap();
    assert!(!repo.join(".tower/worktrees").join(wt_name).exists());
    let subject = git::git_output(
        &["log", "-1", "--format=%s", "feat/try-ok"],
        Some(&repo),
        git::DEFAULT_GIT_TIMEOUT,
    )
    .unwrap();
    assert_eq!(subject, "good-try");
}
