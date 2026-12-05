//! 模板池构建与增量演进（M2 实装，规格 §3.3）。
//!
//! 计划内容：
//! - 命中快路径：`templates/<commit>/READY` 存在即复用，`utimensat` 刷新 LRU 时间戳；
//! - 并发单飞：`locks/template-<commit>.lock` 上 [`FileLock`](crate::fs_ops::FileLock)，
//!   拿锁后二次检查 `READY`；
//! - 冷启动全量构建：临时 linked worktree 检出（保留 `.gitattributes`/LFS filter
//!   语义）后摘除 `.git`；
//! - 热启动增量构建：`FICLONE` 克隆 `templates/<prev>/tree` 后以临时
//!   `GIT_INDEX_FILE` 执行 `git read-tree -m -u <prev> <commit>`；
//! - 全树锚定 [`FIXED_EPOCH_SECS`](crate::fs_ops::FIXED_EPOCH_SECS) 并固化
//!   `manifest.bin`，原子 rename 就位、更新 `templates/latest`。
