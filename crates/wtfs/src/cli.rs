//! CLI 子命令入口（M2 实装，规格 §3.5 参数契约）。
//!
//! 计划子命令与 Windows `master` 严格对齐：
//! `detect`、`worktree-add`、`worktree-remove`、`worktree-status`、`status`、`gc`、
//! `template create|update`、`mount`（有 `--base` 时预热模板）、`unmount`（幂等 no-op），
//! 并透传守护进程专属全局参数 `--pipe`、`--hub`；JSON 输出经
//! [`DetectReport`](crate::types::DetectReport) 等契约类型序列化。

/// M1 占位：完整 CLI 在 M2 落地，当前恒成功返回。
pub fn run() -> crate::error::Result<()> {
    Ok(())
}
