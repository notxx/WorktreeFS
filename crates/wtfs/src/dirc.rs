//! DIRC v2 index 直写合成（M2 实装，规格 §3.4 第 4 步）。
//!
//! 计划内容：
//! - 读取模板 `manifest.bin`（已按 index 字节序排列）与克隆后单遍 `fstat` 采集的
//!   [`StatMeta`](crate::types::StatMeta) 拼装标准 DIRC v2 二进制流：
//!   12 字节头 + 每条 62 字节大端固定字段 + 路径字节 + NUL 填充至 8 字节对齐；
//! - 尾部追加全文件 20 字节 SHA-1 校验和（[`sha1`] crate）；
//! - 写 `<wt_gitdir>/index.lock` → [`fdatasync`](crate::fs_ops::fdatasync_file) →
//!   原子 rename，使首次 `git status` 零重哈希（facts §2.4）。
