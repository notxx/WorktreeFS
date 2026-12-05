//! 源码树 reflink 克隆器（M2 实装，规格 §3.4 第 3 步）。
//!
//! 计划内容：
//! - 按模板目录树顺序并发（[`rayon`]）创建子目录与文件；
//! - 常规文件：`ioctl_ficlone` → [`fchmod_mode`](crate::fs_ops::fchmod_mode)
//!   （0o755/0o644）→ [`set_fixed_mtime_fd`](crate::fs_ops::set_fixed_mtime_fd) →
//!   立即 `fstat` 单遍采集 [`StatMeta`](crate::types::StatMeta)；
//! - 符号链接：`readlink` + `symlink` 原样重建，`lstat` 采集；
//! - gitlink：空目录占位，index 保留 0o160000 与 commit oid。
