//! M2-02 端到端集成测试：真实 `wtfs` 二进制 + 库 API 实测（规格 §4.2）。
//!
//! - CoW（FICLONE）相关场景的临时仓库全部建在 workspace 的 `target/e2e-tmp`
//!   （XFS），`TempDir` Drop 自动清理，不污染仓库根；
//! - 非 CoW 分区回退场景建在 `/tmp`（tmpfs）；
//! - 覆盖：10 进程并发 `worktree-add` flock 单飞、故障注入原子回滚、tmpfs 探测
//!   回退、DIRC v2 零重哈希与全链路 git 操作、CLI 全子命令跨平台契约、submodule
//!   与 `.gitattributes`、构建产物预热与 `WTFS_WARMUP=0` 显式关闭。

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use serde_json::Value;
use wtfs::fs_ops;
use wtfs::git;
use wtfs::worktree::{FailInjection, WorktreeAddOptions, worktree_add_with_injection};

/// 被 `wtfs` CLI 驱动的身份配置（子进程 git 提交同样需要）。
const IDENTITY: [&str; 4] = [
    "-c",
    "user.email=wtfs-test@example.invalid",
    "-c",
    "user.name=wtfs-test",
];

// ==== 测试环境辅助 ====

/// XFS（支持 FICLONE）测试临时根：workspace 的 `target/e2e-tmp`。
fn e2e_root() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/e2e-tmp");
    fs::create_dir_all(&root).unwrap();
    fs_ops::normalize_path(&root)
}

fn e2e_tempdir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("wtfs-e2e-{label}-"))
        .tempdir_in(e2e_root())
        .unwrap()
}

fn wtfs_bin() -> &'static OsStr {
    OsStr::new(env!("CARGO_BIN_EXE_wtfs"))
}

/// 运行 `wtfs [args]` 子进程并采集输出。
fn run_wtfs<S: AsRef<OsStr>>(args: &[S]) -> Output {
    Command::new(wtfs_bin())
        .args(args)
        .output()
        .expect("wtfs 二进制应可执行")
}

/// 在指定工作目录运行 `wtfs [args]`（模拟用户在仓外/仓内子目录执行）。
fn run_wtfs_in<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Output {
    Command::new(wtfs_bin())
        .args(args)
        .current_dir(dir)
        .output()
        .expect("wtfs 二进制应可执行")
}

/// 运行 `wtfs [args]` 并附加一个环境变量（如 `WTFS_WARMUP=0`）。
fn run_wtfs_with_env<S: AsRef<OsStr>>(args: &[S], key: &str, value: &str) -> Output {
    Command::new(wtfs_bin())
        .args(args)
        .env(key, value)
        .output()
        .expect("wtfs 二进制应可执行")
}

/// 断言子进程成功并把 stdout 整体解析为一段纯 JSON。
fn assert_success_json(output: &Output, label: &str) -> Value {
    assert!(
        output.status.success(),
        "{label} 应退出 0，实际 {:?}；stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "{label} stdout 应为一段纯 JSON: {err}; stdout={:?}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// `git status --porcelain` 的原始字节输出（保留行首空格）。
fn porcelain(wt: &Path, args: &[&str]) -> String {
    let mut all: Vec<&str> = vec!["status", "--porcelain"];
    all.extend_from_slice(args);
    String::from_utf8_lossy(
        &git::git_output_bytes(&all, Some(wt), git::DEFAULT_GIT_TIMEOUT).unwrap(),
    )
    .into_owned()
}

fn git_run(args: &[&str], cwd: Option<&Path>) {
    git::git_run(args, cwd, git::DEFAULT_GIT_TIMEOUT).unwrap();
}

fn commit_all(repo: &Path, message: &str) -> String {
    git_run(&["add", "-A"], Some(repo));
    let mut args: Vec<&str> = IDENTITY.to_vec();
    args.extend_from_slice(&["commit", "-q", "-m", message]);
    git_run(&args, Some(repo));
    git::resolve_commit(repo, "HEAD").unwrap()
}

/// 建最小测试仓库（两个跟踪文件）+ `.tower/comms` 工作区（detect 需要）。
fn init_repo(dir: &Path, name: &str) -> PathBuf {
    let repo = dir.join(name);
    fs::create_dir_all(&repo).unwrap();
    git_run(&["init", "-q", "-b", "main", repo.to_str().unwrap()], None);
    fs::write(repo.join("a.txt"), "alpha\n").unwrap();
    fs::write(repo.join("b.txt"), "beta\n").unwrap();
    commit_all(&repo, "init");
    fs::create_dir_all(repo.join(".tower/comms")).unwrap();
    repo
}

fn worktrees_mount(repo: &Path) -> PathBuf {
    repo.join(".tower").join("worktrees")
}

fn wt_path(repo: &Path, name: &str) -> PathBuf {
    worktrees_mount(repo).join(name)
}

/// `git worktree list --porcelain` 是否包含给定 worktree 路径。
fn worktree_registered(repo: &Path, wt: &Path) -> bool {
    let list = git::git_output(
        &["worktree", "list", "--porcelain"],
        Some(repo),
        git::DEFAULT_GIT_TIMEOUT,
    )
    .unwrap();
    list.contains(&wt.display().to_string())
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    git::git_run(
        &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
        Some(repo),
        git::DEFAULT_GIT_TIMEOUT,
    )
    .is_ok()
}

fn set_mtime(path: &Path, secs: i64, nanos: i64) {
    let file = fs::File::open(path).unwrap();
    fs_ops::set_mtime_fd(&file, secs, nanos).unwrap();
}

fn mtime_of(path: &Path) -> (i64, i64) {
    let meta = fs::symlink_metadata(path).unwrap();
    let delta = meta
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    (delta.as_secs() as i64, delta.subsec_nanos() as i64)
}

// ==== 1. 10 进程并发 worktree-add（flock 单飞） ====

#[test]
fn concurrent_ten_process_worktree_add_single_flight() {
    let dir = e2e_tempdir("concurrent10");
    let repo = init_repo(dir.path(), "repo");
    // 新 commit：模板池必然冷启动（同 commit 旧模板不存在）。
    fs::write(repo.join("c.txt"), "gamma\n").unwrap();
    let base = commit_all(&repo, "second");

    const N: usize = 10;
    let barrier = Arc::new(Barrier::new(N));
    let mut handles = Vec::new();
    for index in 0..N {
        let barrier = Arc::clone(&barrier);
        let repo = repo.clone();
        handles.push(thread::spawn(move || {
            let name = format!("wt-{index}");
            let branch = format!("task-{index}");
            barrier.wait(); // 同步点：10 个子进程同时起跑。
            Command::new(wtfs_bin())
                .args([
                    OsStr::new("worktree-add"),
                    OsStr::new("--repo"),
                    repo.as_os_str(),
                    OsStr::new("--name"),
                    OsStr::new(&name),
                    OsStr::new("--base"),
                    OsStr::new("HEAD"),
                    OsStr::new("--branch"),
                    OsStr::new(&branch),
                    OsStr::new("--create-branch"),
                    OsStr::new("--json"),
                ])
                .output()
                .expect("spawn wtfs")
        }));
    }

    let mut fresh = 0;
    let mut reused = 0;
    for handle in handles {
        let output = handle.join().unwrap();
        let value = assert_success_json(&output, "concurrent worktree-add");
        assert_eq!(value["ok"], true, "json: {value}");
        assert_eq!(value["state"], "ready");
        assert_eq!(value["commit"], base);
        if value["template_reused"] == false {
            fresh += 1;
        } else {
            reused += 1;
        }
    }
    assert_eq!(fresh, 1, "flock 单飞：同一新 commit 应恰好构建一次模板");
    assert_eq!(reused, N - 1);

    // 10 个 worktree 全部干净可用。
    for index in 0..N {
        let name = format!("wt-{index}");
        let wt = wt_path(&repo, &name);
        let status = porcelain(&wt, &[]);
        assert!(status.is_empty(), "{name} status 应为空: {status:?}");
        assert_eq!(
            fs::read_to_string(wt.join("c.txt")).unwrap(),
            "gamma\n",
            "{name} 内容应与 HEAD 一致"
        );
    }

    // worktree-status --json 报告 registered: true / source: "cow"。
    let output = run_wtfs(&[
        "worktree-status",
        "--repo",
        repo.to_str().unwrap(),
        "--name",
        "wt-3",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-status");
    assert_eq!(value["registered"], true);
    assert_eq!(value["source"], "cow");
}

// ==== 2. 中途失败原子回滚 ====

#[test]
fn fail_injection_rollback_leaves_zero_residue() {
    let dir = e2e_tempdir("rollback-e2e");
    let repo = init_repo(dir.path(), "repo");
    let git_common_dir = fs_ops::normalize_path(&repo.join(".git"));
    let store_root = git_common_dir.join("wtfs");

    for (index, injection) in [
        FailInjection::AfterGitWorktreeAdd,
        FailInjection::AfterClone,
        FailInjection::AfterWriteIndex,
        FailInjection::AfterWarmup,
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("wt-fail-{index}");
        let branch = format!("task-fail-{index}");
        let options = WorktreeAddOptions {
            repo_root: &repo,
            git_common_dir: &git_common_dir,
            store_root: &store_root,
            name: &name,
            base: "HEAD",
            branch: Some(&branch),
            create_branch: true,
        };
        let error = worktree_add_with_injection(&options, injection).expect_err("注入点必须失败");
        assert!(
            error.to_string().contains("fail-injection"),
            "{injection:?}: {error:?}"
        );
        // 目录零残留 + 注册零残留 + 本次新建分支已删。
        assert!(
            fs::symlink_metadata(wt_path(&repo, &name)).is_err(),
            "{name} 目录应已回滚"
        );
        assert!(
            !worktree_registered(&repo, &wt_path(&repo, &name)),
            "{name} 注册应已清除"
        );
        assert!(
            !branch_exists(&repo, &branch),
            "新建分支 {branch} 应已被回滚删除"
        );
    }

    // 原有分支绝不被误删：先建分支，再以 --create-branch 请求同名分支。
    git_run(&["branch", "dup"], Some(&repo));
    let options = WorktreeAddOptions {
        repo_root: &repo,
        git_common_dir: &git_common_dir,
        store_root: &store_root,
        name: "wt-dup",
        base: "HEAD",
        branch: Some("dup"),
        create_branch: true,
    };
    assert!(worktree_add_with_injection(&options, FailInjection::None).is_err());
    assert!(branch_exists(&repo, "dup"), "原有分支 dup 绝不被误删");
    assert!(!worktree_registered(&repo, &wt_path(&repo, "wt-dup")));
    assert!(fs::symlink_metadata(wt_path(&repo, "wt-dup")).is_err());

    // CLI 层同一场景：非零退出码 + 零残留。
    let output = run_wtfs(&[
        "worktree-add",
        "--repo",
        repo.to_str().unwrap(),
        "--name",
        "wt-dup-cli",
        "--base",
        "HEAD",
        "--branch",
        "dup",
        "--create-branch",
    ]);
    assert!(
        !output.status.success(),
        "CLI 层 --create-branch 已存在分支应非零退出"
    );
    assert!(branch_exists(&repo, "dup"));
    assert!(!worktree_registered(&repo, &wt_path(&repo, "wt-dup-cli")));
    assert!(fs::symlink_metadata(wt_path(&repo, "wt-dup-cli")).is_err());
}

// ==== 3. 非 CoW 分区（/tmp tmpfs）探测回退 ====

#[test]
fn detect_on_tmpfs_partition_reports_cow_not_supported() {
    let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
    // 环境非 tmpfs 时无从验证（可移植性跳过）。
    if fs_ops::fs_type_name(dir.path()).as_deref() != Some("tmpfs") {
        return;
    }
    let repo = init_repo(dir.path(), "repo");
    let output = run_wtfs(&["detect", "--repo", repo.to_str().unwrap(), "--json"]);
    // 退出码恒 0（即使 supported: false）。
    let value = assert_success_json(&output, "detect on tmpfs");
    assert_eq!(value["supported"], false, "json: {value}");
    assert_eq!(value["reason"], "cow-not-supported");
    assert_eq!(value["pipe_name"], Value::Null);
}

// ==== 4. DIRC v2 零重哈希与全链路 git 操作 ====

#[test]
fn dirc_v2_zero_rehash_and_full_git_chain() {
    let dir = e2e_tempdir("dirc");
    let repo = init_repo(dir.path(), "repo");
    // 内容覆盖：常规、空文件、可执行、符号链接、嵌套子目录。
    fs::write(repo.join("empty.txt"), "").unwrap();
    fs::create_dir_all(repo.join("nested/dir")).unwrap();
    fs::write(repo.join("nested/dir/script.sh"), "#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(
        repo.join("nested/dir/script.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::os::unix::fs::symlink("a.txt", repo.join("link.lnk")).unwrap();
    commit_all(&repo, "rich content");

    let base = git::resolve_commit(&repo, "HEAD").unwrap();

    let output = run_wtfs(&[
        "worktree-add",
        "--repo",
        repo.to_str().unwrap(),
        "--name",
        "wt-dirc",
        "--base",
        "HEAD",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-add");
    assert_eq!(value["branch"], Value::Null, "detached: {value}");
    assert_eq!(value["commit"], base);

    let wt = wt_path(&repo, "wt-dirc");

    // diff-files 为空（index 与工作树 100% 对齐）。
    let diff = git::git_output(&["diff-files"], Some(&wt), git::DEFAULT_GIT_TIMEOUT).unwrap();
    assert!(diff.is_empty(), "diff-files 应为空: {diff:?}");

    // index 条目与 HEAD 树逐条一致（mode/sha/stage/路径）。
    let head_tree = git::git_output(
        &["ls-tree", "-r", "HEAD"],
        Some(&repo),
        git::DEFAULT_GIT_TIMEOUT,
    )
    .unwrap();
    let ls_files =
        git::git_output(&["ls-files", "-s"], Some(&wt), git::DEFAULT_GIT_TIMEOUT).unwrap();
    let tree_lines: Vec<String> = head_tree
        .lines()
        .map(|line| {
            // `100644 blob <sha>\t<path>` → `<mode> <sha> 0\t<path>`
            let (meta, path) = line.split_once('\t').unwrap();
            let mut fields = meta.split(' ');
            let mode = fields.next().unwrap();
            let sha = fields.nth(1).unwrap();
            format!("{mode} {sha} 0\t{path}")
        })
        .collect();
    let index_lines: Vec<String> = ls_files.lines().map(str::to_owned).collect();
    assert_eq!(index_lines, tree_lines, "index 条目必须与 HEAD 树一致");

    // update-index --refresh 不改动 index 内容与 mtime（零 racily-clean 最强信号）。
    let wt_gitdir = PathBuf::from(
        git::git_output(
            &["rev-parse", "--git-dir"],
            Some(&wt),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap(),
    );
    let index_path = if wt_gitdir.is_absolute() {
        wt_gitdir.clone()
    } else {
        wt.join(&wt_gitdir)
    }
    .join("index");
    let before_bytes = fs::read(&index_path).unwrap();
    let before_mtime = fs::metadata(&index_path).unwrap().modified().unwrap();
    git_run(&["update-index", "--refresh"], Some(&wt));
    assert_eq!(
        fs::read(&index_path).unwrap(),
        before_bytes,
        "refresh 不应改写 index 字节"
    );
    assert_eq!(
        fs::metadata(&index_path).unwrap().modified().unwrap(),
        before_mtime,
        "refresh 不应改写 index mtime"
    );

    // 编辑 / 删除 / 新增 / 重命名 / 提交全链路。
    fs::write(wt.join("a.txt"), "alpha-v2\n").unwrap();
    assert!(porcelain(&wt, &[]).contains(" M a.txt"), "编辑应可见");
    git_run(&["add", "-A"], Some(&wt));
    let mut args: Vec<&str> = IDENTITY.to_vec();
    args.extend_from_slice(&["commit", "-q", "-m", "wt commit"]);
    git_run(&args, Some(&wt));
    let wt_head =
        git::git_output(&["rev-parse", "HEAD"], Some(&wt), git::DEFAULT_GIT_TIMEOUT).unwrap();
    assert_ne!(wt_head, base, "worktree 内提交应推进 HEAD");
    git_run(&["mv", "b.txt", "renamed.txt"], Some(&wt));
    assert!(
        porcelain(&wt, &[]).contains("renamed.txt"),
        "重命名应被识别: {:?}",
        porcelain(&wt, &[])
    );
    git_run(&["reset", "--hard", "-q", "HEAD"], Some(&wt));
    fs::write(wt.join("untracked.txt"), "new\n").unwrap();
    assert!(porcelain(&wt, &[]).contains("?? untracked.txt"));
    fs::remove_file(wt.join("untracked.txt")).unwrap();
    assert!(porcelain(&wt, &[]).is_empty());

    // 不污染主仓与模板：主仓跟踪树干净、HEAD 未动、模板树内容未变。
    assert!(
        porcelain(&repo, &["--untracked-files=no"]).is_empty(),
        "主仓不得被污染"
    );
    assert_eq!(git::resolve_commit(&repo, "HEAD").unwrap(), base);
    let template_tree = repo.join(".git/wtfs/templates").join(base).join("tree");
    assert_eq!(
        fs::read_to_string(template_tree.join("a.txt")).unwrap(),
        "alpha\n"
    );
    assert_eq!(
        fs::read_to_string(template_tree.join("b.txt")).unwrap(),
        "beta\n"
    );
}

// ==== 5. CLI 全子命令跨平台契约 ====

#[test]
fn cli_all_subcommands_cross_platform_contract() {
    let dir = e2e_tempdir("cli");
    let repo = init_repo(dir.path(), "repo");
    let repo_str = repo.to_str().unwrap();

    // detect --json：XFS + tower 工作区 → supported true。
    let output = run_wtfs(&["detect", "--repo", repo_str, "--json"]);
    let value = assert_success_json(&output, "detect");
    assert_eq!(value["supported"], true, "XFS 上应支持: {value}");

    // worktree-add detached。
    let output = run_wtfs(&[
        "worktree-add",
        "--repo",
        repo_str,
        "--name",
        "wt-1",
        "--base",
        "HEAD",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-add detached");
    assert_eq!(value["ok"], true);
    assert_eq!(value["name"], "wt-1");
    assert_eq!(value["state"], "ready");
    assert_eq!(value["branch"], Value::Null);
    assert_eq!(value["path"], wt_path(&repo, "wt-1").display().to_string());
    assert_eq!(value["commit"].as_str().unwrap().len(), 40);

    // worktree-add 检出已有分支。
    git_run(&["branch", "feature"], Some(&repo));
    let output = run_wtfs(&[
        "worktree-add",
        "--repo",
        repo_str,
        "--name",
        "wt-2",
        "--base",
        "HEAD",
        "--branch",
        "feature",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-add existing branch");
    assert_eq!(value["branch"], "feature");

    // worktree-add --create-branch。
    let output = run_wtfs(&[
        "worktree-add",
        "--repo",
        repo_str,
        "--name",
        "wt-3",
        "--base",
        "HEAD",
        "--branch",
        "nb-1",
        "--create-branch",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-add create branch");
    assert_eq!(value["branch"], "nb-1");
    assert!(branch_exists(&repo, "nb-1"));

    // worktree-status：已注册 / 假目录 / 未注册。
    let output = run_wtfs(&[
        "worktree-status",
        "--repo",
        repo_str,
        "--name",
        "wt-1",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-status registered");
    assert_eq!(value["registered"], true);
    assert_eq!(value["source"], "cow");

    let fake = wt_path(&repo, "wt-fake");
    fs::create_dir_all(&fake).unwrap();
    fs::write(fake.join(".git"), "gitdir: nowhere\n").unwrap();
    let output = run_wtfs(&[
        "worktree-status",
        "--repo",
        repo_str,
        "--name",
        "wt-fake",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-status fake dir");
    assert_eq!(value["registered"], false);

    let output = run_wtfs(&[
        "worktree-status",
        "--repo",
        repo_str,
        "--name",
        "wt-absent",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-status absent");
    assert_eq!(value["ok"], true);
    assert_eq!(value["registered"], false);

    // status --json：模板与活跃 worktree 列表。
    let output = run_wtfs(&["status", "--repo", repo_str, "--json"]);
    let value = assert_success_json(&output, "status");
    assert_eq!(value["ok"], true);
    assert_eq!(value["supported"], true);
    assert!(
        value["templates"].as_array().is_some_and(|t| !t.is_empty()),
        "模板列表非空: {value}"
    );
    let names: Vec<&str> = value["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["wt-1", "wt-2", "wt-3"],
        "活跃 wt-* 列表: {value}"
    );

    // status --all（仓内同单仓）。
    let output = run_wtfs(&["status", "--repo", repo_str, "--all", "--json"]);
    let value = assert_success_json(&output, "status --all in repo");
    assert_eq!(value["ok"], true);
    assert!(!value["templates"].as_array().unwrap().is_empty());

    // 仓外 status --all：{"ok": true, "repos": []} 不报错（cwd 缺省解析到非 git 目录）。
    let outside = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
    // /tmp 意外落在某个 git 仓内时无从验证（可移植性跳过）。
    if git::main_repo_root(outside.path()).is_ok() {
        return;
    }
    let output = run_wtfs_in(outside.path(), &["status", "--all", "--json"]);
    let value = assert_success_json(&output, "status --all outside repo");
    assert_eq!(value, serde_json::json!({ "ok": true, "repos": [] }));

    // template create / update --base。
    let output = run_wtfs(&[
        "template", "create", "--repo", repo_str, "--base", "HEAD", "--json",
    ]);
    let value = assert_success_json(&output, "template create");
    assert_eq!(value["ok"], true);
    assert_eq!(value["commit"].as_str().unwrap().len(), 40);
    let output = run_wtfs(&[
        "template", "update", "--repo", repo_str, "--base", "HEAD", "--json",
    ]);
    let value = assert_success_json(&output, "template update");
    assert_eq!(value["ok"], true);
    assert_eq!(value["action"], "updated");

    // mount / unmount 兼容幂等。
    let output = run_wtfs(&["mount", "--repo", repo_str, "--base", "HEAD", "--json"]);
    let value = assert_success_json(&output, "mount --base");
    assert_eq!(
        value,
        serde_json::json!({ "ok": true, "mounted": true, "mode": "cow" })
    );
    let output = run_wtfs(&["mount", "--json"]);
    let value = assert_success_json(&output, "mount no-op");
    assert_eq!(value["ok"], true);
    let output = run_wtfs(&["unmount", "--all", "--json"]);
    let value = assert_success_json(&output, "unmount --all");
    assert_eq!(
        value,
        serde_json::json!({ "ok": true, "unmounted": true, "mode": "cow" })
    );

    // --pipe 与 --hub 兼容透传（解析后忽略，命令行为不变）。
    let output = run_wtfs(&[
        "worktree-status",
        "--repo",
        repo_str,
        "--name",
        "wt-1",
        "--pipe",
        r"\\.\pipe\wtfs-compat",
        "--hub",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-status with --pipe/--hub");
    assert_eq!(value["registered"], true);

    // worktree-remove：删除 + 残留校验。
    let output = run_wtfs(&[
        "worktree-remove",
        "--repo",
        repo_str,
        "--name",
        "wt-2",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-remove");
    assert_eq!(value["ok"], true);
    assert_eq!(value["name"], "wt-2");
    assert_eq!(value["path"], wt_path(&repo, "wt-2").display().to_string());
    assert!(!wt_path(&repo, "wt-2").exists(), "目录应彻底删除");
    assert!(
        !worktree_registered(&repo, &wt_path(&repo, "wt-2")),
        "注册应清除"
    );
    assert!(
        branch_exists(&repo, "feature"),
        "已有分支不应被 remove 误删"
    );
    // remove 幂等：已不存在的 worktree 再次删除仍成功。
    let output = run_wtfs(&["worktree-remove", "--repo", repo_str, "--name", "wt-2"]);
    assert!(output.status.success(), "幂等 remove 应成功");
    let output = run_wtfs(&[
        "worktree-status",
        "--repo",
        repo_str,
        "--name",
        "wt-2",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-status after remove");
    assert_eq!(value["registered"], false);

    // gc --dry-run：计划可见但绝不删除。
    let stale_sha = "ee".repeat(20);
    let stale_dir = repo.join(".git/wtfs/templates").join(&stale_sha);
    fs::create_dir_all(stale_dir.join("tree")).unwrap();
    fs::write(stale_dir.join("READY"), "commit=x\nentries=0\n").unwrap();
    set_mtime(&stale_dir.join("READY"), 1, 0); // 1970 年：必然超期
    let dead = wt_path(&repo, "wt-dead");
    fs::create_dir_all(&dead).unwrap();

    let output = run_wtfs(&["gc", "--repo", repo_str, "--dry-run", "--json"]);
    let value = assert_success_json(&output, "gc dry-run");
    assert_eq!(value["ok"], true);
    assert_eq!(value["dry_run"], true);
    assert!(
        value["plan"]["stale_templates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().unwrap().contains(&stale_sha)),
        "过期模板应进计划: {value}"
    );
    assert!(
        value["plan"]["dead_worktrees"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().unwrap().ends_with("wt-dead")),
        "dead 目录应进计划: {value}"
    );
    assert!(stale_dir.exists(), "dry-run 绝不删除");
    assert!(dead.exists(), "dry-run 绝不删除");

    // gc 实际清理。
    let output = run_wtfs(&["gc", "--repo", repo_str, "--json"]);
    let value = assert_success_json(&output, "gc");
    assert_eq!(value["dry_run"], false);
    assert!(value["report"]["removed_templates"].as_u64().unwrap() >= 1);
    assert!(value["report"]["removed_worktrees"].as_u64().unwrap() >= 1);
    assert!(!stale_dir.exists(), "过期模板应被清理");
    assert!(!dead.exists(), "dead 目录应被清理");
    // 活跃 worktree 与 HEAD 钉扎模板不受影响。
    assert!(
        wt_path(&repo, "wt-1").exists(),
        "活跃 worktree 不受 gc 影响"
    );

    // --all 与 --store-root 同传：与 master 一致报错。
    let output = run_wtfs(&["gc", "--repo", repo_str, "--all", "--store-root", repo_str]);
    assert!(!output.status.success(), "--all + --store-root 应报错");
}

// ==== 6. submodule 与 .gitattributes 场景 ====

#[test]
fn submodule_and_gitattributes_scenario() {
    let dir = e2e_tempdir("submodule");
    let repo = init_repo(dir.path(), "repo");

    // .gitattributes（跟踪文件之一）+ 本地 file:// submodule。
    fs::write(repo.join(".gitattributes"), "*.txt text\n").unwrap();
    fs::write(repo.join("main.txt"), "main\n").unwrap();
    commit_all(&repo, "attrs");

    let sub_origin = dir.path().join("sub-origin");
    fs::create_dir_all(&sub_origin).unwrap();
    git_run(
        &["init", "-q", "-b", "main", sub_origin.to_str().unwrap()],
        None,
    );
    fs::write(sub_origin.join("sub.txt"), "sub content\n").unwrap();
    commit_all(&sub_origin, "sub init");
    let sub_head = git::resolve_commit(&sub_origin, "HEAD").unwrap();

    git_run(
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &format!("file://{}", sub_origin.display()),
            "sub",
        ],
        Some(&repo),
    );
    commit_all(&repo, "add submodule");

    let output = run_wtfs(&[
        "worktree-add",
        "--repo",
        repo.to_str().unwrap(),
        "--name",
        "wt-sub",
        "--base",
        "HEAD",
        "--json",
    ]);
    assert_success_json(&output, "worktree-add with submodule");

    let wt = wt_path(&repo, "wt-sub");
    // gitlink 目录占位正确：`sub` 为空目录。
    let sub_placeholder = wt.join("sub");
    assert!(sub_placeholder.is_dir(), "gitlink 占位目录必须存在");
    assert!(
        fs::read_dir(&sub_placeholder).unwrap().next().is_none(),
        "占位目录应为空"
    );

    // index 中 gitlink 条目正确（160000 + 子仓 HEAD sha + stage 0）。
    let ls_files = git::git_output(
        &["ls-files", "-s", "sub"],
        Some(&wt),
        git::DEFAULT_GIT_TIMEOUT,
    )
    .unwrap();
    assert_eq!(
        ls_files,
        format!("160000 {sub_head} 0\tsub"),
        "gitlink index 条目: {ls_files}"
    );

    // 跟踪树干净（未初始化 submodule 不产生 modified/deleted 噪音）。
    let status = porcelain(&wt, &["--untracked-files=no"]);
    assert!(status.is_empty(), "status 应为空: {status:?}");
    let diff = git::git_output(&["diff-files"], Some(&wt), git::DEFAULT_GIT_TIMEOUT).unwrap();
    assert!(diff.is_empty(), "diff-files 应为空: {diff:?}");

    // .gitattributes 在 worktree 中同样检出。
    assert_eq!(
        fs::read_to_string(wt.join(".gitattributes")).unwrap(),
        "*.txt text\n"
    );

    // 模板与主仓不受影响。
    assert!(porcelain(&repo, &["--untracked-files=no"]).is_empty());
}

// ==== 8. 并发同名 worktree-add：失败方绝不误删成功方 ====

#[test]
fn concurrent_same_name_worktree_add_loser_never_deletes_winner() {
    let dir = e2e_tempdir("name-race");
    let repo = init_repo(dir.path(), "repo");
    let repo_str = repo.to_str().unwrap();

    // 两个子进程并发创建同名 wt-race（不同分支名）：同名互斥锁保证恰好一个
    // 成功、另一个报"已存在"退出非零，且失败方绝不回滚误删成功方（R1 P2-1）。
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for index in 0..2 {
        let barrier = Arc::clone(&barrier);
        let repo = repo.clone();
        handles.push(thread::spawn(move || {
            let branch = format!("task-race-{index}");
            barrier.wait();
            Command::new(wtfs_bin())
                .args([
                    "worktree-add",
                    "--repo",
                    repo.to_str().unwrap(),
                    "--name",
                    "wt-race",
                    "--base",
                    "HEAD",
                    "--branch",
                    branch.as_str(),
                    "--create-branch",
                    "--json",
                ])
                .output()
                .expect("spawn wtfs")
        }));
    }

    let mut successes = Vec::new();
    let mut failures = Vec::new();
    for (index, handle) in handles.into_iter().enumerate() {
        let output = handle.join().unwrap();
        if output.status.success() {
            let value = assert_success_json(&output, "same-name race winner");
            assert_eq!(value["state"], "ready");
            successes.push((index, value));
        } else {
            failures.push((index, output));
        }
    }
    assert_eq!(successes.len(), 1, "同名并发应恰好一个成功");
    assert_eq!(failures.len(), 1, "同名并发应恰好一个失败");
    let (winner_index, _) = successes.remove(0);
    let (_, loser) = failures.remove(0);
    let loser_stderr = String::from_utf8_lossy(&loser.stderr).into_owned();
    assert!(
        loser_stderr.contains("已存在"),
        "失败方应报目标路径已存在: {loser_stderr}"
    );

    // 成功方完好：目录 / 注册 / 内容 / status 干净 / 分支存在。
    let wt = wt_path(&repo, "wt-race");
    assert!(wt.is_dir(), "成功方 worktree 目录必须完好");
    assert!(worktree_registered(&repo, &wt), "成功方注册必须完好");
    assert_eq!(fs::read_to_string(wt.join("a.txt")).unwrap(), "alpha\n");
    assert!(porcelain(&wt, &[]).is_empty(), "成功方 status 应干净");
    let winner_branch = format!("task-race-{winner_index}");
    assert!(branch_exists(&repo, &winner_branch), "成功方分支应存在");

    // 失败方零残留：其分支从未被创建（git worktree add 从未执行成功）。
    let loser_branch = format!("task-race-{}", 1 - winner_index);
    assert!(!branch_exists(&repo, &loser_branch), "失败方分支不应存在");

    // 失败方结束后成功方依然完好（误删回归点）。
    let output = run_wtfs(&[
        "worktree-status",
        "--repo",
        repo_str,
        "--name",
        "wt-race",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-status after race");
    assert_eq!(value["registered"], true);
}

// ==== 补充：--help/--version 退出码 0（R1 Nit） ====

#[test]
fn help_and_version_exit_zero_with_stdout_output() {
    for flag in ["--help", "--version"] {
        let output = run_wtfs(&[flag]);
        assert!(
            output.status.success(),
            "{flag} 应退出 0，实际 {:?}",
            output.status.code()
        );
        assert!(
            !output.stdout.is_empty(),
            "{flag} 应输出到 stdout: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // 其余参数错误仍以退出码 1 失败。
    let output = run_wtfs(&["worktree-add", "--name", "x"]);
    assert!(!output.status.success(), "缺 --repo 应非零退出");
}

// ==== 7. 构建产物预热端到端 ====

#[test]
fn warmup_target_dir_and_explicit_disable() {
    let dir = e2e_tempdir("warmup");
    let repo = init_repo(dir.path(), "repo");
    fs::write(repo.join(".gitignore"), "/target\n").unwrap();
    commit_all(&repo, "ignore target");

    // 主仓 target/：带自定义 mtime 的产物 + 锁文件 + 深层目录。
    let target = repo.join("target/debug");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("app.bin"), b"artifact-bytes").unwrap();
    fs::set_permissions(target.join("app.bin"), fs::Permissions::from_mode(0o755)).unwrap();
    set_mtime(&target.join("app.bin"), 1_600_000_000, 500_000_000);
    fs::write(target.join("build.lock"), b"lock").unwrap();
    fs::write(repo.join("target/.cargo-lock"), b"cargo-lock").unwrap();
    fs::create_dir_all(repo.join("target/release")).unwrap();
    fs::write(repo.join("target/release/lib.rmeta"), b"rlib").unwrap();
    fs::create_dir_all(repo.join("target/debug/deps")).unwrap();
    fs::write(repo.join("target/debug/deps/libdep.rlib"), b"dep").unwrap();

    // 默认 worktree-add：自动预热 target/。
    let output = run_wtfs(&[
        "worktree-add",
        "--repo",
        repo.to_str().unwrap(),
        "--name",
        "wt-warm",
        "--base",
        "HEAD",
        "--json",
    ]);
    let value = assert_success_json(&output, "worktree-add with warmup");
    assert_eq!(
        value["warmed_dirs"],
        serde_json::json!(["target"]),
        "应预热 target/: {value}"
    );
    assert_eq!(value["warmup"]["files_failed"], 0, "预热不得失败: {value}");
    assert!(value["warmup"]["files_cloned"].as_u64().unwrap() >= 3);

    let wt = wt_path(&repo, "wt-warm");
    let warmed = wt.join("target/debug/app.bin");
    assert_eq!(fs::read(&warmed).unwrap(), b"artifact-bytes");
    assert_eq!(
        mtime_of(&warmed),
        (1_600_000_000, 500_000_000),
        "产物 mtime 必须保留（增量构建依赖）"
    );
    assert_eq!(
        fs::symlink_metadata(&warmed).unwrap().permissions().mode() & 0o7777,
        0o755,
        "权限位应保留"
    );
    assert!(wt.join("target/release/lib.rmeta").is_file());
    assert!(
        !wt.join("target/.cargo-lock").exists(),
        ".cargo-lock 必须跳过"
    );
    assert!(
        !wt.join("target/debug/build.lock").exists(),
        "*.lock 必须跳过"
    );
    // 预热目录是未跟踪文件，跟踪树仍干净。
    assert!(porcelain(&wt, &["--untracked-files=no"]).is_empty());
    // 主仓 target/ 不受影响。
    assert_eq!(
        fs::read(repo.join("target/debug/app.bin")).unwrap(),
        b"artifact-bytes"
    );

    // WTFS_WARMUP=0 子进程显式关闭预热：不拷贝 target/。
    let output = run_wtfs_with_env(
        &[
            "worktree-add",
            "--repo",
            repo.to_str().unwrap(),
            "--name",
            "wt-nowarm",
            "--base",
            "HEAD",
            "--json",
        ],
        "WTFS_WARMUP",
        "0",
    );
    let value = assert_success_json(&output, "worktree-add with WTFS_WARMUP=0");
    assert_eq!(value["warmed_dirs"], serde_json::json!([]), "{value}");
    assert!(
        !wt_path(&repo, "wt-nowarm").join("target").exists(),
        "显式关闭时不得拷贝 target/"
    );

    // 并发修改/删除主仓 target/ 文件时 worktree-add 不报错（瞬态 ENOENT 计跳过）。
    let stop = Arc::new(AtomicBool::new(false));
    let churn_repo = repo.join("target/debug");
    let churn_stop = Arc::clone(&stop);
    let churn = thread::spawn(move || {
        let mut round = 0u64;
        while !churn_stop.load(Ordering::Relaxed) {
            let path = churn_repo.join(format!("churn-{round}.tmp"));
            let _ = fs::write(&path, b"transient");
            let _ = fs::remove_file(&path);
            round += 1;
            thread::yield_now();
        }
    });
    let output = run_wtfs(&[
        "worktree-add",
        "--repo",
        repo.to_str().unwrap(),
        "--name",
        "wt-churn",
        "--base",
        "HEAD",
        "--json",
    ]);
    stop.store(true, Ordering::Relaxed);
    churn.join().unwrap();
    let value = assert_success_json(&output, "worktree-add under concurrent churn");
    assert_eq!(
        value["warmed_dirs"],
        serde_json::json!(["target"]),
        "并发扰动下仍应完成预热: {value}"
    );
    assert_eq!(
        value["warmup"]["files_failed"], 0,
        "瞬态 ENOENT 计跳过不计失败: {value}"
    );
    assert!(
        wt_path(&repo, "wt-churn")
            .join("target/debug/app.bin")
            .is_file()
    );
}
