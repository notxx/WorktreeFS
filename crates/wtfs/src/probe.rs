//! CoW 能力探测（M2 实装，规格 §3.2）。
//!
//! 计划内容：
//! - `wtfs detect`：解析主仓根与 `git_common_dir`，校验 `.tower` 工作区存在、
//!   object-format 为 sha1；
//! - 同盘 `ioctl(FICLONE)` 实测探针（`<store_root>/probe/` 内即建即删），
//!   按 errno 区分 `cow-not-supported` / `cross-device-store`；
//! - `store_root` 决策：`<git_common_dir>/wtfs/` 优先，分离 `.git` 时兜底
//!   `<repo>/.tower/.wtfs/`；
//! - 组装与 Windows `master` 对齐的 [`DetectReport`](crate::types::DetectReport) JSON。
