//! `.tower/comms/state.json` 解析：为 worktree 定位模板 base（spec §6.3.4）。
//!
//! 文件缺失/损坏/字段缺失一律返回 `None`/空结果，调用方回退：
//! 主仓库当前 base branch 的模板，或全部写 upper（全量 copy）——正确性优先。
//!
//! 结构（只取需要的字段，未知字段忽略，向前兼容）：
//! `version`、顶层 `base`、`missions[].{id, worktree, branch, status}`。

use std::path::Path;

use serde::Deserialize;

use crate::{Error, Result, TemplateSpec};

/// state.json 顶层结构。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TowerStateFile {
    #[serde(default)]
    pub version: Option<u64>,
    /// Tower 会话的 base ref（模板基线）。
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub missions: Vec<TowerMissionEntry>,
}

/// `missions[]` 条目。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TowerMissionEntry {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

/// 终态 mission：worktree 已合并/放弃/关闭，不再回填模板 base。
const TERMINAL_STATUSES: [&str; 5] = ["merged", "abandoned", "cancelled", "closed", "done"];

fn status_is_terminal(status: Option<&str>) -> bool {
    status.is_some_and(|s| TERMINAL_STATUSES.iter().any(|t| s.eq_ignore_ascii_case(t)))
}

impl TowerStateFile {
    /// 解析 JSON（容忍 UTF-8 BOM 前缀）；失败报 [`Error::Template`]。
    /// `version` 超过 1 时降级解析并告警（未知字段忽略，但语义可能漂移）。
    pub fn parse(json: &str) -> Result<Self> {
        let json = json.strip_prefix('\u{feff}').unwrap_or(json);
        let state: Self = serde_json::from_str(json)
            .map_err(|e| Error::Template(format!("parse .tower/comms/state.json: {e}")))?;
        if state.version > Some(1) {
            tracing::warn!(
                version = ?state.version,
                "tower state.json has unsupported newer version; parsing best-effort"
            );
        }
        Ok(state)
    }

    /// `mission.worktree == worktree` 的条目（名称大小写不敏感）。
    pub fn mission_for_worktree(&self, worktree: &str) -> Option<&TowerMissionEntry> {
        self.missions
            .iter()
            .find(|m| {
                m.worktree
                    .as_deref()
                    .is_some_and(|w| w.eq_ignore_ascii_case(worktree))
            })
    }

    /// 该 worktree 的模板 base ref（顶层 `base`）。
    /// 终态 mission（merged/abandoned/cancelled/closed/done）不再回填 base；
    /// mission 不匹配或处于终态或缺 base → None（调用方走兜底）。
    pub fn base_ref_for_worktree(&self, worktree: &str) -> Option<&str> {
        let mission = self.mission_for_worktree(worktree)?;
        if status_is_terminal(mission.status.as_deref()) {
            return None;
        }
        self.base.as_deref()
    }

    /// 该 worktree 的 mission branch（信息用途，daemon/shim 可能需要）。
    pub fn branch_for_worktree(&self, worktree: &str) -> Option<&str> {
        self.mission_for_worktree(worktree)
            .and_then(|m| m.branch.as_deref())
    }
}

/// 读取 `<repo>/.tower/comms/state.json`；缺失/不可解析 → None（走兜底）。
pub fn read_state_file(repo_root: &Path) -> Option<TowerStateFile> {
    let path = repo_root.join(".tower").join("comms").join("state.json");
    match std::fs::read_to_string(&path) {
        Ok(json) => match TowerStateFile::parse(&json) {
            Ok(state) => Some(state),
            Err(e) => {
                tracing::warn!(error = %e, "ignore unreadable tower state");
                None
            }
        },
        Err(_) => None,
    }
}

/// spec §6.3.4：`mission.worktree == wt-N` → base ref 的 [`TemplateSpec`]。
/// 找不到 → None；调用方回退主仓库 base branch 模板或全量 copy。
pub fn template_spec_for_worktree(repo_root: &Path, worktree: &str) -> Option<TemplateSpec> {
    let state = read_state_file(repo_root)?;
    let base = state.base_ref_for_worktree(worktree)?;
    Some(TemplateSpec::new(repo_root, base.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const SAMPLE: &str = r#"{
      "version": 1,
      "base": "master",
      "mode": "branch",
      "roster": {"agents": []},
      "missions": [
        {"id": "M1", "worktree": "wt-1", "branch": "feat/one", "status": "merged"},
        {"id": "M2", "worktree": "wt-2", "branch": "feat/two", "status": "active"}
      ],
      "extra_unknown": {"ignored": true}
    }"#;

    #[test]
    fn parse_and_lookup_worktree() {
        let state = TowerStateFile::parse(SAMPLE).unwrap();
        assert_eq!(state.base.as_deref(), Some("master"));
        let m2 = state.mission_for_worktree("wt-2").unwrap();
        assert_eq!(m2.branch.as_deref(), Some("feat/two"));
        assert_eq!(state.branch_for_worktree("wt-2"), Some("feat/two"));
        // 终态 mission（merged）不再回填 base；活动 mission 正常回填。
        assert_eq!(state.base_ref_for_worktree("wt-1"), None, "merged 不回填 base");
        assert_eq!(state.base_ref_for_worktree("wt-2"), Some("master"));
        // 名称大小写不敏感命中。
        assert_eq!(state.base_ref_for_worktree("WT-2"), Some("master"));
        assert_eq!(state.mission_for_worktree("WT-1").map(|m| m.id.as_deref()), Some(Some("M1")));
        // branch 查询不受终态过滤影响（信息用途）。
        assert_eq!(state.branch_for_worktree("wt-1"), Some("feat/one"));
        assert_eq!(state.base_ref_for_worktree("wt-99"), None);
        assert_eq!(state.branch_for_worktree("wt-99"), None);
        // 未知字段被忽略：parse 成功即是证明
        assert_eq!(state.missions.len(), 2);
    }

    #[test]
    fn parse_strips_utf8_bom_and_warns_on_newer_version() {
        let state = TowerStateFile::parse(
            "\u{feff}{\"version\":2,\"base\":\"main\",\"missions\":[]}",
        )
        .unwrap();
        assert_eq!(state.version, Some(2));
        assert_eq!(state.base.as_deref(), Some("main"));
    }

    #[test]
    fn all_terminal_statuses_skip_base_ref() {
        for status in ["merged", "abandoned", "cancelled", "closed", "done", "DONE", "Merged"] {
            let json = format!(
                r#"{{"version":1,"base":"main","missions":[{{"id":"M1","worktree":"wt-1","status":"{status}"}}]}}"#
            );
            let state = TowerStateFile::parse(&json).unwrap();
            assert_eq!(
                state.base_ref_for_worktree("wt-1"),
                None,
                "terminal status {status} must skip base"
            );
        }
        // 非终态正常回填；status 缺失视作非终态。
        let json = r#"{"version":1,"base":"main","missions":[
            {"worktree":"wt-1","status":"in_progress"},
            {"worktree":"wt-2"}]}"#;
        let state = TowerStateFile::parse(json).unwrap();
        assert_eq!(state.base_ref_for_worktree("wt-1"), Some("main"));
        assert_eq!(state.base_ref_for_worktree("wt-2"), Some("main"));
    }

    #[test]
    fn missing_base_or_broken_json_yield_none() {
        let state = TowerStateFile::parse(r#"{"missions":[{"worktree":"wt-1"}]}"#).unwrap();
        assert_eq!(state.base_ref_for_worktree("wt-1"), None);
        assert!(TowerStateFile::parse("{broken").is_err());
    }

    #[test]
    fn read_state_file_and_template_spec() {
        let dir = TempDir::new().unwrap();
        // 缺失 → None
        assert!(read_state_file(dir.path()).is_none());
        assert!(template_spec_for_worktree(dir.path(), "wt-2").is_none());
        // 写入后命中
        let comms = dir.path().join(".tower").join("comms");
        std::fs::create_dir_all(&comms).unwrap();
        std::fs::write(comms.join("state.json"), SAMPLE).unwrap();
        let spec = template_spec_for_worktree(dir.path(), "wt-2").unwrap();
        assert_eq!(spec.base_ref, "master");
        assert_eq!(spec.repo_root, dir.path());
        assert!(template_spec_for_worktree(dir.path(), "wt-42").is_none());
    }
}
