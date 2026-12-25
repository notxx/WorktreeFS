//! 跨模块共享类型与 store 布局常量。
//!
//! 同分区存储布局（规格 §2.1）：
//!
//! ```text
//! <store_root>/                      # 默认 <repo>/.git/wtfs/，分离 .git 时兜底 <repo>/.tower/.wtfs/
//! ├─ locks/
//! │  ├─ template-<commit>.lock       # 单 commit 模板构建排他锁（flock）
//! │  └─ gc.lock                      # GC 排他锁（flock）
//! ├─ probe/                          # detect 阶段 FICLONE 实测探针目录
//! └─ templates/
//!    ├─ latest                       # 最近一次成功构建的 commit sha（供增量建新模板）
//!    └─ <commit_sha>/
//!       ├─ tree/                     # 干净检出树（文件锚定固定历史 mtime）
//!       ├─ manifest.bin              # 预解析的 ls-tree 清单（path, mode, sha1）
//!       └─ READY                     # 原子就绪标记
//! ```

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

// ==== store 布局常量 ====

/// store 根下的模板池目录名。
pub const TEMPLATES_DIR: &str = "templates";

/// store 根下的 flock 锁目录名。
pub const LOCKS_DIR: &str = "locks";

/// store 根下的 FICLONE 实测探针目录名。
pub const PROBE_DIR: &str = "probe";

/// store 根下的沙箱隔离区目录名（`sandbox/<name>/`）。
pub const SANDBOX_DIR: &str = "sandbox";

/// 模板池内记录最近一次成功构建 commit 的文本文件名。
pub const LATEST_FILE: &str = "latest";

/// 模板就绪原子标记文件名。
pub const READY_FILE: &str = "READY";

/// 预解析 `git ls-tree -r -z` 清单文件名。
pub const MANIFEST_FILE: &str = "manifest.bin";

/// 模板内干净检出树目录名。
pub const TREE_DIR: &str = "tree";

/// `gc --max-age-days` 的默认值。
pub const DEFAULT_TEMPLATE_MAX_AGE_DAYS: u64 = 7;

// ==== Git index（DIRC）模式位 ====

/// 常规文件的 index mode。
pub const MODE_REGULAR: u32 = 0o100644;

/// 可执行文件的 index mode。
pub const MODE_EXECUTABLE: u32 = 0o100755;

/// 符号链接的 index mode。
pub const MODE_SYMLINK: u32 = 0o120000;

/// submodule gitlink 的 index mode。
pub const MODE_GITLINK: u32 = 0o160000;

/// `templates/<commit>/manifest.bin` 的单条记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestEntry {
    /// 相对仓库根的字节路径（按 Git index 字节序 = 路径字典序排列）。
    pub path: Vec<u8>,
    /// Git index mode（[`MODE_REGULAR`] 等常量之一）。
    pub mode: u32,
    /// blob / commit 对象 SHA-1（首版 object-format 恒为 sha1）。
    pub sha1: [u8; 20],
}

/// Git DIRC v2 index 条目所需的 stat 元数据。
///
/// 各字段按 Git DIRC v2 要求取低 32 位；`mode` 保留原始 `st_mode`（含文件类型位，
/// 与 index mode 同构，如 `0o100644`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct StatMeta {
    pub ctime_s: u32,
    pub ctime_ns: u32,
    pub mtime_s: u32,
    pub mtime_ns: u32,
    pub dev: u32,
    pub ino: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
}

/// `wtfs detect` 的输出契约（字段与 Windows `master` 对齐，规格 §3.2）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DetectReport {
    pub supported: bool,
    /// 不支持时的原因码（如 `"tower-workspace-missing"`、`"cow-not-supported"`、
    /// `"cross-device-store"`、`"sha256-not-supported"`）。
    pub reason: Option<String>,
    pub repo_root: Option<PathBuf>,
    pub repo_id: Option<String>,
    /// Windows 守护进程契约兼容字段，Linux 恒为 null。
    pub pipe_name: Option<String>,
    pub git_common_dir: Option<PathBuf>,
    pub tower_dir: Option<PathBuf>,
    pub store_root: Option<PathBuf>,
    pub mount_point: Option<PathBuf>,
    pub fs_type: Option<String>,
    pub version: String,
}

/// `wtfs status` 报告的已缓存模板条目。
#[derive(Clone, Debug, Serialize)]
pub struct TemplateInfo {
    /// 完整 40 位 commit sha。
    pub commit: String,
    /// 模板目录路径。
    pub path: PathBuf,
    /// 目录存在且 `READY` 校验通过。
    pub ready: bool,
    /// 最近命中/构建时间（秒级 Unix 时间戳，取 `READY` mtime）。
    pub created_at_s: Option<i64>,
    /// manifest 条目数（≈ 跟踪文件数）。
    pub entry_count: Option<u64>,
}

/// 构建产物 CoW 预热统计（best-effort，不阻断 worktree-add 主流程）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WarmupStats {
    pub dirs_scanned: u64,
    pub files_cloned: u64,
    /// 因锁文件/瞬时消失等原因主动跳过的文件数。
    pub files_skipped: u64,
    pub files_failed: u64,
    pub cloned_bytes: u64,
}

/// `wtfs gc` 的清理计划（`--dry-run` 输出）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcPlan {
    /// `.tower/worktrees/wt-*` 下无 `.git` 或未注册的 dead 目录（绝不碰非 `wt-` 前缀）。
    pub dead_worktrees: Vec<PathBuf>,
    /// 超期且无活跃 worktree `HEAD` 引用的模板目录（保留 `templates/latest` 热基线）。
    pub stale_templates: Vec<PathBuf>,
    /// `templates/.tmp-*` 构建残留。
    pub stale_tmp_dirs: Vec<PathBuf>,
    /// `sandbox/<name>` 未在活跃执行中的遗留隔离目录。
    pub stale_sandbox_dirs: Vec<PathBuf>,
}

impl GcPlan {
    /// 计划为空（GC 无事可做）时返回 `true`。
    pub fn is_empty(&self) -> bool {
        self.dead_worktrees.is_empty()
            && self.stale_templates.is_empty()
            && self.stale_tmp_dirs.is_empty()
            && self.stale_sandbox_dirs.is_empty()
    }
}

/// `wtfs gc` 的执行报告。
#[derive(Clone, Debug, Default, Serialize)]
pub struct GcReport {
    pub dry_run: bool,
    pub removed_worktrees: u64,
    pub removed_templates: u64,
    pub removed_tmp_dirs: u64,
    pub removed_sandbox_dirs: u64,
    pub kept_templates: u64,
    pub errors: Vec<String>,
}

/// `wtfs worktree-add` 的结果。
#[derive(Clone, Debug, Serialize)]
pub struct WorktreeAddResult {
    pub name: String,
    pub path: PathBuf,
    /// 检出的分支名；`None` = detached HEAD。
    pub branch: Option<String>,
    /// 实际解析出的完整 commit sha。
    pub commit: String,
    /// 模板是否命中既有缓存（`false` = 本次新建模板）。
    pub template_reused: bool,
    /// 完成产物预热的目录（相对 worktree 根）。
    pub warmed_dirs: Vec<String>,
    pub warmup: WarmupStats,
}

/// `wtfs worktree-status` 的结果（与 Windows `master` 契约对齐）。
#[derive(Clone, Debug, Serialize)]
pub struct WorktreeStatusResult {
    pub ok: bool,
    pub name: String,
    /// `<wt>/.git` 是否指向 `<git_common_dir>/worktrees/` 下的有效管理目录。
    pub registered: bool,
    /// 来源标识，Linux 恒为 `"cow"`。
    pub source: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_constants_match_spec() {
        assert_eq!(TEMPLATES_DIR, "templates");
        assert_eq!(LOCKS_DIR, "locks");
        assert_eq!(PROBE_DIR, "probe");
        assert_eq!(LATEST_FILE, "latest");
        assert_eq!(READY_FILE, "READY");
        assert_eq!(MANIFEST_FILE, "manifest.bin");
        assert_eq!(TREE_DIR, "tree");
        assert_eq!(DEFAULT_TEMPLATE_MAX_AGE_DAYS, 7);
    }

    #[test]
    fn index_modes_match_git() {
        assert_eq!(MODE_REGULAR, 0o100644);
        assert_eq!(MODE_EXECUTABLE, 0o100755);
        assert_eq!(MODE_SYMLINK, 0o120000);
        assert_eq!(MODE_GITLINK, 0o160000);
    }

    #[test]
    fn gc_plan_is_empty_logic() {
        let empty = GcPlan::default();
        assert!(empty.is_empty());
        let full = GcPlan {
            stale_tmp_dirs: vec![PathBuf::from("templates/.tmp-1")],
            ..GcPlan::default()
        };
        assert!(!full.is_empty());
    }

    #[test]
    fn detect_report_json_round_trip() {
        let report = DetectReport {
            supported: false,
            reason: Some("cow-not-supported".into()),
            repo_root: Some(PathBuf::from("/repo")),
            repo_id: Some("0123456789abcdef".into()),
            pipe_name: None,
            git_common_dir: Some(PathBuf::from("/repo/.git")),
            tower_dir: Some(PathBuf::from("/repo/.tower")),
            store_root: Some(PathBuf::from("/repo/.git/wtfs")),
            mount_point: Some(PathBuf::from("/")),
            fs_type: Some("ext4".into()),
            version: "0.1.0".into(),
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"pipe_name\":null"));
        assert!(json.contains("\"reason\":\"cow-not-supported\""));
        let back: DetectReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back.reason.as_deref(), Some("cow-not-supported"));
        assert!(!back.supported);
    }

    #[test]
    fn worktree_status_result_shape() {
        let status = WorktreeStatusResult {
            ok: true,
            name: "wt-1".into(),
            registered: true,
            source: "cow".into(),
        };
        let json = serde_json::to_string(&status).unwrap();
        assert!(json.contains("\"registered\":true"));
        assert!(json.contains("\"source\":\"cow\""));
    }
}
