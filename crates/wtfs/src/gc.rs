//! dead 目录与过期模板清理（M2 实装，规格 §3.5）。
//!
//! 计划内容：
//! - `locks/gc.lock` 排他；`--dry-run` 产出 [`GcPlan`](crate::types::GcPlan)；
//! - 清理 `.tower/worktrees/wt-*` 下无 `.git` 或未注册的 dead 目录
//!   （绝不碰非 `wt-` 前缀目录）；
//! - 采集活跃 worktree `HEAD` 钉扎集，清理超期
//!   （`--max-age-days`，默认 [`DEFAULT_TEMPLATE_MAX_AGE_DAYS`](crate::types::DEFAULT_TEMPLATE_MAX_AGE_DAYS)）
//!   未引用模板与 `.tmp-*` 残留，保留 `templates/latest` 热基线；
//! - 输出 [`GcReport`](crate::types::GcReport)。
