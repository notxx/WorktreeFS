//! daemon 集成测试（M4/M0 验收，spec §6.3；多项目并发服务，spec §2.2）。
//!
//! * [`daemon_watches_index_and_switches_ready_without_mount`]：无需 WinFSP，
//!   真实 git 仓库 + `git worktree add`（daemon 未挂载时退化为真实目录），
//!   验证 watcher 全链路：index 关闭 → config.worktree → extensions 开关 →
//!   `mark_ready` → `git status` 干净 → 修改报 ` M` → remove 后注销。
//! * [`real_mount_git_worktree_add_through_daemon`]（`#[ignore]`，需本机
//!   WinFSP 运行时 + git CLI）：完整 M0 验收——daemon 挂载
//!   `<repo>/.tower/worktrees`，`git worktree add` 经 FS dedupe，ready 后
//!   `git status` 干净，编辑报 ` M`，remove/unmount 干净退出。
//!   运行：`cargo test -p wtfs-daemon --test daemon_integration -- --ignored`
//! * [`cas_views_recover_after_daemon_restart_without_mount`]：CAS 视图
//!   崩溃重启恢复。
//! * [`two_repo_daemons_serve_derived_pipes_independently`]：两个独立仓库
//!   各自派生管道并发运行互不干扰；跨仓库信封请求被拒绝。
//! * [`hub_serves_two_repos_over_one_pipe`]：`MultiRepoHub` 单管道同时
//!   托管两个仓库（懒加载 / 汇总 / 单仓卸载 / 整体停机）。

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use wtfs_core::{OverlayStore, SqliteTemplateStore, TemplateSpec, TemplateStore, WorktreeState};
use wtfs_daemon::config::DaemonConfig;
use wtfs_daemon::hub::{HubConfig, MultiRepoHub};
use wtfs_daemon::pipe;
use wtfs_daemon::{Daemon, PipeRequest};

fn git(repo: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new("git")
        .arg("-c")
        .arg("user.name=wtfs-test")
        .arg("-c")
        .arg("user.email=wtfs-test@example.com")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git CLI must be available");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn assert_git_ok(repo: &Path, args: &[&str]) {
    let (ok, out) = git(repo, args);
    assert!(ok, "git {args:?} failed: {out}");
}

/// 最小仓库：3 个文件 + 一次提交（autocrlf 关闭，内容字节级稳定）。
fn init_repo(base: &Path) -> PathBuf {
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    assert_git_ok(&repo, &["init", "-b", "master"]);
    assert_git_ok(&repo, &["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("README.md"), "# hello\n").unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn f() -> u32 { 1 }\n").unwrap();
    std::fs::write(repo.join("src/main.rs"), "fn main() {}\n").unwrap();
    assert_git_ok(&repo, &["add", "."]);
    assert_git_ok(&repo, &["commit", "-m", "init", "-q"]);
    repo
}

/// 测试专用的 daemon 配置：store/log 全落 tempdir，管道名带 pid 防冲突，
/// 轮询加速到 100ms。
fn test_config(base: &Path, repo: &Path) -> DaemonConfig {
    let mut cfg = DaemonConfig::for_repo(repo);
    cfg.store_root = base.join("store");
    cfg.log_dir = base.join("logs");
    cfg.pipe_name = format!(r"\\.\pipe\wtfs-test-e2e-{}", std::process::id());
    cfg.poll_interval = Duration::from_millis(100);
    cfg
}

/// 多项目测试的隔离配置：store/log/run 全落 tempdir，管道沿用 for_repo
/// 派生的 `\\.\pipe\wtfs-<repo-id>`（tempdir 路径唯一 → 天然隔离）。
fn isolated_config(base: &Path, repo: &Path) -> DaemonConfig {
    let mut cfg = DaemonConfig::for_repo(repo);
    cfg.store_root = base.join("store");
    cfg.log_dir = base.join("logs");
    cfg.run_dir = base.join("run");
    cfg.poll_interval = Duration::from_millis(100);
    cfg
}

fn make_template(cfg: &DaemonConfig, base_ref: &str) {
    let store = SqliteTemplateStore::open(&cfg.store_root).unwrap();
    let template = store
        .create_or_update(&TemplateSpec::new(&cfg.repo_root, base_ref))
        .expect("template creation must succeed");
    assert!(store.files(template.id).unwrap().len() >= 3);
}

fn wait_for(timeout: Duration, mut cond: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timeout waiting for {what}");
}

fn wait_ready(daemon: &Arc<Daemon>, name: &str) {
    wait_for(
        Duration::from_secs(30),
        || {
            daemon
                .registry()
                .get(name)
                .and_then(|overlay| overlay.store().state(overlay.worktree_id()).ok().flatten())
                == Some(WorktreeState::Ready)
        },
        &format!("worktree {name} ready"),
    );
}

fn status_of(repo: &Path) -> String {
    let (ok, out) = git(repo, &["status", "--porcelain"]);
    assert!(ok, "git status failed: {out}");
    out.trim().to_string()
}

fn repo_root_str(repo: &Path) -> String {
    repo.to_string_lossy().into_owned()
}

#[test]
fn daemon_watches_index_and_switches_ready_without_mount() {
    let base = tempfile::tempdir().unwrap();
    let base = base.path().to_path_buf();
    let repo = init_repo(&base);
    let cfg = test_config(&base, &repo);
    make_template(&cfg, "master");

    // daemon 不挂载（无需 WinFSP）：watcher + 注册表照常工作。
    let daemon = Daemon::start_without_mount(cfg.clone()).unwrap();

    // 模拟 Tower：普通 `git worktree add`（此时 FS 不在，写真实目录）。
    let worktrees = repo.join(".tower").join("worktrees");
    std::fs::create_dir_all(&worktrees).unwrap();
    let worktree = worktrees.join("wt-1");
    assert_git_ok(&repo, &["worktree", "add", &worktree.to_string_lossy(), "-b", "feat/e2e"]);

    wait_ready(&daemon, "wt-1");

    // config.worktree 三项 + extensions.worktreeConfig=true（spec §6.3.5）。
    let config_worktree =
        std::fs::read_to_string(repo.join(".git").join("worktrees").join("wt-1").join("config.worktree"))
            .expect("daemon must write config.worktree");
    for (key, value) in wtfs_daemon::REQUIRED_KEYS {
        let needle = format!("{key} = {value}").to_ascii_lowercase();
        assert!(
            config_worktree.to_ascii_lowercase().contains(&needle),
            "missing {key} in config.worktree; content: {config_worktree:?}"
        );
    }
    let common_config = std::fs::read_to_string(repo.join(".git").join("config")).unwrap();
    assert!(common_config.to_ascii_lowercase().contains("worktreeconfig = true"));

    // 验收：git status 干净。
    assert_eq!(status_of(&worktree), "", "worktree must be clean");

    // 编辑 → ` M`。
    std::fs::write(worktree.join("README.md"), "# changed\n").unwrap();
    let status = status_of(&worktree);
    assert!(status.contains("M README.md"), "expected ` M README.md`, got {status:?}");

    // 还原后 remove → watcher 注销。
    std::fs::write(worktree.join("README.md"), "# hello\n").unwrap();
    assert_eq!(status_of(&worktree), "");
    assert_git_ok(&repo, &["worktree", "remove", &worktree.to_string_lossy()]);
    wait_for(
        Duration::from_secs(10),
        || daemon.registry().get("wt-1").is_none(),
        "overlay unregistered after worktree remove",
    );

    daemon.shutdown();
}

#[test]
#[ignore = "requires real WinFSP runtime and git CLI"]
fn real_mount_git_worktree_add_through_daemon() {
    let base = tempfile::tempdir().unwrap();
    let base = base.path().to_path_buf();
    let repo = init_repo(&base);
    let cfg = test_config(&base, &repo);
    make_template(&cfg, "master");

    // Tower 契约：预建空挂载点目录（daemon→VFS 负责移除/重建/恢复）。
    std::fs::create_dir_all(&cfg.mount_point).unwrap();

    let daemon = Daemon::start(cfg.clone()).expect(
        "WinFSP directory mount must succeed (is the WinFSP runtime installed?)",
    );
    assert!(daemon.is_mounted());
    assert!(cfg.mount_point.exists(), "junction must exist while mounted");

    // `git worktree add` 经挂载 FS：mkdir 自动注册 → checkout dedupe。
    let worktree = cfg.mount_point.join("wt-1");
    assert_git_ok(&repo, &["worktree", "add", &worktree.to_string_lossy(), "-b", "feat/e2e-mount"]);

    // daemon 在 index 关闭后完成 ready 切换（无需手工 mark_ready）。
    wait_ready(&daemon, "wt-1");

    // 验收：git status 干净（固定 stat + config.worktree 对齐）。
    assert_eq!(status_of(&worktree), "", "worktree must be clean");

    // dedupe 生效：upper 只留 .git 指针（内容全部回落模板）。
    let upper = cfg.store_root.join("worktrees").join("wt-1").join("upper");
    let upper_files = count_files(&upper);
    assert!(
        upper_files <= 2,
        "upper must be nearly empty after dedupe, got {upper_files} files"
    );

    // 编辑 → ` M`。
    std::fs::write(worktree.join("README.md"), "# changed\n").unwrap();
    let status = status_of(&worktree);
    assert!(status.contains("M README.md"), "expected ` M README.md`, got {status:?}");

    // 还原：直接覆写已有 upper 文件（M6/B060100 已修复覆写截断——不再
    // 需要“先删再写”绕行），读回必须字节级一致（EOF 截断到位）。
    std::fs::write(worktree.join("README.md"), "# hello\n").unwrap();
    assert_eq!(
        std::fs::read(worktree.join("README.md")).unwrap(),
        b"# hello\n",
        "in-place overwrite must truncate to new content"
    );
    assert_eq!(status_of(&worktree), "");

    // remove 必须直接成功（M6/B060100 已放开 worktree 根 set_delete）；
    // watcher 按元数据消失注销 overlay，upper 变孤儿由 gc 回收。
    assert_git_ok(&repo, &["worktree", "remove", "--force", &worktree.to_string_lossy()]);
    wait_for(
        Duration::from_secs(10),
        || daemon.registry().get("wt-1").is_none(),
        "overlay unregistered after worktree remove",
    );

    daemon.shutdown();
    wait_for(
        Duration::from_secs(10),
        || !daemon.is_mounted(),
        "daemon unmounted",
    );
    assert!(
        !is_reparse(&cfg.mount_point),
        "junction must be gone after unmount"
    );
    assert!(cfg.mount_point.is_dir(), "empty mount dir restored for Tower");

    // gc 兜底：注销后 upper 变孤儿，dry-run 能看到，apply 清掉。
    let gc_ctx = wtfs_daemon::GcContext {
        mount_root: &cfg.mount_point,
        store_root: &cfg.store_root,
        registry: None,
        mounted: false,
        max_age: Duration::from_secs(7 * 24 * 3600),
    };
    let gc_plan = wtfs_daemon::gc::plan(&gc_ctx).unwrap();
    assert!(
        gc_plan.orphan_uppers.iter().any(|u| u.worktree_id == 1),
        "orphan upper must be planned, got {}",
        gc_plan.summary()
    );
    let report = wtfs_daemon::gc::apply(&gc_ctx, &gc_plan).unwrap();
    assert_eq!(report.removed_uppers, 1, "report: {}", report.summary());
}

#[test]
fn cas_views_recover_after_daemon_restart_without_mount() {
    let dir = tempfile::tempdir().unwrap();
    let repo = init_repo(dir.path());
    let cfg = test_config(dir.path(), &repo);
    let real = cfg.store_root.join("cas-wt").join("wt-1");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    wtfs_cas::add_worktree_no_checkout(&repo, &real, "feat/recover")
        .expect("create real CAS worktree");

    // 模拟 unmount/崩溃后的重启：store 里已有真实 worktree，但内存路由为空。
    let daemon = Daemon::start_without_mount(cfg.clone()).expect("daemon start");
    let report = daemon.status();
    let wt = report
        .worktrees
        .iter()
        .find(|w| w.name == "wt-1")
        .expect("CAS view must be recovered from store/cas-wt");
    assert_eq!(wt.state, "ready (cas)", "report: {report:?}");
    daemon.shutdown();
}

/// 多项目（P0）：两个独立仓库各自派生管道并发服务互不干扰；跨仓库信封
/// 请求被 daemon 拒绝。
#[test]
fn two_repo_daemons_serve_derived_pipes_independently() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let repo_a = init_repo(dir_a.path());
    let repo_b = init_repo(dir_b.path());
    let cfg_a = isolated_config(dir_a.path(), &repo_a);
    let cfg_b = isolated_config(dir_b.path(), &repo_b);
    let pipe_a = cfg_a.pipe_name.clone();
    let pipe_b = cfg_b.pipe_name.clone();
    assert_ne!(pipe_a, pipe_b, "派生管道必须按仓库区分");

    let daemon_a = Daemon::start_without_mount(cfg_a).unwrap();
    let daemon_b = Daemon::start_without_mount(cfg_b).unwrap();
    let serve_a = {
        let daemon = daemon_a.clone();
        std::thread::spawn(move || daemon.serve_until_stopped())
    };
    let serve_b = {
        let daemon = daemon_b.clone();
        std::thread::spawn(move || daemon.serve_until_stopped())
    };

    wait_pipe_ready(&pipe_a, &repo_a);
    wait_pipe_ready(&pipe_b, &repo_b);

    // 各自管道返回各自的仓库信息（并发探活多轮，确认无串台）。
    for round in 0..3 {
        for (pipe, repo) in [(&pipe_a, &repo_a), (&pipe_b, &repo_b)] {
            let value = pipe::call_for_repo(
                pipe,
                Some(repo.as_path()),
                &PipeRequest::Status,
                Duration::from_secs(5),
            )
            .unwrap_or_else(|e| panic!("round {round}: pipe {pipe} call failed: {e}"));
            assert_eq!(value["ok"], serde_json::Value::Bool(true), "round {round}: {value}");
            assert_eq!(
                value["status"]["repo_root"].as_str(),
                Some(repo_root_str(repo).as_str()),
                "round {round}: pipe {pipe} must serve its own repo"
            );
        }
    }

    // 跨仓库请求被拒绝：repo_a 的 daemon 收到指向 repo_b 的信封。
    let cross = pipe::call_for_repo(
        &pipe_a,
        Some(repo_b.as_path()),
        &PipeRequest::Status,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(
        cross["ok"],
        serde_json::Value::Bool(false),
        "cross-repo request must be rejected: {cross}"
    );
    assert!(cross["error"].as_str().unwrap_or("").contains("serves"));

    daemon_a.request_stop();
    daemon_b.request_stop();
    serve_a.join().unwrap().unwrap();
    serve_b.join().unwrap().unwrap();
}

/// 多项目（P2）：`MultiRepoHub` 单管道同时托管两个仓库——懒加载、Hub 级
/// 汇总、按仓路由、单仓卸载与整体停机；运行态登记可被 run_state 探活。
#[test]
fn hub_serves_two_repos_over_one_pipe() {
    let base = tempfile::tempdir().unwrap();
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let repo_a = init_repo(dir_a.path());
    let repo_b = init_repo(dir_b.path());

    let mut hub_cfg = HubConfig::default_user();
    hub_cfg.wtfs_root = base.path().join("wtfs-root");
    hub_cfg.pipe_name = format!(r"\\.\pipe\wtfs-test-hub-{}", std::process::id());
    hub_cfg.idle_timeout = None; // 空闲卸载不干扰本测试
    let hub_pipe = hub_cfg.pipe_name.clone();
    let run_dir = hub_cfg.wtfs_root.join("run");

    let hub = MultiRepoHub::start(hub_cfg, false).unwrap();
    let serve = {
        let hub = hub.clone();
        std::thread::spawn(move || hub.serve_until_stopped())
    };

    // Hub 级 Status：空仓库汇总。
    let value =
        pipe::call_for_repo(&hub_pipe, None, &PipeRequest::Status, Duration::from_secs(5)).unwrap();
    assert_eq!(value["hub"], serde_json::Value::Bool(true));
    assert_eq!(value["repos"].as_array().map(Vec::len), Some(0));

    // 带 repo 的请求 → 懒加载对应 daemon（无挂载模式）；dry-run GC 只读。
    for repo in [&repo_a, &repo_b] {
        let value = pipe::call_for_repo(
            &hub_pipe,
            Some(repo.as_path()),
            &PipeRequest::Gc {
                dry_run: true,
                max_age_days: None,
            },
            Duration::from_secs(30),
        )
        .unwrap_or_else(|e| panic!("hub gc call failed: {e}"));
        assert_eq!(value["ok"], serde_json::Value::Bool(true), "hub gc failed: {value}");
        assert_eq!(value["gc"]["dry_run"], serde_json::Value::Bool(true));
    }

    // 单管道汇总两个仓库；带 repo 的 Status 路由到对应 daemon。
    let value =
        pipe::call_for_repo(&hub_pipe, None, &PipeRequest::Status, Duration::from_secs(5)).unwrap();
    assert_eq!(value["repos"].as_array().map(Vec::len), Some(2), "{value}");
    let value = pipe::call_for_repo(
        &hub_pipe,
        Some(repo_a.as_path()),
        &PipeRequest::Status,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(
        value["status"]["repo_root"].as_str(),
        Some(repo_root_str(&repo_a).as_str())
    );

    // hub 写入的 run/<repo-id>.json 可被 run_state 探活（mode = "hub"）。
    let live = wtfs_daemon::run_state::list_live_daemons(&run_dir);
    assert_eq!(live.len(), 2, "both repo records must be discoverable");
    assert!(
        live.iter()
            .all(|info| info.status.is_some() && info.record.mode == "hub"),
        "hub records must be alive with hub mode: {:?}",
        live.iter().map(|i| (i.record.repo_id.clone(), i.status.clone())).collect::<Vec<_>>()
    );

    // 单独卸载 repo_a；repo_b 不受影响。
    let value = pipe::call_for_repo(
        &hub_pipe,
        Some(repo_a.as_path()),
        &PipeRequest::Stop,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(value["ok"], serde_json::Value::Bool(true), "{value}");
    let value =
        pipe::call_for_repo(&hub_pipe, None, &PipeRequest::Status, Duration::from_secs(5)).unwrap();
    assert_eq!(value["repos"].as_array().map(Vec::len), Some(1), "{value}");
    let value = pipe::call_for_repo(
        &hub_pipe,
        Some(repo_b.as_path()),
        &PipeRequest::Status,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(
        value["status"]["repo_root"].as_str(),
        Some(repo_root_str(&repo_b).as_str())
    );

    // 无 repo 的 Stop 关停整个 Hub；随后管道不可达。
    let value =
        pipe::call_for_repo(&hub_pipe, None, &PipeRequest::Stop, Duration::from_secs(5)).unwrap();
    assert_eq!(value["ok"], serde_json::Value::Bool(true), "{value}");
    serve.join().unwrap().unwrap();
    assert!(
        pipe::call(&hub_pipe, &PipeRequest::Status, Duration::from_millis(500)).is_err(),
        "hub pipe must be unreachable after hub stop"
    );
    let live = wtfs_daemon::run_state::list_live_daemons(&run_dir);
    assert!(live.is_empty(), "hub teardown must clear run records: {live:?}");
}

/// 等待 per-repo 管道就绪并按仓库归属应答。
fn wait_pipe_ready(pipe: &str, repo: &Path) {
    wait_for(
        Duration::from_secs(10),
        || {
            pipe::call_for_repo(
                pipe,
                Some(repo),
                &PipeRequest::Status,
                Duration::from_millis(400),
            )
            .map(|v| v["ok"] == serde_json::Value::Bool(true))
            .unwrap_or(false)
        },
        &format!("pipe {pipe} serving {repo:?}"),
    );
}

fn count_files(dir: &Path) -> usize {
    let mut count = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                count += 1;
            }
        }
    }
    count
}

fn is_reparse(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}
