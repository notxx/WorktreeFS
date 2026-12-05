//! DIRC v2 index 直写合成（规格 §3.4 第 4 步）。
//!
//! 将模板 [`ManifestEntry`](crate::types::ManifestEntry) 与克隆后单遍 `fstat`
//! 采集的 [`StatMeta`](crate::types::StatMeta) 拼装为标准 Git DIRC version 2
//! 二进制流（12 字节头 + 每条 62 字节大端固定字段 + 路径 + NUL 填充至 8 字节
//! 对齐），尾部追加全文件 20 字节 SHA-1 校验和；再经
//! [`write_index_atomic`] 以 `index.lock` + `fdatasync` + 原子 `rename` 落盘。
//!
//! 关键约束（facts §2.4）：
//! - `mode` 字段**严格写规范 Git index mode**（[`MODE_REGULAR`] 等，即清单里的
//!   `entry.mode`），绝不写 OS 返回的 `0o100664`/`0o100775` 等非规范位型；
//! - gitlink（[`MODE_GITLINK`]）除 `mode` 外的 9 个 stat 字段全部置 0（Git 规范）；
//! - 符号链接的 `size` 为 `lstat` 返回的链接目标长度；
//! - 路径必须严格按 Git index 字节序递增，防止写出乱序 index 让 git 报错。
//!
//! 合成出的 index 与克隆文件的最终磁盘 stat 完全对齐，首次 `git status`
//! 零重哈希、零 racily-clean。

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::Path;

use sha1::{Digest, Sha1};

use crate::error::{Result, WtfsError};
use crate::fs_ops;
use crate::types::{MODE_GITLINK, ManifestEntry, StatMeta};

/// DIRC v2 文件头长度：`DIRC`（4）+ version（4）+ entry count（4）。
const HEADER_LEN: usize = 12;

/// 单条 entry 的固定字段长度：10 个 u32（40）+ sha1（20）+ flags（2）。
const ENTRY_FIXED_LEN: usize = 62;

/// index 文件版本（v2 兼容一切现存 git）。
const INDEX_VERSION: u32 = 2;

/// flags 低 12 位为路径长度上限（超出截断，靠条目 NUL 终结定界）。
const PATH_LEN_MASK: usize = 0x0fff;

/// 合成标准 DIRC v2 index 二进制流。
///
/// # 参数
/// - `entries`：模板清单，**必须已严格按 Git index 字节序（路径字典序）递增**
///   且无重复，否则返回 [`WtfsError::InvalidManifest`]（防写出乱序 index）；
/// - `stats`：克隆阶段单遍 `fstat`/`lstat` 采集的 stat 表（键为条目路径字节）。
///
/// 非 gitlink 条目缺 stat 视为清单损坏，返回明确错误；gitlink 允许缺失
/// （除 `mode` 外全部置 0，即便 stat 表里有值也忽略）。
pub fn build_dirc_v2(
    entries: &[ManifestEntry],
    stats: &HashMap<Vec<u8>, StatMeta>,
) -> Result<Vec<u8>> {
    if entries.len() > u32::MAX as usize {
        return Err(WtfsError::InvalidManifest(format!(
            "条目数 {} 超出 index 头 u32 容量上限",
            entries.len()
        )));
    }

    let mut out = Vec::with_capacity(HEADER_LEN + entries.len() * (ENTRY_FIXED_LEN + 8));
    out.extend_from_slice(b"DIRC");
    out.extend_from_slice(&INDEX_VERSION.to_be_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());

    for (idx, entry) in entries.iter().enumerate() {
        validate_entry_path(entry)?;
        validate_entry_mode(entry)?;
        if idx > 0 && entries[idx - 1].path >= entry.path {
            return Err(WtfsError::InvalidManifest(format!(
                "manifest 未按 Git index 字节序严格递增（第 {idx} 条 {:?}）",
                String::from_utf8_lossy(&entry.path)
            )));
        }

        write_entry(&mut out, entry, stats.get(&entry.path))?;
    }

    let checksum = Sha1::digest(&out);
    out.extend_from_slice(&checksum);
    Ok(out)
}

/// 写单条 entry：62 字节固定字段 + sha1 + flags + 路径 + NUL 填充。
fn write_entry(out: &mut Vec<u8>, entry: &ManifestEntry, stat: Option<&StatMeta>) -> Result<()> {
    if entry.mode == MODE_GITLINK {
        // gitlink：mode 恒为 0o160000（第 7 个 u32），其余 9 个 stat 字段全部
        // 置 0（Git index 规范，子模块的真实 HEAD 由 git 在 status 时读子仓
        // 得出，index 不采信 stat）。
        out.extend_from_slice(&[0u8; 24]); // ctime_s..ino（6 个 u32）置 0
        out.extend_from_slice(&MODE_GITLINK.to_be_bytes()); // mode
        out.extend_from_slice(&[0u8; 12]); // uid/gid/size（3 个 u32）置 0
    } else {
        let Some(stat) = stat else {
            return Err(WtfsError::InvalidManifest(format!(
                "非 gitlink 条目缺少 stat 元数据: {:?}",
                String::from_utf8_lossy(&entry.path)
            )));
        };
        out.extend_from_slice(&stat.ctime_s.to_be_bytes());
        out.extend_from_slice(&stat.ctime_ns.to_be_bytes());
        out.extend_from_slice(&stat.mtime_s.to_be_bytes());
        out.extend_from_slice(&stat.mtime_ns.to_be_bytes());
        out.extend_from_slice(&stat.dev.to_be_bytes());
        out.extend_from_slice(&stat.ino.to_be_bytes());
        // mode 严格写规范 index mode（entry.mode），绝不写 OS 的 st_mode
        // （可能带 0o100664/0o100775 等非规范权限位）。
        out.extend_from_slice(&entry.mode.to_be_bytes());
        out.extend_from_slice(&stat.uid.to_be_bytes());
        out.extend_from_slice(&stat.gid.to_be_bytes());
        // symlink 的 size 为 lstat 采集的链接目标长度（Git 规范）。
        out.extend_from_slice(&stat.size.to_be_bytes());
    }
    out.extend_from_slice(&entry.sha1);
    let flags = entry.path.len().min(PATH_LEN_MASK) as u16;
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&entry.path);
    // NUL 填充至 8 字节对齐：至少 1 个 NUL（条目终结符），至多 8 个。
    let pad = 8 - ((ENTRY_FIXED_LEN + entry.path.len()) % 8);
    out.resize(out.len() + pad, 0);
    Ok(())
}

/// 校验条目路径字节：非空、不含 NUL、不以 `/` 开头（相对路径）。
fn validate_entry_path(entry: &ManifestEntry) -> Result<()> {
    let path = &entry.path;
    let display = String::from_utf8_lossy(path);
    if path.is_empty() {
        return Err(WtfsError::InvalidManifest("index 条目路径为空".into()));
    }
    if path.contains(&0) {
        return Err(WtfsError::InvalidManifest(format!(
            "index 条目路径含 NUL 字节: {display:?}"
        )));
    }
    if path[0] == b'/' {
        return Err(WtfsError::InvalidManifest(format!(
            "index 条目路径必须是相对路径: {display:?}"
        )));
    }
    Ok(())
}

/// 校验条目 mode 为规范 Git index mode（防止 OS 位型 `0o100664` 等混入写出
/// git 无法识别的 index）。
fn validate_entry_mode(entry: &ManifestEntry) -> Result<()> {
    match entry.mode {
        crate::types::MODE_REGULAR
        | crate::types::MODE_EXECUTABLE
        | crate::types::MODE_SYMLINK
        | crate::types::MODE_GITLINK => Ok(()),
        other => Err(WtfsError::InvalidManifest(format!(
            "非规范 Git index mode: {other:o}（{:?}）",
            String::from_utf8_lossy(&entry.path)
        ))),
    }
}

/// 原子直写 index：`<wt_gitdir>/index.lock` 独占创建 → 写入 + `fdatasync` →
/// 原子 `rename` 覆盖 `<wt_gitdir>/index`。
///
/// 写入/sync/rename 任一步失败都会删除本次创建的 `index.lock` 残留再返回错误；
/// 但 `create_new` 因锁已存在而失败时**绝不删除**既有锁（不属于本进程）。
pub fn write_index_atomic(wt_gitdir: &Path, dirc_bytes: &[u8]) -> Result<()> {
    let lock_path = wt_gitdir.join("index.lock");
    let index_path = wt_gitdir.join("index");

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)?;

    let write_result = (|| -> Result<()> {
        file.write_all(dirc_bytes)?;
        fs_ops::fdatasync_file(&file)?;
        Ok(())
    })();
    // 先落盘并关闭 fd，再 rename。
    drop(file);
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&lock_path);
        return Err(err);
    }

    std::fs::rename(&lock_path, &index_path).map_err(|err| {
        let _ = std::fs::remove_file(&lock_path);
        WtfsError::Io(err)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{MODE_EXECUTABLE, MODE_REGULAR, MODE_SYMLINK};

    /// 生成稳定的测试 SHA-1（每个字节可预测）。
    fn test_sha(seed: u8) -> [u8; 20] {
        core::array::from_fn(|i| seed.wrapping_add(i as u8))
    }

    fn entry(path: &str, mode: u32) -> ManifestEntry {
        entry_with_sha(path, mode, test_sha(1))
    }

    fn entry_with_sha(path: &str, mode: u32, sha: [u8; 20]) -> ManifestEntry {
        ManifestEntry {
            path: path.as_bytes().to_vec(),
            mode,
            sha1: sha,
        }
    }

    fn full_stat() -> StatMeta {
        StatMeta {
            ctime_s: 1_700_000_001,
            ctime_ns: 11,
            mtime_s: crate::fs_ops::FIXED_EPOCH_SECS as u32,
            mtime_ns: 22,
            dev: 66_306,
            ino: 123_456,
            mode: MODE_REGULAR,
            uid: 1000,
            gid: 1000,
            size: 42,
        }
    }

    fn stats_of(entries: &[ManifestEntry]) -> HashMap<Vec<u8>, StatMeta> {
        entries
            .iter()
            .map(|e| (e.path.clone(), full_stat()))
            .collect()
    }

    #[test]
    fn header_is_dirc_version2_with_entry_count() {
        let entries = [entry("a.txt", MODE_REGULAR), entry("b.txt", MODE_REGULAR)];
        let bytes = build_dirc_v2(&entries, &stats_of(&entries)).unwrap();
        assert_eq!(&bytes[..4], b"DIRC");
        assert_eq!(&bytes[4..8], &2u32.to_be_bytes());
        assert_eq!(&bytes[8..12], &2u32.to_be_bytes());
    }

    #[test]
    fn empty_manifest_yields_header_and_checksum_only() {
        let bytes = build_dirc_v2(&[], &HashMap::new()).unwrap();
        assert_eq!(bytes.len(), HEADER_LEN + 20);
        assert_eq!(&bytes[..4], b"DIRC");
        assert_eq!(&bytes[8..12], &0u32.to_be_bytes());
    }

    #[test]
    fn trailer_is_sha1_of_preceding_bytes() {
        let entries = [
            entry("a.txt", MODE_REGULAR),
            entry("dir/sub.txt", MODE_REGULAR),
        ];
        let bytes = build_dirc_v2(&entries, &stats_of(&entries)).unwrap();
        assert_eq!(
            Sha1::digest(&bytes[..bytes.len() - 20]).as_slice(),
            &bytes[bytes.len() - 20..]
        );
    }

    /// 测试专用 DIRC 解析器：逐条还原 entry，断言 8 字节对齐与 NUL 填充。
    struct ParsedEntry {
        fields: [u32; 10],
        sha1: [u8; 20],
        flags: u16,
        name: Vec<u8>,
        pad: usize,
    }

    fn parse_dirc(bytes: &[u8]) -> Vec<ParsedEntry> {
        assert_eq!(&bytes[..4], b"DIRC");
        assert_eq!(&bytes[4..8], &2u32.to_be_bytes());
        let count = u32::from_be_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let mut pos = HEADER_LEN;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let start = pos;
            let mut fields = [0u32; 10];
            for field in &mut fields {
                *field = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap());
                pos += 4;
            }
            let sha1 = bytes[pos..pos + 20].try_into().unwrap();
            pos += 20;
            let flags = u16::from_be_bytes(bytes[pos..pos + 2].try_into().unwrap());
            pos += 2;
            let name_start = pos;
            let nul = name_start
                + bytes[name_start..]
                    .iter()
                    .position(|&b| b == 0)
                    .expect("条目路径必须以 NUL 终结");
            let name = bytes[name_start..nul].to_vec();
            // 条目总长须为 8 的倍数（对齐以条目自身起点为基准——首条目起于
            // 绝对偏移 12，并不在文件的绝对 8 对齐边界上）：从首个 NUL 到
            // 下一条目起点之间全是 NUL，且至少 1 个、至多 8 个。
            let pad = 8 - ((nul - start) % 8);
            let end = nul + pad;
            let pad = end - nul;
            assert!((1..=8).contains(&pad), "NUL 填充数越界: {pad}");
            assert!(
                bytes[nul..end].iter().all(|&b| b == 0),
                "填充区必须全为 NUL"
            );
            assert_eq!((end - start) % 8, 0, "条目字节长度必须是 8 的倍数");
            pos = end;
            out.push(ParsedEntry {
                fields,
                sha1,
                flags,
                name,
                pad,
            });
        }
        assert_eq!(pos, bytes.len() - 20, "entry 区之后应恰好是 20 字节校验和");
        out
    }

    #[test]
    fn padding_covers_every_remainder_including_full_8_nuls() {
        // 路径长度 1..=24 覆盖 (62 + len) % 8 的全部余数：
        // len % 8 == 2 时（如 len=10）恰好对齐，必须填满 8 个 NUL。
        let entries: Vec<ManifestEntry> = (1..=24)
            .map(|len| entry(&"x".repeat(len), MODE_REGULAR))
            .collect();
        let parsed = parse_dirc(&build_dirc_v2(&entries, &stats_of(&entries)).unwrap());
        assert_eq!(parsed.len(), entries.len());
        for (i, parsed) in parsed.iter().enumerate() {
            let len = i + 1;
            let expected_pad = 8 - ((ENTRY_FIXED_LEN + len) % 8);
            assert_eq!(parsed.pad, expected_pad, "len={len}");
            assert_eq!(parsed.name, vec![b'x'; len]);
            assert_eq!(parsed.flags as usize, len);
        }
        // len=10（62+10=72，恰为 8 的倍数）必须填 8 个 NUL。
        assert_eq!(parsed[9].pad, 8);
    }

    #[test]
    fn long_path_flags_truncated_to_0x0fff() {
        // 4095 = 0x0fff 恰好触界，4100 超界：flags 一律截断为 0x0fff，
        // 完整路径字节照写，由 NUL 终结定界。
        for len in [4095usize, 4100] {
            let entries = [entry(&"y".repeat(len), MODE_REGULAR)];
            let bytes = build_dirc_v2(&entries, &stats_of(&entries)).unwrap();
            let parsed = parse_dirc(&bytes);
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].flags, 0x0fff, "len={len}");
            assert_eq!(parsed[0].name.len(), len);
            assert_eq!(
                parsed[0].pad,
                8 - ((ENTRY_FIXED_LEN + len) % 8),
                "len={len}"
            );
        }
        // 常规短路径 flags 原样记录长度且高 4 位为 0（stage=0 等）。
        let entries = [entry("short", MODE_REGULAR)];
        let parsed = parse_dirc(&build_dirc_v2(&entries, &stats_of(&entries)).unwrap());
        assert_eq!(parsed[0].flags, 5);
    }

    #[test]
    fn entry_fields_match_stat_with_canonical_index_mode() {
        let entries = [entry("file.txt", MODE_REGULAR)];
        let mut stats = HashMap::new();
        // OS 返回非规范位型（0o100664）也必须写 entry.mode 的 0o100644。
        let stat = StatMeta {
            mode: 0o100664,
            ..full_stat()
        };
        stats.insert(entries[0].path.clone(), stat);
        let parsed = parse_dirc(&build_dirc_v2(&entries, &stats).unwrap());
        assert_eq!(
            parsed[0].fields,
            [
                stat.ctime_s,
                stat.ctime_ns,
                stat.mtime_s,
                stat.mtime_ns,
                stat.dev,
                stat.ino,
                MODE_REGULAR,
                stat.uid,
                stat.gid,
                stat.size,
            ]
        );
        assert_eq!(parsed[0].sha1, entries[0].sha1);
    }

    #[test]
    fn gitlink_entry_is_all_zero_except_mode() {
        // stat 表缺失 gitlink 条目：合法；即便提供也必须被忽略、全部置 0。
        let entries = [entry("sub", MODE_GITLINK)];
        let parsed = parse_dirc(&build_dirc_v2(&entries, &HashMap::new()).unwrap());
        assert_eq!(parsed[0].fields[6], MODE_GITLINK);
        assert!(
            parsed[0]
                .fields
                .iter()
                .enumerate()
                .all(|(i, &v)| i == 6 || v == 0),
            "gitlink 除 mode 外须全 0: {:?}",
            parsed[0].fields
        );
        let mut stats = HashMap::new();
        stats.insert(entries[0].path.clone(), full_stat());
        let parsed = parse_dirc(&build_dirc_v2(&entries, &stats).unwrap());
        assert!(
            parsed[0]
                .fields
                .iter()
                .enumerate()
                .all(|(i, &v)| i == 6 || v == 0)
        );
    }

    #[test]
    fn symlink_keeps_stat_size_of_link_target_length() {
        let entries = [entry("lnk", MODE_SYMLINK)];
        let mut stats = HashMap::new();
        let stat = StatMeta {
            mode: MODE_SYMLINK,
            size: 9, // lstat 采集的链接目标长度
            ..full_stat()
        };
        stats.insert(entries[0].path.clone(), stat);
        let parsed = parse_dirc(&build_dirc_v2(&entries, &stats).unwrap());
        assert_eq!(parsed[0].fields[6], MODE_SYMLINK);
        assert_eq!(parsed[0].fields[9], 9);
    }

    #[test]
    fn rejects_unsorted_and_duplicate_paths() {
        let mut stats = HashMap::new();
        let entries = [entry("b.txt", MODE_REGULAR), entry("a.txt", MODE_REGULAR)];
        for e in &entries {
            stats.insert(e.path.clone(), full_stat());
        }
        let err = build_dirc_v2(&entries, &stats).unwrap_err();
        assert!(
            matches!(err, WtfsError::InvalidManifest(_)),
            "乱序应报错: {err:?}"
        );

        let entries = [entry("a.txt", MODE_REGULAR), entry("a.txt", MODE_REGULAR)];
        let err = build_dirc_v2(&entries, &stats_of(&entries)).unwrap_err();
        assert!(
            matches!(err, WtfsError::InvalidManifest(_)),
            "重复路径应报错: {err:?}"
        );
    }

    #[test]
    fn rejects_invalid_paths() {
        for bad in ["", "a\0b", "/abs"] {
            let entries = [entry(bad, MODE_REGULAR)];
            let err = build_dirc_v2(&entries, &stats_of(&entries)).unwrap_err();
            assert!(
                matches!(err, WtfsError::InvalidManifest(_)),
                "{bad:?} 应报错: {err:?}"
            );
        }
    }

    #[test]
    fn rejects_non_canonical_mode() {
        let entries = [entry("file.txt", 0o100664)];
        let err = build_dirc_v2(&entries, &stats_of(&entries)).unwrap_err();
        assert!(
            matches!(err, WtfsError::InvalidManifest(_)),
            "OS 位型 mode 应报错: {err:?}"
        );
    }

    #[test]
    fn rejects_missing_stat_for_non_gitlink() {
        let entries = [entry("file.txt", MODE_REGULAR)];
        let err = build_dirc_v2(&entries, &HashMap::new()).unwrap_err();
        assert!(
            matches!(err, WtfsError::InvalidManifest(_)),
            "缺 stat 应报错: {err:?}"
        );
    }

    #[test]
    fn write_index_atomic_creates_index_without_lock_residue() {
        let dir = tempfile::tempdir().unwrap();
        let gitdir = dir.path().join("gitdir");
        std::fs::create_dir_all(&gitdir).unwrap();

        let entries = [entry("a.txt", MODE_REGULAR), entry("b.txt", MODE_REGULAR)];
        let bytes = build_dirc_v2(&entries, &stats_of(&entries)).unwrap();
        write_index_atomic(&gitdir, &bytes).unwrap();
        assert_eq!(std::fs::read(gitdir.join("index")).unwrap(), bytes);
        assert!(!gitdir.join("index.lock").exists(), "rename 后不应残留锁");

        // 再次原子覆写（模拟 refresh 场景）。
        let other = build_dirc_v2(&[], &HashMap::new()).unwrap();
        write_index_atomic(&gitdir, &other).unwrap();
        assert_eq!(std::fs::read(gitdir.join("index")).unwrap(), other);
    }

    #[test]
    fn write_index_atomic_never_deletes_foreign_lock() {
        let dir = tempfile::tempdir().unwrap();
        let gitdir = dir.path().join("gitdir");
        std::fs::create_dir_all(&gitdir).unwrap();
        // 他人先持有 index.lock：create_new 必须失败且不得动那把锁。
        std::fs::write(gitdir.join("index.lock"), b"foreign").unwrap();
        let bytes = build_dirc_v2(&[], &HashMap::new()).unwrap();
        let err = write_index_atomic(&gitdir, &bytes).unwrap_err();
        assert!(
            matches!(err, WtfsError::Io(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists),
            "实际: {err:?}"
        );
        assert_eq!(
            std::fs::read(gitdir.join("index.lock")).unwrap(),
            b"foreign"
        );
    }

    #[test]
    fn write_index_atomic_cleans_lock_when_rename_fails() {
        let dir = tempfile::tempdir().unwrap();
        let gitdir = dir.path().join("gitdir");
        std::fs::create_dir_all(&gitdir).unwrap();
        // index 被目录占位：rename 必然失败（EISDIR），锁必须被清理。
        std::fs::create_dir(gitdir.join("index")).unwrap();
        let bytes = build_dirc_v2(&[], &HashMap::new()).unwrap();
        let err = write_index_atomic(&gitdir, &bytes).unwrap_err();
        assert!(matches!(err, WtfsError::Io(_)), "实际: {err:?}");
        assert!(!gitdir.join("index.lock").exists(), "失败后不应残留锁");
        assert!(gitdir.join("index").is_dir(), "既有 index 目录不应被动");
    }

    #[test]
    fn write_index_atomic_reports_missing_gitdir() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-gitdir");
        let bytes = build_dirc_v2(&[], &HashMap::new()).unwrap();
        let err = write_index_atomic(&missing, &bytes).unwrap_err();
        assert!(
            matches!(err, WtfsError::Io(ref e) if e.kind() == std::io::ErrorKind::NotFound),
            "实际: {err:?}"
        );
    }

    #[test]
    fn executable_and_gitlink_full_pipeline_bytes() {
        // 可执行 + gitlink 混合清单的整体字节结构回归。
        let entries = [
            entry_with_sha("run.sh", MODE_EXECUTABLE, test_sha(7)),
            entry_with_sha("sub", MODE_GITLINK, test_sha(8)),
        ];
        let mut stats = HashMap::new();
        stats.insert(
            entries[0].path.clone(),
            StatMeta {
                mode: MODE_EXECUTABLE,
                size: 12,
                ..full_stat()
            },
        );
        let bytes = build_dirc_v2(&entries, &stats).unwrap();
        let parsed = parse_dirc(&bytes);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].fields[6], MODE_EXECUTABLE);
        assert_eq!(parsed[0].fields[9], 12);
        assert_eq!(parsed[1].fields[6], MODE_GITLINK);
        assert_eq!(parsed[1].sha1, test_sha(8));
    }
}
