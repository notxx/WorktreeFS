//! CLI 子命令入口（规格 §3.5，与 Windows `master` 参数契约 100% 对齐）。
//!
//! 全局参数：`--repo <path>`、`--store-root <path>`、`--pipe <string>`、`--hub`
//! （Windows 守护进程专属，解析后忽略，兼容透传）、`--json`。
//!
//! 子命令：
//! - [`Cmd::Detect`]：[`probe::detect`] 只读探测，退出码恒 0（`supported: false`
//!   同样成功返回），由上层决定回退原生 git；
//! - [`Cmd::WorktreeAdd`] / [`Cmd::WorktreeRemove`] / [`Cmd::WorktreeStatus`]：
//!   Kimi Code 补丁调用的四条核心契约（`--json` 输出纯 JSON，字段与 master 一致）；
//! - [`Cmd::Status`] / [`Cmd::Gc`]：`--repo` 可省略（缺省从 cwd 解析，仓库外
//!   `--json` 返回 `{"ok": true, "repos": []}`、文本模式打印 `no git repository`
//!   不报错）；`--all` 在 Linux 单机单仓语义下与单仓一致；
//! - [`Cmd::Template`]：`create|update --base <ref>` 预建/刷新 CoW 模板；
//! - [`Cmd::Mount`] / [`Cmd::Unmount`]：幂等兼容——Linux 无守护进程，`mount`
//!   带 `--base` 时预热模板，其余一律 no-op 返回成功。
//!
//! `run_from` 允许测试直接传入 argv，不经进程环境。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::error::{Result, WtfsError};
use crate::fs_ops;
use crate::gc::{GcContext, run_gc};
use crate::git;
use crate::probe;
use crate::template::TemplatePool;
use crate::types::{DEFAULT_TEMPLATE_MAX_AGE_DAYS, TemplateInfo};
use crate::worktree::{self, WorktreeAddOptions};

/// `mount --wait-secs` 的默认值（与 Windows `master` 一致）。
const MOUNT_WAIT_SECS_DEFAULT: u64 = 30;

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
    /// status/unmount/gc/mount 可省略，缺省从当前目录解析）。
    #[arg(long, global = true)]
    repo: Option<PathBuf>,

    /// store 根（默认 <git_common_dir>/wtfs/，分离 gitdir 跨盘自动回退
    /// <repo>/.tower/.wtfs/）。
    #[arg(long, global = true)]
    store_root: Option<PathBuf>,

    /// 控制管道名（Windows 守护进程专属，解析后忽略，兼容透传）。
    #[arg(long, global = true)]
    pipe: Option<String>,

    /// 面向 Hub 守护进程（Windows 守护进程专属，解析后忽略，兼容透传）。
    #[arg(long, global = true)]
    hub: bool,

    /// 原样打印协议 JSON。
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// 兼容幂等挂载（Linux 无守护进程；带 --base 时预热模板）。
    Mount {
        /// 模板基线 ref（提供且能解析到仓库时先预热模板）。
        #[arg(long)]
        base: Option<String>,
        /// 等待挂载就绪的秒数（解析后忽略，兼容透传）。
        #[arg(long, default_value_t = MOUNT_WAIT_SECS_DEFAULT)]
        wait_secs: u64,
    },
    /// 探测当前项目是否可交给 wtfs 后端（不挂载、不改文件；退出码恒 0）。
    Detect,
    /// 用 CoW 后端创建一个 worktree（供 Kimi Code backend 调用）。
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
    /// 注销并删除一个 CoW worktree。
    WorktreeRemove {
        #[arg(long)]
        name: String,
    },
    /// 查询 worktree 是否已注册（Kimi Code worktree 校验用）。
    WorktreeStatus {
        #[arg(long)]
        name: String,
    },
    /// 兼容幂等卸载（Linux 无守护进程，恒成功）。
    Unmount {
        /// 卸载全部（解析后忽略，兼容透传）。
        #[arg(long)]
        all: bool,
    },
    /// 报告当前仓 CoW 支持状态、store_root、模板与活跃 wt-* worktree。
    Status {
        /// Linux 单机单仓：仓内与单仓一致，仓外返回空集合。
        #[arg(long)]
        all: bool,
    },
    /// 模板管理。
    Template {
        #[command(subcommand)]
        command: TemplateCmd,
    },
    /// 清理 dead 目录 / 过期模板 / 构建残留（locks/gc.lock 排他）。
    Gc {
        /// 只打印计划，不删除。
        #[arg(long)]
        dry_run: bool,
        /// 旧模板年龄阈值（天）。
        #[arg(long, default_value_t = DEFAULT_TEMPLATE_MAX_AGE_DAYS)]
        max_age_days: u64,
        /// Linux 单机单仓：仓内与单仓一致，仓外返回空集合。
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum TemplateCmd {
    /// 创建模板（已存在则幂等复用）。
    Create {
        /// 模板基线 ref（branch/tag/sha）。
        #[arg(long)]
        base: String,
    },
    /// 更新模板到 base 最新 commit。
    Update {
        /// 模板基线 ref（branch/tag/sha）。
        #[arg(long)]
        base: String,
    },
}

/// CLI 入口：解析进程 argv 并执行（main.rs 薄壳调用）。
pub fn run() -> Result<()> {
    run_from(std::env::args_os())
}

/// 以显式 argv 执行（测试入口）：`--help`/`--version` 输出到 stdout 后以
/// 退出码 0 成功返回（与 Windows `master` `Cli::parse()` 行为一致）；其余
/// 参数错误返回 [`WtfsError::Other`]（退出码 1）。
pub fn run_from<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    match Cli::try_parse_from(args) {
        Ok(cli) => dispatch(&cli),
        Err(err)
            if matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            err.print()
                .map_err(|err| WtfsError::Other(format!("输出帮助信息失败: {err}")))?;
            Ok(())
        }
        Err(err) => Err(WtfsError::Other(err.to_string())),
    }
}

fn dispatch(cli: &Cli) -> Result<()> {
    match &cli.command {
        Cmd::Detect => cmd_detect(cli),
        Cmd::WorktreeAdd {
            name,
            base,
            branch,
            create_branch,
        } => cmd_worktree_add(cli, name, base, branch.as_deref(), *create_branch),
        Cmd::WorktreeRemove { name } => cmd_worktree_remove(cli, name),
        Cmd::WorktreeStatus { name } => cmd_worktree_status(cli, name),
        Cmd::Unmount { .. } => cmd_unmount(cli),
        Cmd::Status { all } => cmd_status(cli, *all),
        Cmd::Template { command } => {
            let (base, updating) = match command {
                TemplateCmd::Create { base } => (base, false),
                TemplateCmd::Update { base } => (base, true),
            };
            cmd_template(cli, base, updating)
        }
        Cmd::Gc {
            dry_run,
            max_age_days,
            all,
        } => cmd_gc(cli, *dry_run, *max_age_days, *all),
        Cmd::Mount { base, .. } => cmd_mount(cli, base.as_deref()),
    }
}

// ---- 仓库根与 store 解析 ----

/// `--repo` 必填命令的仓库根解析：绝对化 + 归一到主仓库根（子目录 /
/// linked worktree 一律映射到主仓库根，对齐 Windows `master` `require_repo`）。
fn require_repo(repo: Option<&Path>) -> Result<git::RepoLayout> {
    let repo = repo.ok_or_else(|| WtfsError::Other("--repo <path> is required".into()))?;
    let repo = fs_ops::to_absolute(repo);
    if !repo.is_dir() {
        return Err(WtfsError::Other(format!(
            "repo root not found: {}",
            repo.display()
        )));
    }
    git::main_repo_root(&repo)
}

/// status/unmount/gc/mount 的仓库根：显式 `--repo` 优先（无效即报错）；
/// 缺省时从当前目录向上解析所在 Git 主仓库根（仓库外返回 `None`）。
fn resolve_repo(repo: Option<&Path>) -> Result<Option<git::RepoLayout>> {
    match repo {
        Some(explicit) => Ok(Some(require_repo(Some(explicit))?)),
        None => match std::env::current_dir() {
            Ok(cwd) => Ok(git::main_repo_root(&cwd).ok()),
            Err(err) => Err(WtfsError::Other(format!("current dir unavailable: {err}"))),
        },
    }
}

/// 沿路径向上找最近存在祖先目录的 `device_id`（显式 store_root 可能尚不存在）。
fn nearest_existing_device(path: &Path) -> std::io::Result<u64> {
    let mut current = Some(path);
    while let Some(dir) = current {
        match fs_ops::device_id(dir) {
            Ok(dev) => return Ok(dev),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        current = dir.parent();
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "路径无已存在的祖先目录",
    ))
}

/// 解析并校验同盘 `store_root`（规格 §3.4）：默认路径由
/// [`probe::resolve_store_root`] 保证与 `worktrees` 挂载点同盘；显式值在此
/// 逐设备校验，不同盘/不可 stat 一律报错，绝不静默放行。
fn resolve_validated_store_root(
    layout: &git::RepoLayout,
    explicit: Option<&Path>,
) -> Result<PathBuf> {
    let store_root =
        probe::resolve_store_root(&layout.main_root, &layout.git_common_dir, explicit)?;
    let tower = layout.main_root.join(".tower");
    let anchor = if tower.exists() {
        tower
    } else {
        layout.main_root.clone()
    };
    match (
        nearest_existing_device(&store_root),
        fs_ops::device_id(&anchor),
    ) {
        (Ok(store_dev), Ok(anchor_dev)) if store_dev == anchor_dev => Ok(store_root),
        (Ok(_), Ok(_)) => Err(WtfsError::Other(format!(
            "store_root 与 worktrees 挂载点不同盘（FICLONE 需同分区）: {}",
            store_root.display()
        ))),
        (Err(err), _) | (_, Err(err)) => Err(WtfsError::Other(format!(
            "store_root 可用性校验失败（{}）: {err}",
            store_root.display()
        ))),
    }
}

// ---- 子命令实现 ----

/// `wtfs detect`：退出码恒 0（即使 `supported: false`，由上层决定回退）。
fn cmd_detect(cli: &Cli) -> Result<()> {
    let report = probe::detect(cli.repo.as_deref(), cli.store_root.as_deref());
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|err| WtfsError::Other(format!("序列化 DetectReport 失败: {err}")))?
        );
    } else {
        let backend = if report.supported { "wtfs" } else { "git" };
        println!("supported: {backend}");
        if let Some(reason) = &report.reason {
            println!("reason: {reason}");
        }
        if let Some(root) = &report.repo_root {
            println!("repo_root: {}", root.display());
        }
        if let Some(store) = &report.store_root {
            println!("store_root: {}", store.display());
        }
        if let Some(fs_type) = &report.fs_type {
            println!("fs_type: {fs_type}");
        }
    }
    Ok(())
}

/// `wtfs worktree-add`：CoW 后端的创建入口。
///
/// `--json` 时 stdout 仅输出一段纯 JSON（对齐 Windows `master` 契约：`ok`/
/// `name`/`path`/`commit`/`branch`/`state`/`template_reused`/`warmed_dirs`/
/// `warmup`）。
fn cmd_worktree_add(
    cli: &Cli,
    name: &str,
    base: &str,
    branch: Option<&str>,
    create_branch: bool,
) -> Result<()> {
    let layout = require_repo(cli.repo.as_deref())?;
    let store_root = resolve_validated_store_root(&layout, cli.store_root.as_deref())?;
    let options = WorktreeAddOptions {
        repo_root: &layout.main_root,
        git_common_dir: &layout.git_common_dir,
        store_root: &store_root,
        name,
        base,
        branch,
        create_branch,
    };
    let result = worktree::worktree_add(&options)?;
    if cli.json {
        let mut value = serde_json::to_value(&result)
            .map_err(|err| WtfsError::Other(format!("序列化 WorktreeAddResult 失败: {err}")))?;
        value["ok"] = serde_json::Value::Bool(true);
        value["state"] = serde_json::Value::String("ready".into());
        println!(
            "{}",
            serde_json::to_string_pretty(&value)
                .map_err(|err| WtfsError::Other(format!("序列化 worktree-add 输出失败: {err}")))?
        );
    } else {
        println!(
            "worktree {} ready at {}",
            result.name,
            result.path.display()
        );
    }
    Ok(())
}

/// `wtfs worktree-remove`：删除失败绝不虚报成功（残留即非零退出）。
fn cmd_worktree_remove(cli: &Cli, name: &str) -> Result<()> {
    let layout = require_repo(cli.repo.as_deref())?;
    let path = worktree::worktree_remove(&layout.main_root, name)?;
    if cli.json {
        println!(
            "{}",
            serde_json::json!({
                "ok": true,
                "name": name,
                "path": path.display().to_string(),
            })
        );
    } else {
        println!("worktree {name} removed");
    }
    Ok(())
}

/// `wtfs worktree-status`：查询 worktree 是否已注册（source 恒 "cow"）。
fn cmd_worktree_status(cli: &Cli, name: &str) -> Result<()> {
    let layout = require_repo(cli.repo.as_deref())?;
    let result = worktree::worktree_status(&layout.main_root, &layout.git_common_dir, name)?;
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&result)
                .map_err(|err| WtfsError::Other(format!("序列化 status 结果失败: {err}")))?
        );
    } else {
        println!(
            "worktree {name}: registered={} ({})",
            result.registered, result.source
        );
    }
    Ok(())
}

/// `wtfs status` 输出的活跃 worktree 条目。
#[derive(Debug, Serialize)]
struct StatusWorktree {
    name: String,
    path: PathBuf,
    branch: Option<String>,
    head: Option<String>,
}

/// `wtfs status` 单仓报告（对齐规格 §3.5：CoW 支持状态 + store_root + 模板
/// 列表 + 活跃 wt-* worktree）。
#[derive(Serialize)]
struct StatusReport {
    ok: bool,
    repo_root: PathBuf,
    git_common_dir: PathBuf,
    store_root: PathBuf,
    supported: bool,
    reason: Option<String>,
    templates: Vec<TemplateInfo>,
    worktrees: Vec<StatusWorktree>,
}

/// 挂载点下当前注册的 `wt-*` 一级 worktree 列表（按名称排序）。
fn active_worktrees(layout: &git::RepoLayout) -> Result<Vec<StatusWorktree>> {
    let mount = layout.main_root.join(".tower").join("worktrees");
    let mut out = Vec::new();
    for entry in git::list_worktrees(&layout.main_root)? {
        // 主仓路径含符号链接时，git 登记路径与 mount 拼接路径可能文本不同：
        // 先按原文匹配，失败后 canonicalize 双方兜底再匹配（与
        // gc.rs::is_registered 同语义），避免漏报活跃 wt-* worktree。
        // canon 绑定须活过匹配结果的使用（借用外提至循环体作用域）。
        let canon_mount;
        let canon_path;
        let relative = if let Ok(relative) = entry.path.strip_prefix(&mount) {
            Some(relative)
        } else {
            canon_mount = mount.canonicalize().ok();
            canon_path = entry.path.canonicalize().ok();
            let (Some(canon_mount), Some(canon_path)) = (&canon_mount, &canon_path) else {
                continue;
            };
            canon_path.strip_prefix(canon_mount).ok()
        };
        let Some(relative) = relative else {
            continue;
        };
        if relative.as_os_str().is_empty() || relative.components().count() != 1 {
            continue;
        }
        let name = relative.to_string_lossy();
        if !name.starts_with("wt-") {
            continue;
        }
        out.push(StatusWorktree {
            name: name.into_owned(),
            path: entry.path.clone(),
            branch: entry.branch.clone(),
            head: entry.head.clone(),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// `wtfs status [--all]`：Linux 单机单仓——`--all` 在仓内与单仓一致。仓外
/// （含 cwd 不可解析）不报错：`--json` 返回 `{"ok": true, "repos": []}`，
/// 文本模式打印 `no git repository`。
fn cmd_status(cli: &Cli, _all: bool) -> Result<()> {
    let Some(layout) = resolve_repo(cli.repo.as_deref())? else {
        if cli.json {
            println!("{}", serde_json::json!({ "ok": true, "repos": [] }));
        } else {
            println!("no git repository");
        }
        return Ok(());
    };
    let detect = probe::detect(Some(&layout.main_root), cli.store_root.as_deref());
    // 只做路径解析、不做同盘校验（与 Windows `master` 契约一致）：显式跨盘
    // `--store-root` 不报错退出，而是如实展示 detect 的 supported/reason。
    let store_root = probe::resolve_store_root(
        &layout.main_root,
        &layout.git_common_dir,
        cli.store_root.as_deref(),
    )?;
    // store 不可达（跨盘/无权限）时模板列表置空，不阻断状态展示。
    let templates = TemplatePool::new(&layout.main_root, &layout.git_common_dir, &store_root)
        .list_templates()
        .unwrap_or_default();
    let report = StatusReport {
        ok: true,
        repo_root: layout.main_root.clone(),
        git_common_dir: layout.git_common_dir.clone(),
        store_root: store_root.clone(),
        supported: detect.supported,
        reason: detect.reason,
        templates,
        worktrees: active_worktrees(&layout)?,
    };
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|err| WtfsError::Other(format!("序列化 status 报告失败: {err}")))?
        );
    } else {
        let backend = if report.supported { "wtfs" } else { "git" };
        println!("supported: {backend}");
        if let Some(reason) = &report.reason {
            println!("reason: {reason}");
        }
        println!("repo_root: {}", report.repo_root.display());
        println!("store_root: {}", report.store_root.display());
        println!("templates: {}", report.templates.len());
        for template in &report.templates {
            println!(
                "  {} ready={} entries={:?} created_at={:?}",
                template.commit, template.ready, template.entry_count, template.created_at_s
            );
        }
        println!("worktrees: {}", report.worktrees.len());
        for worktree in &report.worktrees {
            println!(
                "  {}\t{}\t{}",
                worktree.name,
                worktree.branch.as_deref().unwrap_or("(detached)"),
                worktree.path.display()
            );
        }
    }
    Ok(())
}

/// `wtfs gc [--dry-run] [--max-age-days 7] [--all]`：`--all` 与 `--store-root`
/// 同时传入保持与 Windows `master` 一致报错。仓外不报错：`--json` 返回
/// `{"ok": true, "repos": []}`，文本模式打印 `no git repository`。
fn cmd_gc(cli: &Cli, dry_run: bool, max_age_days: u64, all: bool) -> Result<()> {
    if all && cli.store_root.is_some() {
        return Err(WtfsError::Other(
            "--all scans the default per-repo layout; --store-root only applies to single-repo gc"
                .into(),
        ));
    }
    let Some(layout) = resolve_repo(cli.repo.as_deref())? else {
        if cli.json {
            println!("{}", serde_json::json!({ "ok": true, "repos": [] }));
        } else {
            println!("no git repository");
        }
        return Ok(());
    };
    let store_root = resolve_validated_store_root(&layout, cli.store_root.as_deref())?;
    let mount_point = layout.main_root.join(".tower").join("worktrees");
    let ctx = GcContext {
        repo_root: &layout.main_root,
        git_common_dir: &layout.git_common_dir,
        store_root: &store_root,
        mount_point: &mount_point,
        max_age: Duration::from_secs(max_age_days * 24 * 3600),
    };
    let (plan, report) = run_gc(&ctx, dry_run)?;
    if cli.json {
        let paths = |list: &[PathBuf]| -> Vec<String> {
            list.iter().map(|path| path.display().to_string()).collect()
        };
        let value = serde_json::json!({
            "ok": true,
            "dry_run": dry_run,
            "plan": {
                "dead_worktrees": paths(&plan.dead_worktrees),
                "stale_templates": paths(&plan.stale_templates),
                "stale_tmp_dirs": paths(&plan.stale_tmp_dirs),
            },
            "report": serde_json::to_value(&report)
                .map_err(|err| WtfsError::Other(format!("序列化 GcReport 失败: {err}")))?,
        });
        println!("{value}");
    } else {
        println!(
            "gc dry_run={dry_run} dead_worktrees={} stale_templates={} stale_tmp_dirs={} kept_templates={}",
            plan.dead_worktrees.len(),
            plan.stale_templates.len(),
            plan.stale_tmp_dirs.len(),
            report.kept_templates
        );
        for error in &report.errors {
            println!("error: {error}");
        }
    }
    Ok(())
}

/// `wtfs template create|update --base <ref>`：显式预建或刷新 CoW 模板。
fn cmd_template(cli: &Cli, base: &str, updating: bool) -> Result<()> {
    let layout = require_repo(cli.repo.as_deref())?;
    let store_root = resolve_validated_store_root(&layout, cli.store_root.as_deref())?;
    let commit = git::resolve_commit(&layout.main_root, base)?;
    let pool = TemplatePool::new(&layout.main_root, &layout.git_common_dir, &store_root);
    let ready = pool.ensure_template(&commit)?;
    let action = if updating { "updated" } else { "created" };
    if cli.json {
        let value = serde_json::json!({
            "ok": true,
            "action": action,
            "base": base,
            "commit": commit,
            "template_dir": ready.template_dir.display().to_string(),
            "entry_count": ready.entry_count,
            "reused": ready.reused,
            "created_from": ready.created_from,
        });
        println!("{value}");
    } else {
        println!(
            "template {action} {commit} @ {}",
            ready.template_dir.display()
        );
    }
    Ok(())
}

/// `wtfs mount [--base <ref>] [--wait-secs 30]`：幂等兼容——带 `--base` 且能
/// 解析到仓库时预热模板，其余 no-op 返回成功（Linux 无守护进程）。
fn cmd_mount(cli: &Cli, base: Option<&str>) -> Result<()> {
    let layout = resolve_repo(cli.repo.as_deref())?;
    if let (Some(base), Some(layout)) = (base, &layout) {
        let store_root = resolve_validated_store_root(layout, cli.store_root.as_deref())?;
        let commit = git::resolve_commit(&layout.main_root, base)?;
        TemplatePool::new(&layout.main_root, &layout.git_common_dir, &store_root)
            .ensure_template(&commit)?;
    }
    if cli.json {
        println!(
            "{}",
            serde_json::json!({
                "ok": true,
                "mounted": true,
                "mode": "cow",
            })
        );
    } else {
        println!("mounted (mode=cow, idempotent no-op)");
    }
    Ok(())
}

/// `wtfs unmount [--all]`：幂等 no-op 返回成功（Linux 无守护进程）。
fn cmd_unmount(cli: &Cli) -> Result<()> {
    if cli.json {
        println!(
            "{}",
            serde_json::json!({
                "ok": true,
                "unmounted": true,
                "mode": "cow",
            })
        );
    } else {
        println!("unmounted (mode=cow, idempotent no-op)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 主仓路径经符号链接访问时（如 `/tmp/link -> /real/repo`），git 登记的
    /// worktree 路径是真实路径，与 `<symlink_main_root>/.tower/worktrees` 文本
    /// 不同——必须靠 canonicalize 兜底匹配，否则活跃 wt-* worktree 被漏报。
    #[test]
    fn active_worktrees_matches_through_symlinked_main_root() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-repo");
        std::fs::create_dir_all(&real).unwrap();
        git::git_run(
            &["init", "-q", "-b", "main", real.to_str().unwrap()],
            None,
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        git::git_run(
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
            Some(&real),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        // 以真实路径注册 worktree（git 登记路径 = 真实路径）。
        let mount = real.join(".tower").join("worktrees");
        std::fs::create_dir_all(&mount).unwrap();
        let wt = mount.join("wt-s");
        git::git_run(
            &["worktree", "add", "--detach", wt.to_str().unwrap(), "HEAD"],
            Some(&real),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();

        // 经符号链接访问同一仓库：布局与挂载点全部走 symlink 路径。
        let link = dir.path().join("link-to-repo");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let layout = git::RepoLayout {
            main_root: link.clone(),
            git_common_dir: link.join(".git"),
        };
        let list = active_worktrees(&layout).unwrap();
        assert_eq!(list.len(), 1, "符号链接主仓根不得漏报 wt-s: {list:?}");
        assert_eq!(list[0].name, "wt-s");
        assert_eq!(list[0].branch, None, "detached worktree 无分支");
        assert!(list[0].head.is_some());
        // 主 worktree（仓库根本身）不在挂载点下，不得混入。
        // 上报路径仍为 git 登记的原始路径（临时目录可能经符号链接，按真实路径比对）。
        assert_eq!(
            std::fs::canonicalize(&list[0].path).unwrap(),
            std::fs::canonicalize(&wt).unwrap()
        );
    }
}
