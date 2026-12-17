//! `wtfs` 命令行（spec §3.5/§5.4）。
//!
//! 多项目路由：未显式传 `--pipe` 时使用 `DaemonConfig::for_repo` 派生的
//! `\\.\pipe\wtfs-<repo-id>`（`--hub` 或 `WTFS_DAEMON_MODE=hub` 时
//! `\\.\pipe\wtfs-hub`）；`--repo`/当前目录统一归一到主仓库根（子目录与
//! linked worktree 等价）。已安装的 Kimi Code 2.5.0 补丁只传 `--repo <cwd>`，
//! 因此天然获得按仓库派生管道的多项目隔离。
//!
//! `mount` 持 `<store_root>/cli-mount.lock` 冷启动单飞：锁外快探活 → 抢锁 →
//! 二次探活 → 拉起同目录 `wtfsd.exe`（detached；Hub 模式 `wtfsd --hub`）→
//! 轮询校验 `mounted && same_repo`。`worktree-add` 的冷启动绝不传 `--base`
//! （避免 B1 `SqliteTemplateStore` 全量 checkout），且 `--json` 时全程静默。
//!
//! `status`/`unmount`/`gc` 未显式传 `--repo` 时从当前目录自动解析所在 Git
//! 主仓库根；`--all` 面向全机活跃守护进程（`run_state::list_live_daemons`）。
//! 全命令经 `pipe::call_for_repo` 附带仓库信封防跨仓误操作。
//!
//! 实现放在 lib（`src/main.rs` 只是薄入口）：`tests/` 下的回归测试需要直接
//! 驱动 [`spawn_detached`] 的生产 spawn 路径。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context};
use clap::Parser;
use wtfs_core::{FileLock, SqliteTemplateStore, TemplateSpec, TemplateStore};
use wtfs_daemon::config::{self, DaemonConfig};
use wtfs_daemon::gc::{self, GcContext};
use wtfs_daemon::pipe::{self, PipeRequest};
use wtfs_daemon::run_state;
use wtfs_daemon::{GcPlan, GcReport, StatusReport, DEFAULT_TEMPLATE_MAX_AGE_DAYS};

/// wtfsd 启动后等待挂载就绪的默认时长。
const MOUNT_WAIT_SECS_DEFAULT: u64 = 30;
/// 管道默认超时。
const PIPE_TIMEOUT: Duration = Duration::from_secs(5);
/// 锁外快探活超时（daemon 离线时该时长即冷启动延迟下限）。
const PROBE_TIMEOUT: Duration = Duration::from_millis(800);
/// 就绪轮询的单次探测超时与间隔。
const MOUNT_POLL_PROBE: Duration = Duration::from_millis(500);
const MOUNT_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// 单仓 unmount 后等挂载点重解析点消失的时长。
const UNMOUNT_WAIT: Duration = Duration::from_secs(5);

#[derive(Parser)]
#[command(
    name = "wtfs",
    version,
    about = "WorktreeFS —— Tower worktree 的 COW overlay 文件系统"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,

    /// 仓库根（子目录/linked worktree 自动归一到主仓库根；
    /// status/unmount/gc 可省略，缺省从当前目录解析）。
    #[arg(long, global = true)]
    repo: Option<PathBuf>,

    /// overlay/模板存储根（默认 %LOCALAPPDATA%\wtfs\repos\<repo-id>）。
    #[arg(long, global = true)]
    store_root: Option<PathBuf>,

    /// 控制管道名（缺省按仓库派生 \\.\pipe\wtfs-<repo-id>；仅显式传入时覆盖）。
    #[arg(long, global = true)]
    pipe: Option<String>,

    /// 面向 Hub 守护进程（管道 \\.\pipe\wtfs-hub；WTFS_DAEMON_MODE=hub 等效）。
    #[arg(long, global = true)]
    hub: bool,

    /// 原样打印协议 JSON。
    #[arg(long, global = true)]
    json: bool,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// 挂载 <repo>/.tower/worktrees 并启动 daemon（wtfsd；--hub 时拉起 hub）。
    Mount {
        /// 模板基线 ref（缺模板时先创建，spec §6.2）。
        #[arg(long)]
        base: Option<String>,
        /// 等待挂载就绪的秒数。
        #[arg(long, default_value_t = MOUNT_WAIT_SECS_DEFAULT)]
        wait_secs: u64,
    },
    /// 探测当前项目是否可交给 wtfs 后端（不挂载、不改文件）。
    ///
    /// `--repo` 省略时从当前目录向上找 git 主仓库根；输出 JSON（`--json`）或
    /// 人读文本。Kimi Code 的 worktree backend 用它决定走 wtfs 还是 git。
    Detect,
    /// 用 CAS 后端创建一个 worktree（供 Kimi Code backend 调用）。
    WorktreeAdd {
        /// worktree 名（挂载内一级目录名，如 wt-3）。
        #[arg(long)]
        name: String,
        /// base commit / ref。
        #[arg(long)]
        base: String,
        /// 分支名；配合 --create-branch 创建新分支，否则检出已有分支。
        #[arg(long)]
        branch: Option<String>,
        /// 用 -b 创建新分支（缺省检出已有 branch）。
        #[arg(long)]
        create_branch: bool,
    },
    /// 注销并删除一个 CAS worktree。
    WorktreeRemove {
        #[arg(long)]
        name: String,
    },
    /// 查询 worktree 是否已注册（daemon 在线查路由，离线查 store）。
    WorktreeStatus {
        #[arg(long)]
        name: String,
    },
    /// 停止 daemon 并卸载（--all 停全机所有活跃 daemon 与 hub）。
    Unmount {
        /// 停全机所有活跃守护进程（含 hub 托管仓与 hub 进程）。
        #[arg(long)]
        all: bool,
    },
    /// daemon 与 worktree 状态（--all 汇总全机活跃守护进程）。
    Status {
        /// 汇总全机活跃守护进程（run/*.json 探活）。
        #[arg(long)]
        all: bool,
    },
    /// 模板管理。
    Template {
        #[command(subcommand)]
        command: TemplateCmd,
    },
    /// 清理 dead 目录 / 孤儿 upper / 旧模板；daemon 在线则经管道执行。
    Gc {
        /// 只打印计划，不删除。
        #[arg(long)]
        dry_run: bool,
        /// 旧模板年龄阈值（天）。
        #[arg(long, default_value_t = DEFAULT_TEMPLATE_MAX_AGE_DAYS)]
        max_age_days: u64,
        /// 逐仓 GC 全机 store（活跃 daemon 在线执行 + 遗留 store 离线补扫）。
        #[arg(long)]
        all: bool,
    },
}

#[derive(clap::Subcommand)]
enum TemplateCmd {
    /// 创建模板（已存在则幂等返回）。
    Create {
        /// 模板基线 ref（branch/tag/sha）。
        #[arg(long)]
        base: String,
    },
    /// 更新模板到 base 最新 commit。
    Update {
        #[arg(long)]
        base: String,
    },
}

/// CLI 入口：解析 argv 并执行（main.rs 薄壳调用）。
pub fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    run_parsed(cli)
}

fn run_parsed(cli: Cli) -> anyhow::Result<()> {
    let hub = hub_mode_requested(cli.hub);
    match cli.command {
        Cmd::Mount { base, wait_secs } => {
            let repo = require_repo(cli.repo.as_deref())?;
            let cfg = build_cfg(&repo, cli.store_root.as_deref(), cli.pipe.as_deref(), hub);
            cmd_mount(&cfg, base.as_deref(), wait_secs, false, cli.json)
        }
        Cmd::Detect => cmd_detect(cli.repo.as_deref(), cli.store_root.as_deref(), cli.json),
        Cmd::WorktreeAdd { name, base, branch, create_branch } => {
            let repo = require_repo(cli.repo.as_deref())?;
            let cfg = build_cfg(&repo, cli.store_root.as_deref(), cli.pipe.as_deref(), hub);
            cmd_worktree_add(&cfg, &name, &base, branch.as_deref(), create_branch, cli.json)
        }
        Cmd::WorktreeRemove { name } => {
            let repo = require_repo(cli.repo.as_deref())?;
            let cfg = build_cfg(&repo, cli.store_root.as_deref(), cli.pipe.as_deref(), hub);
            cmd_worktree_remove(&cfg, &name, cli.json)
        }
        Cmd::WorktreeStatus { name } => {
            let repo = require_repo(cli.repo.as_deref())?;
            let cfg = build_cfg(&repo, cli.store_root.as_deref(), cli.pipe.as_deref(), hub);
            cmd_worktree_status(&cfg, &name, cli.json)
        }
        Cmd::Unmount { all } => cmd_unmount(cli.repo.as_deref(), cli.pipe.as_deref(), all, cli.json),
        Cmd::Status { all } => cmd_status(cli.repo.as_deref(), cli.pipe.as_deref(), all, cli.json),
        Cmd::Template { command } => {
            let repo = require_repo(cli.repo.as_deref())?;
            let (base, updating) = match command {
                TemplateCmd::Create { base } => (base, false),
                TemplateCmd::Update { base } => (base, true),
            };
            cmd_template(&repo, &base, cli.store_root.as_deref(), updating)
        }
        Cmd::Gc { dry_run, max_age_days, all } => cmd_gc(
            cli.repo.as_deref(),
            cli.store_root.as_deref(),
            cli.pipe.as_deref(),
            all,
            dry_run,
            max_age_days,
            cli.json,
        ),
    }
}

/// `--hub` 标志或 `WTFS_DAEMON_MODE=hub` 环境变量任一命中即为 Hub 模式。
fn hub_mode_requested(flag: bool) -> bool {
    flag || std::env::var("WTFS_DAEMON_MODE")
        .map(|v| v.eq_ignore_ascii_case("hub"))
        .unwrap_or(false)
}

/// 构造仓库守护进程配置：store_root 显式覆盖；管道名仅显式 `--pipe` 覆盖，
/// Hub 模式用 `\\.\pipe\wtfs-hub`，否则保留 for_repo 派生的
/// `\\.\pipe\wtfs-<repo-id>`。
fn build_cfg(
    repo: &Path,
    store_root: Option<&Path>,
    pipe: Option<&str>,
    hub: bool,
) -> DaemonConfig {
    let mut cfg = DaemonConfig::for_repo(repo);
    if let Some(store_root) = store_root {
        cfg.store_root = store_root.to_path_buf();
    }
    if let Some(pipe) = pipe {
        cfg.pipe_name = pipe.to_string();
    } else if hub {
        cfg.pipe_name = config::DEFAULT_HUB_PIPE_NAME.to_string();
    }
    cfg
}

/// `--repo` 必填命令的仓库根解析：绝对化 + 归一到主仓库根（子目录 /
/// linked worktree 一律映射到主仓库根，保证管道与 store 派生一致）。
fn require_repo(repo: Option<&Path>) -> anyhow::Result<PathBuf> {
    let repo = repo.with_context(|| "--repo <path> is required")?;
    let repo = config::to_absolute(repo.to_path_buf());
    if !repo.is_dir() {
        bail!("repo root not found: {}", repo.display());
    }
    Ok(main_repo_root(&repo)
        .map(|(root, _)| root)
        .unwrap_or(repo))
}

/// status/unmount/gc 的仓库根：显式 `--repo` 优先；缺省时从当前目录自动
/// 向上解析所在 Git 主仓库根（仓库外返回 None）。
fn resolve_repo(explicit: Option<&Path>) -> anyhow::Result<Option<PathBuf>> {
    match explicit {
        Some(p) => Ok(Some(require_repo(Some(p))?)),
        None => match std::env::current_dir() {
            Ok(cwd) => Ok(main_repo_root(&cwd).map(|(root, _)| root)),
            Err(e) => Err(anyhow::anyhow!("current dir unavailable: {e}")),
        },
    }
}

/// 是否随请求附带仓库信封：显式 `--repo` 时必须带（跨仓校验）；仅 cwd
/// 推定 + 显式 `--pipe`（脚本只指定管道目标）时不带，保持旧行为兼容。
fn envelope_repo(explicit_repo: bool, explicit_pipe: bool, cfg: &DaemonConfig) -> Option<&Path> {
    if explicit_repo || !explicit_pipe {
        Some(cfg.repo_root.as_path())
    } else {
        None
    }
}

// ---- worktree add / remove / status ----

/// worktree 名必须是单一路径分量：直接拼进 store 路径与路由。
fn ensure_valid_worktree_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\')
    {
        bail!("invalid worktree name: {name:?}");
    }
    Ok(())
}

/// `wtfs worktree-add`：CAS 后端的创建入口。
///
/// 真实 worktree 放在 store 的 `cas-wt/<name>`（挂载点外），虚拟路径是
/// `<repo>/.tower/worktrees/<name>`；注册 CAS 视图后在该虚拟路径上跑
/// `git reset --hard`，写路径经过吸收器/三态缓存。
fn cmd_worktree_add(
    cfg: &DaemonConfig,
    name: &str,
    base: &str,
    branch: Option<&str>,
    create_branch: bool,
    as_json: bool,
) -> anyhow::Result<()> {
    ensure_valid_worktree_name(name)?;
    ensure_git(&cfg.repo_root)?;
    // 探测未命中需要拉起挂载：base=None（严禁触发 B1 模板全量 checkout），
    // quiet=as_json（--json 时 mount 过程不得向 stdout 打任何内容，保证
    // 本命令的 stdout 只有最终一段 JSON）。
    let daemon_ready = probe_status(cfg).is_some_and(|value| {
        pipe_ok(&value) && status_serves_repo(&value, &cfg.repo_root) && status_mounted(&value)
    });
    if !daemon_ready {
        cmd_mount(cfg, None, MOUNT_WAIT_SECS_DEFAULT, as_json, false)?;
    }

    let real = cfg.store_root.join("cas-wt").join(name);
    let virtual_path = cfg.mount_point.join(name);
    if real.exists() {
        bail!("real worktree already exists: {}", real.display());
    }
    if let Some(parent) = real.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = git_run(&cfg.repo_root, &["worktree", "prune"]);
    if let Some(branch) = branch {
        if create_branch {
            git_run(
                &cfg.repo_root,
                &[
                    "worktree",
                    "add",
                    "--no-checkout",
                    "-b",
                    branch,
                    &real.to_string_lossy(),
                    base,
                ],
            )?;
        } else {
            git_run(
                &cfg.repo_root,
                &[
                    "worktree",
                    "add",
                    "--no-checkout",
                    &real.to_string_lossy(),
                    branch,
                ],
            )?;
        }
    } else {
        git_run(
            &cfg.repo_root,
            &[
                "worktree",
                "add",
                "--no-checkout",
                "--detach",
                &real.to_string_lossy(),
                base,
            ],
        )?;
    }
    let head = git_output(&real, &["rev-parse", "HEAD"])?.trim().to_string();

    // 注册之后的任何失败都要回滚：摘路由、删真实 worktree；仅当分支是
    // 本次用 -b 新建时才删，避免误删调用方原有的分支。
    let rollback = || {
        let _ = pipe::call_for_repo(
            &cfg.pipe_name,
            Some(&cfg.repo_root),
            &PipeRequest::RemoveCas { name: name.to_string() },
            Duration::from_secs(5),
        );
        // add 末段可能已把 git 账本指向挂载视图：先改回真实目录，后续的
        // `worktree remove` 才能按真实路径匹配到工作树。
        let _ = wtfs_core::worktree_gitdir::set_recorded_worktree_path(&real, &real);
        let mut removed = false;
        for _ in 0..5 {
            if git_run(
                &cfg.repo_root,
                &["worktree", "remove", "--force", &real.to_string_lossy()],
            )
            .is_ok()
            {
                removed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if !removed {
            let _ = std::fs::remove_dir_all(&real);
            let _ = git_run(&cfg.repo_root, &["worktree", "prune"]);
        }
        if create_branch {
            if let Some(branch) = branch {
                let _ = git_run(&cfg.repo_root, &["branch", "-D", branch]);
            }
        }
    };

    let register = match pipe::call_for_repo(
        &cfg.pipe_name,
        Some(&cfg.repo_root),
        &PipeRequest::RegisterCas {
            name: name.to_string(),
            real_worktree: real.to_string_lossy().into_owned(),
            head,
            absorbing: true,
        },
        Duration::from_secs(30),
    ) {
        Ok(value) => value,
        Err(e) => {
            rollback();
            return Err(e);
        }
    };
    if !pipe_ok(&register) {
        rollback();
        bail!("register cas failed: {register}");
    }

    if let Err(e) = git_run(&virtual_path, &["reset", "--hard"]) {
        rollback();
        return Err(e);
    }
    let finish = match pipe::call_for_repo(
        &cfg.pipe_name,
        Some(&cfg.repo_root),
        &PipeRequest::FinishCas { name: name.to_string() },
        Duration::from_secs(5),
    ) {
        Ok(value) => value,
        Err(e) => {
            rollback();
            return Err(e);
        }
    };
    if !pipe_ok(&finish) {
        rollback();
        bail!("finish cas failed: {finish}");
    }
    let status = match git_output(&virtual_path, &["status", "--porcelain"]) {
        Ok(value) => value,
        Err(e) => {
            rollback();
            return Err(e);
        }
    };
    if !status.trim().is_empty() {
        rollback();
        bail!("worktree status not clean: {status}");
    }

    // CAS 视图已在挂载点服务：把 git 账本指过去。真实目录只含按需
    // hydrate 的文件，`git worktree list` 若仍报真实路径，构建 / IDE /
    // 脚本在里面找文件必然缺（`include_bytes!` 报缺资源即此）。
    if let Err(e) = wtfs_core::worktree_gitdir::set_recorded_worktree_path(&real, &virtual_path) {
        rollback();
        return Err(anyhow::anyhow!("point worktree gitdir at the mount view: {e}"));
    }

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": true,
                "name": name,
                "path": virtual_path.display().to_string(),
                "real_worktree": real.display().to_string(),
                "state": "ready",
            }))?
        );
    } else {
        println!("worktree {name} ready at {}", virtual_path.display());
    }
    Ok(())
}

/// `wtfs worktree-remove`：先注销 CAS 视图，再删真实 worktree（以及未挂载时
/// 回退落在 `.tower/worktrees/<name>` 的普通 git worktree）。
///
/// 删除失败绝不能虚报成功：重试等待句柄释放，兜底 `remove_dir_all` +
/// prune，目录仍残留时以非零退出码报错。
fn cmd_worktree_remove(cfg: &DaemonConfig, name: &str, as_json: bool) -> anyhow::Result<()> {
    ensure_valid_worktree_name(name)?;
    ensure_git(&cfg.repo_root)?;
    let real = cfg.store_root.join("cas-wt").join(name);

    // 先注销 CAS 视图：管道不可达（daemon 离线）忽略；在线拒绝记录错误。
    let mut cas_warning: Option<String> = None;
    match pipe::call_for_repo(
        &cfg.pipe_name,
        Some(&cfg.repo_root),
        &PipeRequest::RemoveCas { name: name.to_string() },
        Duration::from_secs(5),
    ) {
        Ok(value) if pipe_ok(&value) => {}
        Ok(value) => cas_warning = Some(format!("remove cas rejected: {value}")),
        Err(_) => {}
    }
    if let Some(warning) = &cas_warning {
        eprintln!("wtfs: warning: {warning}");
    }

    // 账本可能指向挂载视图（挂载期写入）；`git worktree remove` 只认账本
    // 里记录的路径，先改回真实目录才能按真实路径删除。
    if real.join(".git").is_file() {
        if let Err(e) = wtfs_core::worktree_gitdir::set_recorded_worktree_path(&real, &real) {
            eprintln!("wtfs: warning: restore worktree gitdir: {e}");
        }
    }

    remove_git_worktree_dir(&cfg.repo_root, &real);
    if real.exists() {
        bail!(
            "real worktree still present after removal: {}{}",
            real.display(),
            cas_warning
                .as_deref()
                .map(|w| format!("; last cas error: {w}"))
                .unwrap_or_default()
        );
    }

    let fallback = cfg.mount_point.join(name);
    if !is_reparse_point(&cfg.mount_point) && fallback.exists() {
        remove_git_worktree_dir(&cfg.repo_root, &fallback);
        if fallback.exists() {
            bail!(
                "fallback worktree still present after removal: {}{}",
                fallback.display(),
                cas_warning
                    .as_deref()
                    .map(|w| format!("; last cas error: {w}"))
                    .unwrap_or_default()
            );
        }
    }

    if as_json {
        let mut out = serde_json::json!({
            "ok": true,
            "name": name,
            "real_worktree": real.display().to_string(),
        });
        if let Some(warning) = cas_warning {
            out["warning"] = serde_json::Value::String(warning);
        }
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("worktree {name} removed");
    }
    Ok(())
}

fn remove_git_worktree_dir(repo_root: &Path, target: &Path) {
    let mut removed = false;
    for _ in 0..5 {
        if git_run(
            repo_root,
            &["worktree", "remove", "--force", &target.to_string_lossy()],
        )
        .is_ok()
        {
            removed = true;
            break;
        }
        if !target.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !removed {
        if target.exists() {
            let _ = std::fs::remove_dir_all(target);
        }
        let _ = git_run(repo_root, &["worktree", "prune"]);
    }
}

/// `wtfs worktree-status`：查询 worktree 是否已注册。
///
/// daemon 在线时查路由（CAS/B1 都算注册）；离线时查 store 里的真实
/// worktree；挂载点未挂载时兜底识别回退到 `.tower/worktrees/<name>` 的
/// 本仓普通 git worktree。只有响应 ok 且仓库归属一致时才信 daemon 的路由表
/// ——跨仓应答视同离线，绝不误报其他仓库的注册状态。给 Kimi Code 的 worktree
/// 校验用，避免它直接对虚拟路径做 realpath（WinFSP 目录挂载下 Node 原生
/// realpath 返回 UNKNOWN）。
fn cmd_worktree_status(cfg: &DaemonConfig, name: &str, as_json: bool) -> anyhow::Result<()> {
    ensure_valid_worktree_name(name)?;
    let real = cfg.store_root.join("cas-wt").join(name);
    let fallback = cfg.mount_point.join(name);
    let (registered, source) =
        match pipe::call_for_repo(
            &cfg.pipe_name,
            Some(&cfg.repo_root),
            &PipeRequest::Status,
            Duration::from_millis(800),
        ) {
            Ok(value) if pipe_ok(&value) && status_serves_repo(&value, &cfg.repo_root) => {
                let found = value["status"]["worktrees"]
                    .as_array()
                    .is_some_and(|ws| ws.iter().any(|w| w["name"].as_str() == Some(name)));
                if found || status_mounted(&value) || is_reparse_point(&cfg.mount_point) {
                    (found, "daemon")
                } else if is_registered_git_worktree(&cfg.repo_root, &fallback) {
                    (true, "git-fallback")
                } else {
                    (false, "daemon")
                }
            }
            _ => {
                if real.join(".git").is_file() {
                    (true, "offline")
                } else if !is_reparse_point(&cfg.mount_point)
                    && is_registered_git_worktree(&cfg.repo_root, &fallback)
                {
                    (true, "git-fallback")
                } else {
                    (false, "offline")
                }
            }
        };
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": true,
                "name": name,
                "registered": registered,
                "source": source,
                "real_worktree": real.display().to_string(),
            }))?
        );
    } else {
        println!("worktree {name}: registered={registered} ({source})");
    }
    Ok(())
}

fn is_registered_git_worktree(repo_root: &Path, worktree_path: &Path) -> bool {
    if !worktree_path.join(".git").is_file() {
        return false;
    }
    let Ok(git_dir_raw) = git_output(worktree_path, &["rev-parse", "--git-dir"]) else {
        return false;
    };
    let Ok(common_dir_raw) = git_output(repo_root, &["rev-parse", "--git-common-dir"]) else {
        return false;
    };
    let git_dir = PathBuf::from(git_dir_raw.trim());
    let git_dir = if git_dir.is_absolute() {
        git_dir
    } else {
        worktree_path.join(git_dir)
    };
    if !git_dir.is_dir() {
        return false;
    }
    let common_dir = PathBuf::from(common_dir_raw.trim());
    let common_dir = if common_dir.is_absolute() {
        common_dir
    } else {
        repo_root.join(common_dir)
    };
    let admin_root = config::normalize_root(&common_dir.join("worktrees"));
    let resolved = config::normalize_root(&git_dir);
    resolved.starts_with(&format!("{admin_root}/"))
}

/// 启动即失败：git 缺失或仓库无效时，不再等到第一次 spawn git 才报错。
fn ensure_git(repo: &Path) -> anyhow::Result<()> {
    wtfs_core::preflight_git(repo).map_err(|e| anyhow::anyhow!("{e}"))
}

fn git_run(dir: &Path, args: &[&str]) -> anyhow::Result<()> {
    let out = run_git(dir, args)?;
    if !out.status.success() {
        bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// 在 `dir` 下跑只读 git 命令，成功返回 stdout。
fn git_output(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = run_git(dir, args)?;
    if !out.status.success() {
        bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// `git -C <dir> <args>`：经 [`wtfs_core::git_command`] 清掉继承自调用方
/// （git hook / Tower 进程）的 GIT_* 环境变量并限时。
fn run_git(
    dir: &Path,
    args: &[&str],
) -> anyhow::Result<std::process::Output> {
    let mut cmd = wtfs_core::git_command();
    cmd.arg("-C").arg(dir).args(args);
    wtfs_core::run_command_with_timeout(&mut cmd, wtfs_core::DEFAULT_GIT_TIMEOUT)
        .map_err(|e| anyhow::anyhow!("git {args:?} failed: {e}"))
}

// ---- detect ----

/// 解析 `dir` 所在 Git 仓库的主仓库根与公共 git 目录：linked worktree 用
/// `git rev-parse --git-common-dir` 归一到主仓库；普通仓库即 show-toplevel；
/// 子目录同样向上归一。失败（非仓库等）返回 None。
fn main_repo_root(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let top = git_output(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    let top = config::to_absolute(PathBuf::from(top.trim()));
    let common = git_output(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()
    .or_else(|| git_output(dir, &["rev-parse", "--git-common-dir"]).ok())?;
    let common = PathBuf::from(common.trim());
    let common = if common.is_absolute() {
        common
    } else {
        config::to_absolute(top.join(common))
    };
    let root = if common.file_name().is_some_and(|name| name == ".git") {
        common
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| top.clone())
    } else {
        top.clone()
    };
    Some((root, common))
}

/// 仓库根 `.gitattributes` 是否声明了 wtfs 不支持的属性（非注释行含
/// `filter=lfs` 或 `working-tree-encoding`）。
fn has_unsupported_attributes(repo: &Path) -> bool {
    let Ok(content) = std::fs::read_to_string(repo.join(".gitattributes")) else {
        return false;
    };
    content.lines().any(|line| {
        let line = line.trim();
        !line.is_empty()
            && !line.starts_with('#')
            && (line.contains("filter=lfs") || line.contains("working-tree-encoding"))
    })
}

/// `wtfs detect`：只读探测，不 mount、不创建目录。
///
/// 仓库路径来源：`--repo`，缺省用当前目录；子目录 / linked worktree 一律
/// 归一到主仓库根，再检查主仓库的 `.tower/`（Tower workspace）。输出给
/// Kimi Code 的 worktree backend 用。
fn cmd_detect(
    repo: Option<&Path>,
    store_root: Option<&Path>,
    as_json: bool,
) -> anyhow::Result<()> {
    let cwd = match repo {
        Some(p) => config::to_absolute(p.to_path_buf()),
        None => std::env::current_dir().context("current dir unavailable")?,
    };

    let mut supported = false;
    let mut reason: Option<&str> = None;
    let mut repo_root: Option<PathBuf> = None;
    let mut common_git_dir: Option<PathBuf> = None;
    let mut tower_dir: Option<PathBuf> = None;
    let mut store: Option<PathBuf> = store_root.map(Path::to_path_buf);
    let mut mount_point: Option<PathBuf> = None;
    let mut repo_id: Option<String> = None;
    let mut pipe_name: Option<String> = None;

    if !cfg!(windows) {
        reason = Some("not-windows");
    } else if !cwd.is_dir() {
        reason = Some("repo-path-not-found");
    } else if let Err(e) = wtfs_core::preflight_git(&cwd) {
        reason = Some(match e {
            wtfs_core::GitPreflightError::GitNotFound(_) => "git-not-found",
            wtfs_core::GitPreflightError::NotARepository { .. } => "not-a-git-repo",
        });
    } else if let Some((main_root, common)) = main_repo_root(&cwd) {
        let tower = main_root.join(".tower");
        repo_root = Some(main_root.clone());
        common_git_dir = Some(common);
        tower_dir = Some(tower.clone());
        mount_point = Some(tower.join("worktrees"));
        let derived = DaemonConfig::for_repo(&main_root);
        repo_id = Some(config::repo_id(&main_root));
        pipe_name = Some(derived.pipe_name.clone());
        if store.is_none() {
            store = Some(derived.store_root);
        }
        // `.tower` 可能是基准/临时目录残留；真正的 Tower workspace
        // 至少有 comms（state.json）或 worktrees 挂载点。
        if tower.join("comms").is_dir() || tower.join("worktrees").is_dir() {
            if has_unsupported_attributes(&main_root) {
                // LFS / working-tree-encoding 与 CAS 按需 hydration 不兼容。
                reason = Some("lfs-not-supported");
            } else {
                supported = true;
            }
        } else {
            reason = Some("tower-workspace-missing");
        }
        if supported && wtfs_daemon::preflight_winfsp().is_err() {
            supported = false;
            reason = Some("winfsp-not-found");
        }
    } else {
        reason = Some("not-a-git-repo");
    }

    let out = serde_json::json!({
        "supported": supported,
        "reason": reason,
        "repo_root": repo_root.as_ref().map(|p| p.display().to_string()),
        "repo_id": repo_id,
        "pipe_name": pipe_name,
        "git_common_dir": common_git_dir.as_ref().map(|p| p.display().to_string()),
        "tower_dir": tower_dir.as_ref().map(|p| p.display().to_string()),
        "store_root": store.as_ref().map(|p| p.display().to_string()),
        "mount_point": mount_point.as_ref().map(|p| p.display().to_string()),
        "version": env!("CARGO_PKG_VERSION"),
    });

    if as_json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else if supported {
        println!(
            "supported: wtfs\nrepo: {}\nstore: {}\nmount: {}\npipe: {}",
            out["repo_root"].as_str().unwrap_or("-"),
            out["store_root"].as_str().unwrap_or("-"),
            out["mount_point"].as_str().unwrap_or("-"),
            out["pipe_name"].as_str().unwrap_or("-"),
        );
    } else {
        println!(
            "supported: git\nreason: {}",
            reason.unwrap_or("unknown")
        );
    }
    Ok(())
}

// ---- mount / unmount / status ----

/// 拉起 detached 守护进程（B070100）。
///
/// 仅 `Stdio::null()` 切不断句柄泄漏：Windows 上 Rust 的 `Command` 经
/// `CreateProcess(bInheritHandles=TRUE)` 拉起子进程，会把本进程**所有**
/// 可继承句柄原样带入——包括 caller（PowerShell/管道重定向脚本）交给
/// wtfs.exe 的管道写端。管道写端若被 wtfsd 持有，调用方等的是 EOF 而
/// 非进程退出，wtfs.exe 退出后 EOF 永不到来（M5 实测两次复现，且
/// `tests/spawn_stdio_regression.rs` 验证过 null-only 方案不够）。
/// 因此：
///
/// 1. stdio 全部置 `Stdio::null()`（wtfsd 日志走
///    `%LOCALAPPDATA%\wtfs\logs\wtfsd-<repo-id>.log`，不依赖 caller 的 stdio）；
/// 2. Windows 下 spawn 期间临时清掉自身 stdio 句柄的 inherit 标志，
///    spawn 完成后恢复（wtfs-cli 单线程，窗口内无并发 spawn）；
/// 3. Windows 下另加 `DETACHED_PROCESS|CREATE_NO_WINDOW`（脱离控制台、
///    不弹窗）。
///
/// 回归测试：`tests/spawn_stdio_regression.rs`（三进程自举，等 EOF）、
/// `tests/mount_stdio.rs`（ignored，真实挂载端到端）。
pub fn spawn_detached(cmd: &mut Command) -> std::io::Result<Child> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
        // spawn 窗口内清 inherit 标志：阻断 bInheritHandles=TRUE 的句柄泄漏。
        let guard = DetachedStdioGuard::clear_own_stdio();
        let child = cmd.spawn();
        drop(guard);
        child
    }
    #[cfg(not(windows))]
    {
        cmd.spawn()
    }
}

/// spawn detached 子进程期间清掉自身 stdio 句柄 inherit 标志的守卫
/// （B070100）。drop 时恢复原状；无 stdio（NULL/INVALID）或 console 伪
/// 句柄（查询失败）跳过且不影响恢复。
#[cfg(windows)]
struct DetachedStdioGuard {
    /// 已清除 inherit 标志的句柄及其原标志。
    saved: Vec<(HANDLE, u32)>,
}

#[cfg(windows)]
impl DetachedStdioGuard {
    fn clear_own_stdio() -> Self {
        use windows::Win32::Foundation::{
            GetHandleInformation, HANDLE_FLAGS, HANDLE_FLAG_INHERIT, SetHandleInformation,
        };
        use windows::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        let mut saved = Vec::new();
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // 无 stdio（NULL/INVALID_HANDLE_VALUE）→ 没有可泄漏的句柄，跳过。
            let Ok(handle) = (unsafe { GetStdHandle(which) }) else {
                continue;
            };
            if handle.is_invalid() {
                continue;
            }
            let mut flags = 0u32;
            // console 伪句柄等查询失败 → 不是管道/文件句柄，跳过。
            if unsafe { GetHandleInformation(handle, &mut flags) }.is_err() {
                continue;
            }
            if flags & HANDLE_FLAG_INHERIT.0 == 0 {
                continue;
            }
            // 清 inherit 标志；失败（罕见）则不记入恢复表，泄漏窗口退化为旧行为。
            if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }
                .is_ok()
            {
                saved.push((handle, flags));
            }
        }
        Self { saved }
    }
}

#[cfg(windows)]
impl Drop for DetachedStdioGuard {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{
            HANDLE_FLAGS, HANDLE_FLAG_INHERIT, SetHandleInformation,
        };
        for (handle, flags) in &self.saved {
            unsafe {
                let _ = SetHandleInformation(*handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(*flags));
            }
        }
    }
}

#[cfg(windows)]
use windows::Win32::Foundation::HANDLE;

/// 错误提示指向的 daemon 日志：hub 管道为 `logs/wtfsd-hub.log`，其余为
/// 按仓库派生的 `logs/wtfsd-<repo-id>.log`。
fn daemon_log_hint(cfg: &DaemonConfig) -> PathBuf {
    if is_hub_pipe(cfg) {
        if let Some(root) = config::wtfs_root_dir() {
            return root.join("logs").join("wtfsd-hub.log");
        }
    }
    cfg.log_file_path()
}

/// 该配置是否面向 Hub 管道（spawn `wtfsd --hub`、探活语义随之切换）。
fn is_hub_pipe(cfg: &DaemonConfig) -> bool {
    cfg.pipe_name == config::DEFAULT_HUB_PIPE_NAME
}

/// 已有 daemon 应答时的处置（spec §3.5 冷启动保护）。
#[derive(Debug)]
enum ProbeVerdict {
    /// 服务就绪（已按 quiet/json 报告，调用方直接返回）。
    Ready,
    /// 同仓在线但尚未 mounted（不重复 spawn，继续轮询等待）。
    Wait,
    /// 管道不可用/被其他仓库占用（调用方杀掉已拉起的子进程并报错）。
    Occupied(String),
}

/// 解读一次 Status 探测应答。
///
/// * hub 管道对未加载仓库的 repo 路由 Status 返回 ok:false（hub 不在
///   Status 上懒加载）——视为“hub 在位”，挂载由后续 RegisterCas/Gc 请求
///   懒加载触发；
/// * per-repo 管道的拒绝或跨仓应答一律 [`ProbeVerdict::Occupied`]，
///   绝不假成功（防串台）。
fn handle_probe(cfg: &DaemonConfig, value: &serde_json::Value, quiet: bool, json: bool) -> ProbeVerdict {
    if !pipe_ok(value) {
        if value.get("error").and_then(|e| e.as_str()) == Some("wtfsd is starting") {
            return ProbeVerdict::Wait;
        }
        if is_hub_pipe(cfg) {
            report_mount_ready(cfg, Some(value), quiet, json);
            return ProbeVerdict::Ready;
        }
        return ProbeVerdict::Occupied(format!(
            "pipe {} rejected status: {value}",
            cfg.pipe_name
        ));
    }
    if !status_serves_repo(value, &cfg.repo_root) {
        return ProbeVerdict::Occupied(format!(
            "pipe {} is already served by a daemon for repo {:?}, not {:?}; \
             stop that daemon first (wtfs unmount) or pass --pipe to choose another pipe",
            cfg.pipe_name,
            value["status"]["repo_root"].as_str().unwrap_or(""),
            cfg.repo_root.display()
        ));
    }
    if status_mounted(value) {
        report_mount_ready(cfg, Some(value), quiet, json);
        return ProbeVerdict::Ready;
    }
    ProbeVerdict::Wait
}

/// `wtfs mount`：确保目标仓库的 daemon（或 hub）在位且挂载就绪。
///
/// 冷启动单飞（spec §3.5）：先锁外快探活；未命中则持
/// `<store_root>/cli-mount.lock` 后**再次**探活——等待锁期间已被并发兄弟
/// CLI 拉起时直接复用，绝不双 spawn。拉起后轮询校验
/// `mounted && same_repo`，发现管道被其他仓库占用立即杀子进程报错。
fn cmd_mount(
    cfg: &DaemonConfig,
    base: Option<&str>,
    wait_secs: u64,
    quiet: bool,
    json: bool,
) -> anyhow::Result<()> {
    // 锁外快探活：已就绪或跨仓占用在此了结；同仓启动中则直接进等待。
    match probe_status(cfg) {
        Some(value) => {
            return match handle_probe(cfg, &value, quiet, json) {
                ProbeVerdict::Ready => Ok(()),
                ProbeVerdict::Wait => wait_for_mount(cfg, wait_secs, quiet, json, None),
                ProbeVerdict::Occupied(reason) => bail!("{reason}"),
            };
        }
        None => {}
    }

    ensure_git(&cfg.repo_root)?;
    if let Err(e) = wtfs_daemon::preflight_winfsp() {
        bail!("{e}");
    }
    std::fs::create_dir_all(&cfg.store_root)
        .with_context(|| format!("create store root {}", cfg.store_root.display()))?;
    let lock_path = cfg.store_root.join("cli-mount.lock");
    let _mount_lock = FileLock::acquire_timeout(&lock_path, Duration::from_secs(wait_secs.max(30)))
        .with_context(|| format!("acquire cold-start lock {}", lock_path.display()))?;

    // 二次探活：等锁期间可能已被并发兄弟 CLI 拉起（直接复用）。
    let child = match probe_status(cfg) {
        Some(value) => match handle_probe(cfg, &value, quiet, json) {
            ProbeVerdict::Ready => return Ok(()),
            // 同仓在线但尚未 mounted：等它完成挂载，绝不拉起第二个 wtfsd。
            ProbeVerdict::Wait => None,
            ProbeVerdict::Occupied(reason) => bail!("{reason}"),
        },
        None => Some(spawn_daemon(cfg, base, quiet)?),
    };
    wait_for_mount(cfg, wait_secs, quiet, json, child)
}

/// 拉起 detached wtfsd（per-repo 模式带 `--repo/--store-root/--pipe`；
/// hub 模式只传 `--hub`，仓库由 hub 按请求懒加载）。
fn spawn_daemon(cfg: &DaemonConfig, base: Option<&str>, quiet: bool) -> anyhow::Result<Child> {
    // 模板预建（缺模板不阻塞 mount：FS 会走全量 copy 兜底，但显式建一次
    // 能让首个 worktree 直接 dedupe）。worktree-add 的冷启动绝不传 base。
    if let Some(base_ref) = base {
        let store = SqliteTemplateStore::open(&cfg.store_root)
            .with_context(|| format!("open template store {}", cfg.store_root.display()))?;
        let template = store.create_or_update(&TemplateSpec::new(&cfg.repo_root, base_ref))?;
        if !quiet {
            println!(
                "template ready: {} @ {} ({})",
                template.id, template.base_commit, template.tree_path.display()
            );
        }
    }
    let exe = std::env::current_exe()?.with_file_name("wtfsd.exe");
    if !exe.is_file() {
        bail!(
            "wtfsd not found at {}; build the workspace first (cargo build) so wtfs and wtfsd sit side by side",
            exe.display()
        );
    }
    let mut cmd = Command::new(&exe);
    if is_hub_pipe(cfg) {
        cmd.arg("--hub");
    } else {
        cmd.arg("--repo")
            .arg(&cfg.repo_root)
            .arg("--store-root")
            .arg(&cfg.store_root)
            .arg("--pipe")
            .arg(&cfg.pipe_name);
    }
    let child = spawn_detached(&mut cmd).with_context(|| format!("spawn {}", exe.display()))?;
    if !quiet {
        println!("wtfsd spawned (pid {})", child.id());
    }
    Ok(child)
}

/// 轮询至就绪：每次 Status 都必须同时满足 same_repo 与 mounted；只在最终
/// 就绪时报告一次。失败路径顺带清理已拉起的 detached 进程。
fn wait_for_mount(
    cfg: &DaemonConfig,
    wait_secs: u64,
    quiet: bool,
    json: bool,
    mut child: Option<Child>,
) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(wait_secs);
    loop {
        match probe_status_timeout(cfg, MOUNT_POLL_PROBE) {
            Some(value) => match handle_probe(cfg, &value, quiet, json) {
                ProbeVerdict::Ready => return Ok(()),
                ProbeVerdict::Wait => {
                    if std::time::Instant::now() >= deadline {
                        kill_child(&mut child);
                        bail!(
                            "wtfsd for {} is reachable but not mounted within {wait_secs}s; check {}",
                            cfg.repo_root.display(),
                            daemon_log_hint(cfg).display()
                        );
                    }
                }
                ProbeVerdict::Occupied(reason) => {
                    kill_child(&mut child);
                    bail!("{reason}");
                }
            },
            None if std::time::Instant::now() < deadline => {}
            None => {
                kill_child(&mut child);
                bail!(
                    "wtfsd did not become reachable on {} within {wait_secs}s; check {}",
                    cfg.pipe_name,
                    daemon_log_hint(cfg).display()
                );
            }
        }
        std::thread::sleep(MOUNT_POLL_INTERVAL);
    }
}

fn kill_child(child: &mut Option<Child>) {
    if let Some(mut child) = child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// 快速探活：在线返回响应（无论 ok 真假），离线返回 None。
fn probe_status(cfg: &DaemonConfig) -> Option<serde_json::Value> {
    probe_status_timeout(cfg, PROBE_TIMEOUT)
}

fn probe_status_timeout(cfg: &DaemonConfig, timeout: Duration) -> Option<serde_json::Value> {
    pipe::call_for_repo(
        &cfg.pipe_name,
        Some(&cfg.repo_root),
        &PipeRequest::Status,
        timeout,
    )
    .ok()
}

/// 响应是否 `{"ok": true, ...}`。
fn pipe_ok(value: &serde_json::Value) -> bool {
    value.get("ok") == Some(&serde_json::Value::Bool(true))
}

/// Status 应答里的 repo_root 是否就是请求的仓库（规范化路径一致）。
fn status_serves_repo(value: &serde_json::Value, repo_root: &Path) -> bool {
    let status_repo = value["status"]["repo_root"].as_str().unwrap_or_default();
    !status_repo.is_empty()
        && config::normalize_root(Path::new(status_repo)) == config::normalize_root(repo_root)
}

fn status_mounted(value: &serde_json::Value) -> bool {
    value["status"]["mounted"] == serde_json::Value::Bool(true)
}

/// 就绪报告：`--json` 打印最终一段协议 JSON；人读模式打印一行摘要
/// （不再每 200ms 刷屏）。quiet（worktree-add --json 路径）全程静默。
fn report_mount_ready(
    cfg: &DaemonConfig,
    value: Option<&serde_json::Value>,
    quiet: bool,
    json: bool,
) {
    if quiet {
        return;
    }
    if json {
        match value {
            Some(value) => println!("{value}"),
            None => println!("{}", serde_json::json!({ "ok": true, "mounted": true })),
        }
        return;
    }
    let mounted = value
        .and_then(|v| v.get("status"))
        .and_then(|s| s.get("mounted"))
        .and_then(|m| m.as_bool())
        .unwrap_or(false);
    if mounted {
        println!("mounted at {}", cfg.mount_point.display());
    } else if is_hub_pipe(cfg) {
        println!("wtfsd hub ready on {}", cfg.pipe_name);
    } else {
        println!("wtfsd ready on {}", cfg.pipe_name);
    }
}

/// CLI 侧的活跃 daemon 视图（`run_state::LiveDaemonInfo` 投影）。
#[derive(Debug, Clone)]
struct LiveDaemon {
    repo_id: String,
    repo_root: PathBuf,
    mount_point: PathBuf,
    store_root: PathBuf,
    pipe_name: String,
    pid: u32,
    mode: String,
    /// 探活拿到的 mounted 状态（None = 可达但归属不符或超时）。
    mounted: Option<bool>,
}

/// 全机活跃守护进程（`run/*.json` 探活；hub 托管仓以 `mode: "hub"`、
/// pipe 指向 hub 管道的登记出现）。
fn live_daemons() -> Vec<LiveDaemon> {
    let Some(run_dir) = run_state::default_run_dir() else {
        return Vec::new();
    };
    run_state::list_live_daemons(&run_dir)
        .into_iter()
        .map(|info| LiveDaemon {
            repo_id: info.record.repo_id,
            repo_root: PathBuf::from(info.record.repo_root),
            mount_point: PathBuf::from(info.record.mount_point),
            store_root: PathBuf::from(info.record.store_root),
            pipe_name: info.record.pipe_name,
            pid: info.record.pid,
            mode: info.record.mode,
            mounted: info.status.as_ref().map(|s| s.mounted),
        })
        .collect()
}

fn is_hub_daemon(daemon: &LiveDaemon) -> bool {
    daemon.mode == "hub" || daemon.pipe_name == config::DEFAULT_HUB_PIPE_NAME
}

/// `wtfs unmount`：停本仓 daemon 并等挂载点真正消失；`--all` 停全机。
fn cmd_unmount(
    repo: Option<&Path>,
    pipe: Option<&str>,
    all: bool,
    json: bool,
) -> anyhow::Result<()> {
    if all {
        return unmount_all(json);
    }
    if repo.is_none() {
        if let Some(explicit_pipe) = pipe {
            let mount_point = pipe::call(explicit_pipe, &PipeRequest::Status, PROBE_TIMEOUT)
                .ok()
                .and_then(|v| v["status"]["mount_point"].as_str().map(PathBuf::from));
            let value = pipe::call(explicit_pipe, &PipeRequest::Stop, PIPE_TIMEOUT)?;
            print_pipe_value(&value, json);
            if let Some(mp) = &mount_point {
                if !json {
                    println!("wtfsd stopped; waiting for {}", mp.display());
                }
                wait_junction_gone(mp)?;
                if !json {
                    println!("unmounted {}", mp.display());
                }
            } else if !json {
                println!("wtfsd stopped; unmounting");
            }
            return Ok(());
        }
    }
    let repo_root = resolve_repo(repo)?
        .context("wtfs unmount needs --repo/--all, or run inside a git repository")?;
    let mut cfg = DaemonConfig::for_repo(&repo_root);
    if let Some(pipe) = pipe {
        cfg.pipe_name = pipe.to_string();
    }
    let envelope = envelope_repo(repo.is_some(), pipe.is_some(), &cfg);
    // 防误停：附带仓库信封前先确认管道服务的就是本仓（老 daemon 无信封
    // 校验时的 CLI 侧防线）。
    if envelope.is_some() {
        if let Some(value) = probe_status(&cfg) {
            if pipe_ok(&value) && !status_serves_repo(&value, &cfg.repo_root) {
                bail!(
                    "pipe {} is served by a daemon for repo {:?}, not {:?}; refusing to stop it",
                    cfg.pipe_name,
                    value["status"]["repo_root"].as_str().unwrap_or(""),
                    cfg.repo_root.display()
                );
            }
        }
    }
    let value = pipe::call_for_repo(&cfg.pipe_name, envelope, &PipeRequest::Stop, PIPE_TIMEOUT)?;
    print_pipe_value(&value, json);
    if !json {
        println!("wtfsd stopped; waiting for {}", cfg.mount_point.display());
    }
    wait_junction_gone(&cfg.mount_point)?;
    if !json {
        println!("unmounted {}", cfg.mount_point.display());
    }
    Ok(())
}

/// 轮询等挂载点重解析点消失：Stop 响应常先于卸载完成。
fn wait_junction_gone(mount_point: &Path) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + UNMOUNT_WAIT;
    while is_reparse_point(mount_point) {
        if std::time::Instant::now() >= deadline {
            bail!(
                "{} is still a reparse point 5s after stop; check the daemon log",
                mount_point.display()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// `unmount --all`：逐个停全机活跃 daemon（hub 托管仓按仓卸载，其余仓库
/// 不受影响），hub 进程最后整体关停。逐项容错，汇总错误后非零退出。
fn unmount_all(json: bool) -> anyhow::Result<()> {
    let daemons = live_daemons();
    let mut stopped: Vec<serde_json::Value> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut handled: Vec<(String, String)> = Vec::new();
    let mut hub_pipes: Vec<String> = Vec::new();
    for daemon in &daemons {
        let key = (daemon.pipe_name.clone(), config::normalize_root(&daemon.repo_root));
        if handled.contains(&key) {
            continue;
        }
        handled.push(key);
        match pipe::call_for_repo(
            &daemon.pipe_name,
            Some(&daemon.repo_root),
            &PipeRequest::Stop,
            PIPE_TIMEOUT,
        ) {
            Ok(value) if pipe_ok(&value) => stopped.push(serde_json::json!({
                "pipe_name": daemon.pipe_name.clone(),
                "repo_root": daemon.repo_root.display().to_string(),
                "pid": daemon.pid,
                "mode": daemon.mode.clone(),
            })),
            Ok(value) => errors.push(format!(
                "{} (pipe {}): {value}",
                daemon.repo_root.display(),
                daemon.pipe_name
            )),
            Err(e) => errors.push(format!(
                "{} (pipe {}): {e:#}",
                daemon.repo_root.display(),
                daemon.pipe_name
            )),
        }
        if is_hub_daemon(daemon) && !hub_pipes.contains(&daemon.pipe_name) {
            hub_pipes.push(daemon.pipe_name.clone());
        }
    }
    // 无 repo 的 Stop 是 hub 级操作：关停整个 hub（其托管仓已逐个卸载）。
    for pipe_name in hub_pipes {
        match pipe::call(&pipe_name, &PipeRequest::Stop, PIPE_TIMEOUT) {
            Ok(_) => stopped.push(serde_json::json!({
                "pipe_name": pipe_name,
                "mode": "hub-stop",
            })),
            Err(e) => errors.push(format!("hub pipe {pipe_name}: {e:#}")),
        }
    }

    if json {
        println!(
            "{}",
            serde_json::json!({ "ok": errors.is_empty(), "stopped": stopped, "errors": errors })
        );
    } else if stopped.is_empty() && errors.is_empty() {
        println!("no live wtfs daemons");
    } else {
        for item in &stopped {
            println!("stopped {item}");
        }
        for err in &errors {
            println!("error: {err}");
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("unmount --all finished with {} error(s)", errors.len());
    }
}

/// `wtfs status`：单仓详情或 `--all` 全机汇总。
fn cmd_status(
    repo: Option<&Path>,
    pipe: Option<&str>,
    all: bool,
    json: bool,
) -> anyhow::Result<()> {
    if !all {
        if repo.is_none() {
            if let Some(explicit_pipe) = pipe {
                let value = pipe::call(explicit_pipe, &PipeRequest::Status, PIPE_TIMEOUT)?;
                if !pipe_ok(&value) {
                    bail!("pipe {explicit_pipe} rejected status: {value}");
                }
                print_single_status(&value, json)?;
                return Ok(());
            }
        }
        let resolved = resolve_repo(repo)?;
        if let Some(repo_root) = resolved {
            let mut cfg = DaemonConfig::for_repo(&repo_root);
            if let Some(pipe) = pipe {
                cfg.pipe_name = pipe.to_string();
            }
            let envelope = envelope_repo(repo.is_some(), pipe.is_some(), &cfg);
            match pipe::call_for_repo(&cfg.pipe_name, envelope, &PipeRequest::Status, PIPE_TIMEOUT)
            {
                Ok(value) if pipe_ok(&value) => {
                    print_single_status(&value, json)?;
                    return Ok(());
                }
                // 显式指定仓库或管道：如实报错，不静默改报全局。
                _ if repo.is_some() || pipe.is_some() => bail!(
                    "daemon for {} (pipe {}) did not answer status",
                    cfg.repo_root.display(),
                    cfg.pipe_name
                ),
                // cwd 推定的仓库 daemon 离线/未托管：落入全机汇总。
                _ => {}
            }
        }
    }
    print_status_all(json);
    Ok(())
}

fn print_single_status(value: &serde_json::Value, json: bool) -> anyhow::Result<()> {
    print_pipe_value(value, json);
    if !json {
        if value.get("status").is_some() {
            let report: StatusReport =
                serde_json::from_value(value["status"].clone()).context("decode status report")?;
            println!(
                "wtfsd pid {} up {}ms; mounted={} at {}",
                report.pid, report.uptime_ms, report.mounted, report.mount_point
            );
            println!(
                "repo={} store={} pipe={} dedupe={}",
                report.repo_root, report.store_root, report.pipe_name, report.dedupe_enabled
            );
            if report.worktrees.is_empty() {
                println!("worktrees: (none)");
            } else {
                println!("worktrees:");
                for wt in &report.worktrees {
                    println!("  {}\t{}\t{}", wt.name, wt.state, wt.worktree_id);
                }
            }
        } else if value.get("hub") == Some(&serde_json::Value::Bool(true)) {
            println!("wtfsd hub online: {value}");
        }
    }
    Ok(())
}

/// 全机活跃 daemon 汇总（`run/*.json` 探活）。
fn print_status_all(json: bool) {
    let mut daemons = live_daemons();
    daemons.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
    if json {
        let items: Vec<serde_json::Value> = daemons
            .iter()
            .map(|daemon| {
                serde_json::json!({
                    "repo_id": daemon.repo_id.clone(),
                    "repo_root": daemon.repo_root.display().to_string(),
                    "mount_point": daemon.mount_point.display().to_string(),
                    "store_root": daemon.store_root.display().to_string(),
                    "pipe_name": daemon.pipe_name.clone(),
                    "pid": daemon.pid,
                    "mode": daemon.mode.clone(),
                    "mounted": daemon.mounted,
                })
            })
            .collect();
        println!("{}", serde_json::json!({ "ok": true, "daemons": items }));
        return;
    }
    if daemons.is_empty() {
        println!("no live wtfs daemons");
        return;
    }
    println!("wtfs daemons ({}):", daemons.len());
    for daemon in &daemons {
        let state = match daemon.mounted {
            Some(true) => "mounted",
            Some(false) => "starting",
            None => "unresponsive",
        };
        println!(
            "  {} pid={} mode={} {}",
            daemon.repo_id, daemon.pid, daemon.mode, state
        );
        println!("    repo: {}", daemon.repo_root.display());
        println!("    pipe: {}", daemon.pipe_name);
        println!("    store: {}", daemon.store_root.display());
    }
}

// ---- template ----

fn cmd_template(
    repo: &Path,
    base: &str,
    store_root: Option<&Path>,
    updating: bool,
) -> anyhow::Result<()> {
    let cfg = DaemonConfig::for_repo(repo);
    let store_root = store_root.map(Path::to_path_buf).unwrap_or(cfg.store_root);
    ensure_git(repo)?;
    let store = SqliteTemplateStore::open(&store_root)
        .with_context(|| format!("open template store {}", store_root.display()))?;
    let template = store.create_or_update(&TemplateSpec::new(repo, base))?;
    let action = if updating { "updated" } else { "created" };
    println!(
        "template {} {}: {} @ {}",
        action,
        template.id,
        base,
        template.base_commit
    );
    println!("tree: {}", template.tree_path.display());
    println!("index: {}", template.index_path.display());
    Ok(())
}

// ---- gc ----

/// `wtfs gc`：单仓在线/离线 GC，或 `--all` 全机逐仓 GC。
fn cmd_gc(
    repo: Option<&Path>,
    store_root: Option<&Path>,
    pipe: Option<&str>,
    all: bool,
    dry_run: bool,
    max_age_days: u64,
    json: bool,
) -> anyhow::Result<()> {
    if all {
        if store_root.is_some() {
            bail!("--all scans the default per-repo layout; --store-root only applies to single-repo gc");
        }
        return gc_all(dry_run, max_age_days, json);
    }
    let repo_root = resolve_repo(repo)?
        .context("wtfs gc needs --repo/--all, or run inside a git repository")?;
    let mut cfg = DaemonConfig::for_repo(&repo_root);
    if let Some(root) = store_root {
        cfg.store_root = root.to_path_buf();
    }
    if let Some(pipe) = pipe {
        cfg.pipe_name = pipe.to_string();
    }
    let request = PipeRequest::Gc {
        dry_run,
        max_age_days: Some(max_age_days),
    };
    let envelope = envelope_repo(repo.is_some(), pipe.is_some(), &cfg);
    match pipe::call_for_repo(&cfg.pipe_name, envelope, &request, PIPE_TIMEOUT) {
        Ok(value) if pipe_ok(&value) => {
            print_pipe_value(&value, json);
            if !json {
                let summary = value["gc"]["summary"].as_str().unwrap_or("(no summary)");
                println!("gc (via daemon): {summary}");
                if !dry_run {
                    println!("{}", value["gc"]["report_summary"].as_str().unwrap_or(""));
                }
            }
            return Ok(());
        }
        // daemon 在线但拒绝（跨仓/未托管）：绝不静默回退到离线删除。
        Ok(value) => bail!("gc via daemon failed: {value}"),
        Err(_) => {}
    }
    gc_offline(&cfg, dry_run, max_age_days, json)
}

fn gc_offline(
    cfg: &DaemonConfig,
    dry_run: bool,
    max_age_days: u64,
    json: bool,
) -> anyhow::Result<()> {
    ensure_git(&cfg.repo_root)?;
    // 离线：直连存储。挂载中的 junction 绝不能按真实目录删。
    if is_reparse_point(&cfg.mount_point) {
        bail!(
            "{} is an active FS mount but the daemon pipe is unreachable (pipe: {}); \
             stop the daemon (wtfs unmount) or fix the pipe name before gc",
            cfg.mount_point.display(),
            cfg.pipe_name
        );
    }
    let ctx = GcContext {
        mount_root: &cfg.mount_point,
        store_root: &cfg.store_root,
        registry: None,
        mounted: false,
        max_age: Duration::from_secs(max_age_days * 24 * 3600),
    };
    let gc_plan = gc::plan(&ctx)?;
    print_gc_plan(&gc_plan, dry_run, json);
    if gc_plan.is_empty() {
        return Ok(());
    }
    if dry_run {
        if !json {
            println!("dry run: nothing removed (re-run without --dry-run to apply)");
        }
        return Ok(());
    }
    let report = gc::apply(&ctx, &gc_plan)?;
    print_gc_report(&report, json);
    Ok(())
}

/// `gc --all`：活跃 daemon 逐仓在线 GC（hub 托管仓同样按仓路由），再对
/// 默认布局中无 daemon 服务的遗留 store 离线补扫。
fn gc_all(dry_run: bool, max_age_days: u64, json: bool) -> anyhow::Result<()> {
    let daemons = live_daemons();
    let request = PipeRequest::Gc {
        dry_run,
        max_age_days: Some(max_age_days),
    };
    let mut results: Vec<serde_json::Value> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut handled: Vec<(String, String)> = Vec::new();
    for daemon in &daemons {
        let key = (
            daemon.pipe_name.clone(),
            config::normalize_root(&daemon.repo_root),
        );
        if handled.contains(&key) {
            continue;
        }
        handled.push(key);
        match pipe::call_for_repo(&daemon.pipe_name, Some(&daemon.repo_root), &request, PIPE_TIMEOUT)
        {
            Ok(value) if pipe_ok(&value) => results.push(serde_json::json!({
                "source": "daemon",
                "repo_root": daemon.repo_root.display().to_string(),
                "mode": daemon.mode.clone(),
                "gc": value["gc"],
            })),
            Ok(value) => errors.push(format!(
                "{} (pipe {}): {value}",
                daemon.repo_root.display(),
                daemon.pipe_name
            )),
            Err(e) => errors.push(format!(
                "{} (pipe {}): {e:#}",
                daemon.repo_root.display(),
                daemon.pipe_name
            )),
        }
    }

    // 离线补扫：登记未覆盖的 store（repo root 无法反解时跳过并如实记录）。
    for store in default_store_roots() {
        if daemons.iter().any(|daemon| daemon.store_root == store) {
            continue; // 活跃 daemon 的 store：已在线 GC。
        }
        let Some(repo_root) = store_repo_root(&store) else {
            errors.push(format!(
                "{}: repo root not recoverable (no cas-wt gitfile); skipped",
                store.display()
            ));
            continue;
        };
        if daemons.iter().any(|daemon| {
            config::normalize_root(&daemon.repo_root) == config::normalize_root(&repo_root)
        }) {
            continue; // 仓库仍被登记服务（如 hub 按需托管）：跳过离线扫描。
        }
        let mount_point = repo_root.join(".tower").join("worktrees");
        if is_reparse_point(&mount_point) {
            errors.push(format!(
                "{} is mounted but its daemon is unreachable; skipped (stop it first)",
                mount_point.display()
            ));
            continue;
        }
        let ctx = GcContext {
            mount_root: &mount_point,
            store_root: &store,
            registry: None,
            mounted: false,
            max_age: Duration::from_secs(max_age_days * 24 * 3600),
        };
        let outcome = gc::plan(&ctx).map(|plan| {
            let report = if dry_run || plan.is_empty() {
                None
            } else {
                match gc::apply(&ctx, &plan) {
                    Ok(report) => Some(report),
                    Err(e) => {
                        errors.push(format!("{}: apply: {e:#}", store.display()));
                        None
                    }
                }
            };
            (plan, report)
        });
        match outcome {
            Ok((plan, report)) => results.push(serde_json::json!({
                "source": "offline",
                "store_root": store.display().to_string(),
                "repo_root": repo_root.display().to_string(),
                "plan": plan,
                "report": report,
            })),
            Err(e) => errors.push(format!("{}: {e:#}", store.display())),
        }
    }

    if json {
        println!(
            "{}",
            serde_json::json!({ "ok": errors.is_empty(), "results": results, "errors": errors })
        );
    } else if results.is_empty() && errors.is_empty() {
        println!("gc --all: nothing to collect");
    } else {
        for item in &results {
            match item["source"].as_str() {
                Some("offline") => println!(
                    "gc (offline) {}: {} dead dir(s), {} orphan upper(s), {} old template(s)",
                    item["store_root"].as_str().unwrap_or("?"),
                    item["plan"]["dead_dirs"].as_array().map(Vec::len).unwrap_or(0),
                    item["plan"]["orphan_uppers"].as_array().map(Vec::len).unwrap_or(0),
                    item["plan"]["old_templates"].as_array().map(Vec::len).unwrap_or(0),
                ),
                _ => println!(
                    "gc ({}): {}",
                    item["mode"].as_str().unwrap_or("daemon"),
                    item["gc"]["summary"].as_str().unwrap_or("(no summary)")
                ),
            }
        }
        for err in &errors {
            println!("error: {err}");
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("gc --all finished with {} error(s)", errors.len());
    }
}

/// 默认布局下的全部 store 根（`%LOCALAPPDATA%\wtfs\repos\*`）。
fn default_store_roots() -> Vec<PathBuf> {
    let Some(repos_dir) = config::wtfs_root_dir().map(|root| root.join("repos")) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&repos_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect()
}

/// 从 store 的 `cas-wt/<name>/.git` gitfile 反解主仓库根（离线 GC 定位
/// 仓库与挂载点用；B1-only store 反解不出 → 调用方跳过）。
fn store_repo_root(store_root: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(store_root.join("cas-wt")).ok()?;
    for entry in entries.filter_map(|entry| entry.ok()) {
        let Ok(content) = std::fs::read_to_string(entry.path().join(".git")) else {
            continue;
        };
        let Some(gitdir) = content.trim().strip_prefix("gitdir:") else {
            continue;
        };
        let gitdir = PathBuf::from(gitdir.trim());
        let gitdir = if gitdir.is_absolute() {
            gitdir
        } else {
            config::to_absolute(entry.path().join(gitdir))
        };
        // `<common_git_dir>/worktrees/<name>` → 主仓库根 = `.git` 的父目录。
        let Some(common) = gitdir.ancestors().nth(2) else {
            continue;
        };
        let root = if common.file_name().is_some_and(|name| name == ".git") {
            common.parent().map(Path::to_path_buf)
        } else {
            Some(common.to_path_buf())
        };
        if let Some(root) = root.filter(|root| root.is_dir()) {
            return Some(root);
        }
    }
    None
}

fn print_gc_plan(gc_plan: &GcPlan, dry_run: bool, json: bool) {
    if json {
        println!("{}", serde_json::json!({ "dry_run": dry_run, "plan": gc_plan }));
        return;
    }
    println!("gc (offline): {}", gc_plan.summary());
    for dead in &gc_plan.dead_dirs {
        println!("  dead dir   {} ({})", dead.name, dead.reason);
    }
    for upper in &gc_plan.orphan_uppers {
        println!("  orphan upper wt-{} ({})", upper.worktree_id, upper.dir);
    }
    for meta in &gc_plan.orphan_cas_meta {
        println!("  orphan cas-meta {}", meta.name);
    }
    println!(
        "  cache          {} files, {} MB",
        gc_plan.cache_files,
        gc_plan.cache_bytes / (1024 * 1024)
    );
    for template in &gc_plan.old_templates {
        println!(
            "  old template {} @ {} ({}d, {})",
            template.id, template.base_commit, template.age_days, template.state
        );
    }
}

fn print_gc_report(report: &GcReport, json: bool) {
    if json {
        println!("{}", serde_json::json!({ "report": report }));
    } else {
        println!("{}", report.summary());
        for err in &report.errors {
            println!("  error: {err}");
        }
    }
}

/// junction/挂载点检测（FS 挂载目录带 reparse point）。
fn is_reparse_point(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn print_pipe_value(value: &serde_json::Value, json: bool) {
    if json {
        println!("{value}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_parses_all_documented_commands() {
        let cli = Cli::command();
        for args in [
            vec!["wtfs", "mount", "--repo", "C:/x", "--base", "master"],
            vec!["wtfs", "mount", "--repo", "C:/x", "--hub"],
            vec!["wtfs", "--hub", "mount", "--repo", "C:/x"],
            vec!["wtfs", "mount", "--repo", "C:/x", "--pipe", r"\\.\pipe\wtfs2"],
            vec!["wtfs", "detect", "--json"],
            vec!["wtfs", "worktree-add", "--repo", "C:/x", "--name", "wt-3", "--base", "master"],
            vec![
                "wtfs",
                "worktree-add",
                "--repo",
                "C:/x",
                "--name",
                "wt-4",
                "--base",
                "main",
                "--branch",
                "feat",
                "--create-branch",
            ],
            vec!["wtfs", "worktree-remove", "--repo", "C:/x", "--name", "wt-3"],
            vec!["wtfs", "worktree-status", "--repo", "C:/x", "--name", "wt-3"],
            vec!["wtfs", "unmount"],
            vec!["wtfs", "unmount", "--all"],
            vec!["wtfs", "unmount", "--repo", "C:/x"],
            vec!["wtfs", "status", "--json"],
            vec!["wtfs", "status", "--all", "--json"],
            vec!["wtfs", "status", "--repo", "C:/x"],
            vec!["wtfs", "template", "create", "--repo", "C:/x", "--base", "master"],
            vec!["wtfs", "template", "update", "--repo", "C:/x", "--base", "master"],
            vec!["wtfs", "gc", "--dry-run", "--max-age-days", "3", "--repo", "C:/x"],
            vec!["wtfs", "gc", "--repo", "C:/x", "--store-root", "C:/s"],
            vec!["wtfs", "gc", "--all"],
        ] {
            let _ = &cli; // 冒烟：命令定义本身可构造。
            Cli::try_parse_from(&args).unwrap_or_else(|e| panic!("parse {args:?}: {e}"));
        }
    }

    #[test]
    fn all_flag_parses_on_status_unmount_gc() {
        let cli = Cli::try_parse_from(["wtfs", "status"]).unwrap();
        assert!(matches!(cli.command, Cmd::Status { all: false }));
        let cli = Cli::try_parse_from(["wtfs", "status", "--all"]).unwrap();
        assert!(matches!(cli.command, Cmd::Status { all: true }));
        let cli = Cli::try_parse_from(["wtfs", "unmount", "--all"]).unwrap();
        assert!(matches!(cli.command, Cmd::Unmount { all: true }));
        let cli = Cli::try_parse_from(["wtfs", "gc", "--all", "--dry-run"]).unwrap();
        let Cmd::Gc { all, dry_run, .. } = cli.command else {
            panic!("expected gc");
        };
        assert!(all && dry_run);
    }

    #[test]
    fn gc_defaults_to_apply_and_dry_run_flag_works() {
        let cli = Cli::try_parse_from(["wtfs", "gc", "--repo", "C:/x"]).unwrap();
        let Cmd::Gc { dry_run, .. } = cli.command else {
            panic!("expected gc");
        };
        assert!(!dry_run, "默认 apply（spec §5.4：--dry-run 显式开关）");
        let cli = Cli::try_parse_from(["wtfs", "gc", "--repo", "C:/x", "--dry-run"]).unwrap();
        let Cmd::Gc { dry_run, .. } = cli.command else {
            panic!("expected gc");
        };
        assert!(dry_run);
    }

    #[test]
    fn hub_flag_sets_hub_flag_field() {
        let cli = Cli::try_parse_from(["wtfs", "mount", "--repo", "C:/x"]).unwrap();
        assert!(!cli.hub);
        assert!(hub_mode_requested(true));
        if std::env::var_os("WTFS_DAEMON_MODE").is_none() {
            assert!(!hub_mode_requested(false));
        }
    }

    #[test]
    fn pipe_selection_derives_per_repo_hub_only_when_requested() {
        let repo = PathBuf::from("C:/some/repo");
        // 默认：for_repo 派生的 \\.\pipe\wtfs-<repo-id>（多项目隔离的关键；
        // Kimi Code 2.5.0 补丁只传 --repo，天然隔离）。
        let cfg = build_cfg(&repo, None, None, false);
        assert_eq!(cfg.pipe_name, config::pipe_name_for_repo(&repo));
        // Hub 模式（--hub / WTFS_DAEMON_MODE=hub）→ \\.\pipe\wtfs-hub。
        let cfg = build_cfg(&repo, None, None, true);
        assert_eq!(cfg.pipe_name, config::DEFAULT_HUB_PIPE_NAME);
        // 显式 --pipe 永远最高优先。
        let cfg = build_cfg(&repo, None, Some(r"\\.\pipe\custom"), true);
        assert_eq!(cfg.pipe_name, r"\\.\pipe\custom");
        let cfg = build_cfg(&repo, Some(Path::new("C:/s")), Some(r"\\.\pipe\custom"), false);
        assert_eq!(cfg.pipe_name, r"\\.\pipe\custom");
        assert_eq!(cfg.store_root, PathBuf::from("C:/s"));
    }

    #[test]
    fn envelope_repo_rules() {
        let cfg = DaemonConfig::for_repo(Path::new("C:/r"));
        // 显式 --repo：必带信封（跨仓校验）。
        assert!(envelope_repo(true, true, &cfg).is_some());
        assert!(envelope_repo(true, false, &cfg).is_some());
        // 自动解析 + 派生管道：带信封（本仓管道，校验无害）。
        assert!(envelope_repo(false, false, &cfg).is_some());
        // 自动解析 + 显式 --pipe：不带（兼容只指定管道目标的旧脚本）。
        assert!(envelope_repo(false, true, &cfg).is_none());
    }

    #[test]
    fn worktree_name_validation_rejects_path_components() {
        for bad in ["", ".", "..", "a/b", "a\\b", "wt/../../escape"] {
            assert!(
                ensure_valid_worktree_name(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
        for good in ["wt-3", "feature-x", "wt_1"] {
            assert!(
                ensure_valid_worktree_name(good).is_ok(),
                "{good:?} must be accepted"
            );
        }
    }

    #[test]
    fn require_repo_missing_is_an_error() {
        assert!(require_repo(None).is_err());
    }

    #[test]
    fn pipe_ok_and_repo_serve_check() {
        assert!(pipe_ok(&serde_json::json!({ "ok": true })));
        assert!(!pipe_ok(&serde_json::json!({ "ok": false, "error": "x" })));
        assert!(!pipe_ok(&serde_json::json!({})));
        let value =
            serde_json::json!({ "status": { "repo_root": "C:\\Repo\\X", "mounted": true } });
        assert!(status_serves_repo(&value, Path::new("c:/repo/x")));
        assert!(!status_serves_repo(&value, Path::new("c:/repo/y")));
        assert!(!status_serves_repo(
            &serde_json::json!({ "status": {} }),
            Path::new("c:/repo/x")
        ));
        assert!(status_mounted(&value));
        assert!(!status_mounted(&serde_json::json!({ "status": { "mounted": false } })));
    }

    #[test]
    fn gitattributes_lfs_detection() {
        let dir = tempfile::tempdir().unwrap();
        let attrs = dir.path().join(".gitattributes");
        assert!(!has_unsupported_attributes(dir.path()), "缺文件必须放行");
        std::fs::write(&attrs, "*.bin filter=lfs\n").unwrap();
        assert!(has_unsupported_attributes(dir.path()));
        std::fs::write(&attrs, "# commented filter=lfs line\n*.txt text\n").unwrap();
        assert!(!has_unsupported_attributes(dir.path()), "注释必须忽略");
        std::fs::write(&attrs, "*.csv working-tree-encoding=UTF-16\n").unwrap();
        assert!(has_unsupported_attributes(dir.path()));
    }

    #[test]
    fn main_repo_root_resolves_subdirectories() {
        if wtfs_core::preflight_git(Path::new(".")).is_err() {
            return; // 无 git 的环境跳过。
        }
        let dir = tempfile::tempdir().unwrap();
        git_run(dir.path(), &["init", "-q"]).unwrap();
        let sub = dir.path().join("deep").join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        let (top_root, top_common) = main_repo_root(dir.path()).expect("repo root");
        let (sub_root, sub_common) = main_repo_root(&sub).expect("repo root for subdir");
        assert_eq!(
            config::normalize_root(&sub_root),
            config::normalize_root(&top_root),
            "子目录必须归一到同一主仓库根"
        );
        assert_eq!(
            config::normalize_root(&sub_common),
            config::normalize_root(&top_common)
        );
    }
}
