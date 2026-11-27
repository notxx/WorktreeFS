//! 运行态登记（spec §2.1 `run/`）：活跃 daemon 的发现与探活。
//!
//! 每个运行中的 daemon（per-repo 或 hub 托管）在 `run/<repo-id>.json` 登记
//! `repo_root / mount_point / pipe_name / pid / mode`；`wtfs status` 无
//! `--repo` 时扫描该目录逐个探活汇总。登记经临时文件原子写；daemon 退出
//! 时删除，崩溃残留由 [`list_live_daemons`] 的探活顺手清理（管道不可达且
//! 挂载点不再是重解析点即视为已死）。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::normalize_root;
use crate::daemon::StatusReport;
use crate::pipe::{self, PipeRequest};

/// 单个登记的探活超时（多项目全局汇总时逐个探测，取短避免拖慢整体）。
const PROBE_TIMEOUT: Duration = Duration::from_millis(400);

/// 活跃 daemon 的运行态登记。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub repo_id: String,
    pub repo_root: String,
    pub mount_point: String,
    pub store_root: String,
    pub pipe_name: String,
    pub pid: u32,
    pub started_unix_ms: u64,
    /// `"daemon"`（per-repo 隔离）或 `"hub"`（用户级 Multi-Repo Hub 托管）。
    pub mode: String,
}

/// 探活结果：`status` 仅在管道可达、响应 ok 且仓库归属一致时携带。
#[derive(Debug, Clone)]
pub struct LiveDaemonInfo {
    pub record: RunRecord,
    pub status: Option<StatusReport>,
}

/// 默认运行态登记目录（`%LOCALAPPDATA%\wtfs\run`）。
pub fn default_run_dir() -> Option<PathBuf> {
    crate::config::wtfs_root_dir().map(|root| root.join("run"))
}

/// 当前 Unix 毫秒时间戳（时钟异常回退 0）。
pub fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 原子写 `<run_dir>/<repo_id>.json`（临时文件 + rename）。
pub fn write_run_record(run_dir: &Path, record: &RunRecord) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(run_dir)?;
    let path = run_dir.join(format!("{}.json", record.repo_id));
    let tmp = run_dir.join(format!("{}.json.tmp-{}", record.repo_id, std::process::id()));
    let bytes = serde_json::to_vec_pretty(record)?;
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// 删除登记（daemon 正常退出路径；缺失时静默）。
pub fn remove_run_record(run_dir: &Path, repo_id: &str) {
    let _ = std::fs::remove_file(run_dir.join(format!("{repo_id}.json")));
}

/// 扫描登记目录并逐个探活（400ms 超时向登记的管道发 `Status`）。
///
/// * 响应 ok 且 `repo_root` 归属一致 → 附带 [`StatusReport`]；
/// * 管道不可达且挂载点已不是重解析点 → 视为过期残留：删除 json 且不返回；
/// * 其余（可达但归属不符 / 仍在挂载中的疑似残留）→ 保留登记，status 为空。
pub fn list_live_daemons(run_dir: &Path) -> Vec<LiveDaemonInfo> {
    let Ok(entries) = std::fs::read_dir(run_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<RunRecord>(&text) else {
            // 无法解析的过期文件顺手清理。
            let _ = std::fs::remove_file(&path);
            continue;
        };
        match pipe::call_for_repo(
            &record.pipe_name,
            Some(Path::new(&record.repo_root)),
            &PipeRequest::Status,
            PROBE_TIMEOUT,
        ) {
            Ok(value) => {
                let status = serde_json::from_value::<StatusReport>(
                    value
                        .get("status")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                )
                .ok()
                .filter(|report| same_repo(report, &record));
                out.push(LiveDaemonInfo { record, status });
            }
            Err(_) => {
                if is_reparse_point(Path::new(&record.mount_point)) {
                    // 挂载点仍在（daemon 忙碌/短暂失联）：保留登记。
                    out.push(LiveDaemonInfo { record, status: None });
                } else {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    out
}

/// 登记与探活响应指向同一仓库（规范化路径一致）。
fn same_repo(report: &StatusReport, record: &RunRecord) -> bool {
    normalize_root(Path::new(&report.repo_root)) == normalize_root(Path::new(&record.repo_root))
}

/// 挂载点是否仍为重解析点（WinFSP 目录挂载在 std 眼里是 symlink 类 reparse）。
fn is_reparse_point(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(repo_root: &Path, repo_id: &str) -> RunRecord {
        RunRecord {
            repo_id: repo_id.to_string(),
            repo_root: repo_root.to_string_lossy().into_owned(),
            mount_point: repo_root.join(".tower").join("worktrees").to_string_lossy().into_owned(),
            store_root: repo_root.join("store").to_string_lossy().into_owned(),
            pipe_name: r"\\.\pipe\wtfs-run-state-test".to_string(),
            pid: std::process::id(),
            started_unix_ms: unix_ms_now(),
            mode: "daemon".to_string(),
        }
    }

    #[test]
    fn write_and_remove_run_record_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let rec = record(&repo, "abcdef0123456789");
        let path = write_run_record(dir.path(), &rec).unwrap();
        assert_eq!(path, dir.path().join("abcdef0123456789.json"));
        let parsed: RunRecord = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.repo_id, rec.repo_id);
        assert_eq!(parsed.mode, "daemon");
        remove_run_record(dir.path(), "abcdef0123456789");
        assert!(!path.exists());
    }

    #[test]
    fn dead_record_with_plain_mount_point_is_cleaned() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        // 不可达管道 + 非重解析点的挂载点：探活后过期 json 应被清理。
        let rec = record(&repo, "deadbeefdeadbeef");
        let path = write_run_record(dir.path(), &rec).unwrap();
        let live = list_live_daemons(dir.path());
        assert!(live.is_empty(), "unreachable daemon must not be listed");
        assert!(!path.exists(), "stale record must be removed");
    }
}
