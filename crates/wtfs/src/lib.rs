//! WorktreeFS Linux 原生 CoW（FICLONE reflink）worktree 加速工具。
//!
//! 设计依据：`specs/20261205-linux-cow-plan.md`（无守护进程、无 FUSE 的纯命令式方案）
//! 与 `docs/20261205-linux-cow-facts.md`（实测事实）。
//!
//! 模块总览：
//! - [`error`]：统一错误类型 [`WtfsError`](error::WtfsError) 与 [`Result`](error::Result)。
//! - [`types`]：跨模块共享类型与 store 布局常量。
//! - [`git`]：受控 `git` 子进程执行（环境隔离 + 超时防死锁）。
//! - [`fs_ops`]：基于 rustix 的底层文件系统操作（FICLONE/flock/futimens/statfs/…）。
//! - [`probe`]：CoW 能力探测（M2，规格 §3.2）。
//! - [`template`]：模板池构建与增量演进（M2，规格 §3.3）。
//! - [`dirc`]：DIRC v2 index 直写合成（M2，规格 §3.4 第 4 步）。
//! - [`clone`]：源码树 reflink 克隆器（M2，规格 §3.4 第 3 步）。
//! - [`warmup`]：未跟踪构建产物 CoW 预热（M3，规格 §3.4 第 5 步）。
//! - [`gc`]：dead 目录与过期模板清理（M2，规格 §3.5）。
//! - [`worktree`]：worktree-add/remove/status 流水线（M2，规格 §3.4/§3.5）。
//! - [`sandbox`]：主力档沙箱（Linux Namespace + `pivot_root` + `.git` Quarantine，规格 `20261225-sandbox-tier2-plan.md`）。
//! - [`cli`]：CLI 子命令入口（M2，规格 §3.5 参数契约）。

pub mod cli;
pub mod clone;
pub mod dirc;
pub mod error;
pub mod fs_ops;
pub mod gc;
pub mod git;
pub mod probe;
pub mod sandbox;
pub mod template;
pub mod types;
pub mod warmup;
pub mod worktree;
