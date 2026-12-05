//! 未跟踪构建产物 CoW 预热（M3 实装，规格 §3.4 第 5 步）。
//!
//! 计划内容：
//! - 默认白名单 `["target", "node_modules", ".venv", ".pytest_cache", ".next/cache"]`，
//!   环境变量 `WTFS_WARMUP_DIRS` 覆盖、`WTFS_WARMUP=0` 关闭；
//! - 双重门控：主仓根下存在且经 `git check-ignore -q` 确认为忽略目录；
//! - best-effort 递归 FICLONE：跳过 socket/FIFO/设备与 `*.lock`/`.cargo-lock`
//!   锁文件，容忍并发构建中的瞬时 `ENOENT`，统计 [`WarmupStats`](crate::types::WarmupStats)。
