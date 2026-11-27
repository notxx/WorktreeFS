//! wtfsd 日志（spec §8.1：`%LOCALAPPDATA%\wtfs\logs\wtfsd-<repo-id>.log`）。
//!
//! daemon 以 detached 进程运行，stdout 无人消费，因此写追加式日志文件；
//! 级别取 `RUST_LOG`，未设置时用传入级别。文件超过 [`ROTATE_THRESHOLD`]
//! 时在下次启动前轮转重命名为 `.1`，避免单文件无限增长。Hub 模式经
//! [`init_file`] 写 `wtfsd-hub.log`。

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_subscriber::EnvFilter;

use crate::config::DaemonConfig;

/// 启动轮转阈值：超过 10 MiB 的日志重命名为 `.1`。
const ROTATE_THRESHOLD: u64 = 10 * 1024 * 1024;

/// 初始化全局 tracing（daemon 模式：`wtfsd-<repo-id>.log`）；失败只向
/// stderr 报告，不阻断 daemon 启动。
pub fn init(cfg: &DaemonConfig) {
    if let Err(e) = init_file(&cfg.log_file_path(), &cfg.log_level) {
        eprintln!("wtfsd: logging init failed: {e:#}");
    }
}

/// 按显式路径初始化全局 tracing（Hub 模式传 `wtfsd-hub.log`）。tracing 已
/// 初始化（同进程多 daemon、测试并行）按 `Err` 返回，调用方自行忽略。
pub fn init_file(log_path: &Path, log_level: &str) -> anyhow::Result<()> {
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    rotate_if_oversized(log_path)?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(log_level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .try_init()
        .map_err(|e| anyhow::anyhow!("tracing init: {e}"))?;
    Ok(())
}

/// 超阈值日志轮转：`<name>.log` → `<name>.log.1`（旧 `.1` 直接覆盖删除）。
fn rotate_if_oversized(log_path: &Path) -> std::io::Result<()> {
    let oversized = std::fs::metadata(log_path)
        .map(|meta| meta.len() > ROTATE_THRESHOLD)
        .unwrap_or(false);
    if !oversized {
        return Ok(());
    }
    let rotated = rotated_path(log_path);
    let _ = std::fs::remove_file(&rotated);
    std::fs::rename(log_path, &rotated)?;
    Ok(())
}

fn rotated_path(log_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.1", log_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_moves_oversized_log_asides() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("wtfsd-test.log");
        std::fs::write(&log_path, vec![b'x'; (ROTATE_THRESHOLD + 1) as usize]).unwrap();
        rotate_if_oversized(&log_path).unwrap();
        assert!(!log_path.exists(), "oversized log must be renamed away");
        let rotated = rotated_path(&log_path);
        assert_eq!(std::fs::metadata(&rotated).unwrap().len(), ROTATE_THRESHOLD + 1);
    }

    #[test]
    fn rotate_keeps_small_log_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("wtfsd-small.log");
        std::fs::write(&log_path, b"tiny").unwrap();
        rotate_if_oversized(&log_path).unwrap();
        assert!(log_path.exists());
        assert!(!rotated_path(&log_path).exists());
    }
}
