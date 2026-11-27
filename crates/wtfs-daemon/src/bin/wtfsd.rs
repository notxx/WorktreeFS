//! `wtfsd` —— WorktreeFS daemon 入口（spec §5.3/§2.2）。
//!
//! 默认（per-repo 隔离）：挂载 `<repo>/.tower/worktrees`，监听按仓库派生的
//! `\\.\pipe\wtfs-<repo-id>`；`--hub`（用户级 Multi-Repo Hub）：单管道
//! `\\.\pipe\wtfs-hub` 多路复用托管多个仓库。`Stop` 请求（`wtfs unmount`）
//! 或空闲超 `--idle-timeout-secs`（0 = 禁用）后卸载退出。以 detached 进程被
//! `wtfs mount` 拉起，也可前台运行。

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;

use wtfs_daemon::config::{
    DaemonConfig, DEFAULT_IDLE_TIMEOUT_SECS, DEFAULT_POLL_INTERVAL_MS,
    DEFAULT_TEMPLATE_MAX_AGE_DAYS,
};
use wtfs_daemon::daemon::run_foreground;
use wtfs_daemon::hub::{run_hub_foreground, HubConfig};

#[derive(Parser)]
#[command(
    name = "wtfsd",
    version,
    about = "WorktreeFS daemon —— per-repo 隔离挂载，或 --hub 单进程多仓库托管"
)]
struct Args {
    /// 主仓库根（--hub 模式下可省略）。
    #[arg(long, required_unless_present = "hub")]
    repo: Option<PathBuf>,

    /// overlay/模板存储根（默认 %LOCALAPPDATA%\wtfs\repos\<repo-id>）。
    #[arg(long)]
    store_root: Option<PathBuf>,

    /// 挂载点（默认 <repo>/.tower/worktrees）。
    #[arg(long)]
    mount_point: Option<PathBuf>,

    /// 控制管道名（不传：per-repo 派生 \\.\pipe\wtfs-<repo-id>；hub 默认
    /// \\.\pipe\wtfs-hub）。
    #[arg(long)]
    pipe: Option<String>,

    /// 以用户级 Multi-Repo Hub 模式运行（单管道托管多仓库）。
    #[arg(long)]
    hub: bool,

    /// 空闲自动停机/卸载阈值（秒；0 = 禁用）。
    #[arg(long, default_value_t = DEFAULT_IDLE_TIMEOUT_SECS)]
    idle_timeout_secs: u64,

    /// index watcher 轮询周期（毫秒）。
    #[arg(long, default_value_t = DEFAULT_POLL_INTERVAL_MS)]
    poll_ms: u64,

    /// gc 旧模板年龄阈值（天）。
    #[arg(long, default_value_t = DEFAULT_TEMPLATE_MAX_AGE_DAYS)]
    template_max_age_days: u64,

    /// 关闭 dedupe（全量 copy 兜底/对照）。
    #[arg(long)]
    no_dedupe: bool,

    /// RUST_LOG 未设置时的日志级别。
    #[arg(long, default_value = "info")]
    log_level: String,
}

fn main() {
    let args = Args::parse();
    if args.hub {
        let mut hub_cfg = HubConfig::default_user();
        if let Some(pipe) = args.pipe {
            hub_cfg.pipe_name = pipe;
        }
        hub_cfg.idle_timeout = idle_timeout(args.idle_timeout_secs);
        hub_cfg.log_level = args.log_level;
        if let Err(e) = run_hub_foreground(hub_cfg) {
            eprintln!("wtfsd: {e:#}");
            std::process::exit(1);
        }
        return;
    }

    let repo = args.repo.expect("clap guarantees --repo unless --hub");
    let mut cfg = DaemonConfig::for_repo(&repo);
    if let Some(store_root) = args.store_root {
        cfg.store_root = store_root;
    }
    if let Some(mount_point) = args.mount_point {
        cfg.mount_point = wtfs_daemon::config::to_absolute(mount_point);
    }
    // 不传 --pipe 时沿用 for_repo 派生的 \\.\pipe\wtfs-<repo-id>。
    if let Some(pipe) = args.pipe {
        cfg.pipe_name = pipe;
    }
    cfg.poll_interval = Duration::from_millis(args.poll_ms.max(50));
    cfg.template_max_age =
        Duration::from_secs(args.template_max_age_days.saturating_mul(24 * 3600));
    cfg.idle_timeout = idle_timeout(args.idle_timeout_secs);
    cfg.dedupe_enabled = !args.no_dedupe;
    cfg.log_level = args.log_level;

    if let Err(e) = run_foreground(cfg) {
        eprintln!("wtfsd: {e:#}");
        std::process::exit(1);
    }
}

/// `0` 秒 = 禁用空闲停机。
fn idle_timeout(secs: u64) -> Option<Duration> {
    if secs == 0 {
        None
    } else {
        Some(Duration::from_secs(secs))
    }
}
