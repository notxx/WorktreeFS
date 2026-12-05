//! 基于 `rustix`（纯 Rust syscall 路径，零 C 库/bindgen）的底层文件系统操作。
//!
//! 覆盖规格 §3.1 依赖清单中列出的全部内核接口：`ioctl_ficlone`、`flock`、
//! `futimens`、`utimensat`、`fstat`、`lstat`、`fchmod`、`fdatasync`、`statfs`。

use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{AtFlags, FlockOperation, Timestamps, UTIME_NOW};
use sha1::{Digest, Sha1};

use crate::error::{Result, WtfsError};
use crate::types::StatMeta;

/// 固定安全历史纪元：`2000-01-01T00:00:00Z`（秒）。
///
/// 模板树与克隆出的 worktree 文件全部锚定该 mtime，从根源杜绝 DIRC v2 合成后
/// 的 racily-clean 退化（mtime 与 index 写入落在同一秒会强制内容重哈希，见
/// facts §2.4）。2000 年早于一切现实仓库的提交时间，又晚于 Unix 纪元负值边界。
pub const FIXED_EPOCH_SECS: i64 = 946_684_800;

// ==== statfs f_type magic（linux magic numbers）====

const XFS_SUPER_MAGIC: u64 = 0x58465342;
const BTRFS_SUPER_MAGIC: u64 = 0x9123683e;
const BCACHEFS_SUPER_MAGIC: u64 = 0xca451a4e;
const EXT234_SUPER_MAGIC: u64 = 0xef53;
const TMPFS_MAGIC: u64 = 0x01021994;
const OVERLAYFS_SUPER_MAGIC: u64 = 0x794c7630;
const NFS_SUPER_MAGIC: u64 = 0x6969;
const FUSE_SUPER_MAGIC: u64 = 0x65735546;
const SQUASHFS_MAGIC: u64 = 0x73717368;
const ZFS_SUPER_MAGIC: u64 = 0x2fc12fc1;

/// 支持 reflink/FICLONE 的文件系统类型名集合。
pub const COW_FS_TYPES: [&str; 3] = ["xfs", "btrfs", "bcachefs"];

/// 直接调用 `ioctl(FICLONE)`，让内核以 reflink CoW 方式克隆 `src` 的数据块到 `dst`。
///
/// 成功后两文件共享物理 extent，任一侧写入时由内核自动分裂（无硬链接原地写污染
/// 风险）。错误原样上抛：`EOPNOTSUPP`/`ENOSYS`/`EINVAL` = 文件系统不支持 reflink，
/// `EXDEV` = 源与目标跨挂载点，由上层探测（probe）与克隆（clone）模块决定语义。
pub fn ficlone(dst: &File, src: &File) -> rustix::io::Result<()> {
    rustix::fs::ioctl_ficlone(dst, src)
}

// ==== flock ====

/// 基于 `flock(2)` 的进程间排他锁，`Drop` 自动释放。
///
/// 用于模板单飞构建锁（`locks/template-<commit>.lock`）与 GC 锁（`locks/gc.lock`）：
/// 并发 worker 抢同一把锁，仅首个持锁者构建模板，其余阻塞等待后复用（规格 §3.3）。
#[derive(Debug)]
pub struct FileLock {
    file: File,
    path: PathBuf,
}

impl FileLock {
    /// 以阻塞排他锁获取 `path` 的 flock；锁文件与父目录按需创建。
    pub fn acquire_exclusive(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path)?;
        rustix::fs::flock(&file, FlockOperation::LockExclusive).map_err(io::Error::from)?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    /// 非阻塞尝试获取排他锁；`Ok(None)` 表示当前已被持有（`EWOULDBLOCK`）。
    pub fn try_acquire_exclusive(path: &Path) -> io::Result<Option<Self>> {
        let file = open_lock_file(path)?;
        match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(Self {
                file,
                path: path.to_path_buf(),
            })),
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
            Err(err) => Err(io::Error::from(err)),
        }
    }

    /// 锁文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.file, FlockOperation::Unlock);
    }
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

// ==== utimensat / futimens ====

fn timespec(secs: i64, nanos: i64) -> rustix::fs::Timespec {
    rustix::fs::Timespec {
        tv_sec: secs,
        tv_nsec: nanos,
    }
}

fn timestamps(secs: i64, nanos: i64) -> Timestamps {
    let ts = timespec(secs, nanos);
    Timestamps {
        last_access: ts,
        last_modification: ts,
    }
}

/// 将打开文件的 mtime/atime 统一锚定为 [`FIXED_EPOCH_SECS`]（`futimens`）。
pub fn set_fixed_mtime_fd(file: &File) -> io::Result<()> {
    set_mtime_fd(file, FIXED_EPOCH_SECS, 0)
}

/// 将打开文件的时间设为指定值（`futimens`；atime 同步设定避免读访问扰动）。
pub fn set_mtime_fd(file: &File, secs: i64, nanos: i64) -> io::Result<()> {
    rustix::fs::futimens(file, &timestamps(secs, nanos)).map_err(io::Error::from)
}

/// 将路径所指符号链接自身的 mtime/atime 锚定为固定历史纪元
/// （`utimensat` + `AT_SYMLINK_NOFOLLOW`，不跟随目标）。
pub fn set_fixed_mtime_path(path: &Path) -> io::Result<()> {
    utimensat_path(
        path,
        &timestamps(FIXED_EPOCH_SECS, 0),
        AtFlags::SYMLINK_NOFOLLOW,
    )
}

/// `utimensat` + `UTIME_NOW` 刷新路径 mtime（作为模板 LRU 活跃时间戳）。
pub fn touch_mtime_now(path: &Path) -> io::Result<()> {
    let now = Timestamps {
        last_access: timespec(0, UTIME_NOW),
        last_modification: timespec(0, UTIME_NOW),
    };
    utimensat_path(path, &now, AtFlags::empty())
}

fn utimensat_path(path: &Path, times: &Timestamps, flags: AtFlags) -> io::Result<()> {
    rustix::fs::utimensat(rustix::fs::CWD, path, times, flags).map_err(io::Error::from)
}

// ==== fstat / lstat ====

/// 按 Git DIRC v2 的 C 语义（`(unsigned int)st.x`）截断低 32 位。
/// `Stat` 类型未从 rustix 公开转出，故以宏内联字段提取。
macro_rules! stat_meta_from_raw {
    ($st:expr) => {
        StatMeta {
            ctime_s: ($st.st_ctime as u64) as u32,
            ctime_ns: ($st.st_ctime_nsec as u64) as u32,
            mtime_s: ($st.st_mtime as u64) as u32,
            mtime_ns: ($st.st_mtime_nsec as u64) as u32,
            dev: ($st.st_dev as u64) as u32,
            ino: ($st.st_ino as u64) as u32,
            mode: $st.st_mode,
            uid: $st.st_uid,
            gid: $st.st_gid,
            size: ($st.st_size as u64) as u32,
        }
    };
}

/// `fstat` 采集 DIRC v2 所需 stat 元数据（低 32 位截断，`mode` 保留原始 st_mode）。
pub fn fstat_meta(file: &File) -> io::Result<StatMeta> {
    let st = rustix::fs::fstat(file).map_err(io::Error::from)?;
    Ok(stat_meta_from_raw!(st))
}

/// `lstat` 采集 stat 元数据（不跟随符号链接，symlink 条目按
/// [`crate::types::MODE_SYMLINK`] 记录自身元数据）。
pub fn lstat_meta(path: &Path) -> io::Result<StatMeta> {
    let st = rustix::fs::lstat(path).map_err(io::Error::from)?;
    Ok(stat_meta_from_raw!(st))
}

// ==== fchmod / fdatasync / 设备与文件系统 ====

/// 设置打开文件权限位（`fchmod`；`mode` 为完整 st_mode 位型，如 `0o100755`）。
pub fn fchmod_mode(file: &File, mode: u32) -> io::Result<()> {
    rustix::fs::fchmod(file, rustix::fs::Mode::from_bits_retain(mode)).map_err(io::Error::from)
}

/// `fdatasync` 落盘（index.lock 原子 rename 前的持久化保证）。
pub fn fdatasync_file(file: &File) -> io::Result<()> {
    rustix::fs::fdatasync(file).map_err(io::Error::from)
}

/// 返回路径所在文件系统的设备号（`stat().st_dev`），用于同分区（同 `st_dev`）校验。
pub fn device_id(path: &Path) -> io::Result<u64> {
    Ok(rustix::fs::stat(path).map_err(io::Error::from)?.st_dev)
}

/// 通过 `statfs` 的 `f_type` magic 映射文件系统类型名（小写，如 `xfs`/`tmpfs`）。
/// 未知 magic 返回 `None`。
pub fn fs_type_name(path: &Path) -> Option<String> {
    let st = rustix::fs::statfs(path).ok()?;
    fs_magic_name(st.f_type as u64).map(str::to_owned)
}

fn fs_magic_name(magic: u64) -> Option<&'static str> {
    match magic {
        XFS_SUPER_MAGIC => Some("xfs"),
        BTRFS_SUPER_MAGIC => Some("btrfs"),
        BCACHEFS_SUPER_MAGIC => Some("bcachefs"),
        EXT234_SUPER_MAGIC => Some("ext4"),
        TMPFS_MAGIC => Some("tmpfs"),
        OVERLAYFS_SUPER_MAGIC => Some("overlayfs"),
        NFS_SUPER_MAGIC => Some("nfs"),
        FUSE_SUPER_MAGIC => Some("fuse"),
        SQUASHFS_MAGIC => Some("squashfs"),
        ZFS_SUPER_MAGIC => Some("zfs"),
        _ => None,
    }
}

// ==== 路径与仓库标识 ====

/// 仓库标识：规范化绝对路径的 SHA-1 前 16 位小写 hex。
pub fn repo_id(path: &Path) -> String {
    let normalized = normalize_path(path);
    sha1_hex_prefix(normalized.as_os_str().as_encoded_bytes())
}

/// `SHA-1(bytes)` 的前 16 位小写 hex。
fn sha1_hex_prefix(bytes: &[u8]) -> String {
    let digest = Sha1::digest(bytes);
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// 相对路径基于进程当前工作目录转绝对路径（不解析符号链接、不消除 `.`/`..`）。
pub fn to_absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

/// 词法归一：绝对化并消除 `.` 与冗余分隔符、解析 `..`（不解引用符号链接）。
pub fn normalize_path(path: &Path) -> PathBuf {
    let absolute = to_absolute(path);
    let mut out = PathBuf::new();
    let mut depth = 0usize;
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if depth > 0 {
                    out.pop();
                    depth -= 1;
                }
            }
            Component::RootDir => {
                out.push(std::path::MAIN_SEPARATOR_STR);
                depth = 0;
            }
            Component::Prefix(prefix) => {
                out.push(prefix.as_os_str());
                depth = 0;
            }
            Component::Normal(name) => {
                out.push(name);
                depth += 1;
            }
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// 校验 worktree 名为合法单级目录名：非空（纯空白视为非法）、不含路径分隔符
/// （`/`、`\`）、不是 `.`/`..`、不含 NUL 与控制字符、不超过 NAME_MAX（255 字节）。
pub fn ensure_valid_worktree_name(name: &str) -> Result<()> {
    let invalid = || WtfsError::InvalidWorktreeName(name.to_owned());
    if name.is_empty() || name.trim().is_empty() || name.len() > 255 || name == "." || name == ".."
    {
        return Err(invalid());
    }
    if name
        .bytes()
        .any(|b| b == b'/' || b == b'\\' || b.is_ascii_control())
    {
        return Err(invalid());
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn fixed_epoch_roundtrip_via_fstat() {
        let dir = tempfile::tempdir().unwrap();
        let file = File::create(dir.path().join("a")).unwrap();
        set_fixed_mtime_fd(&file).unwrap();
        let meta = fstat_meta(&file).unwrap();
        assert_eq!(meta.mtime_s, FIXED_EPOCH_SECS as u32);
        assert_eq!(meta.mtime_ns, 0);
        // ctime 由内核维护（futimens 本身会把它刷为当前时间），不可锚定；
        // DIRC 的 racily-clean 判定只看 mtime 与 index 时间戳的关系（facts §2.4）。
    }

    #[test]
    fn set_mtime_fd_custom_value() {
        let dir = tempfile::tempdir().unwrap();
        let file = File::create(dir.path().join("a")).unwrap();
        set_mtime_fd(&file, 1_234_567_890, 123_456_789).unwrap();
        let meta = fstat_meta(&file).unwrap();
        assert_eq!(meta.mtime_s, 1_234_567_890_u32);
        assert_eq!(meta.mtime_ns, 123_456_789_u32);
    }

    #[test]
    fn fixed_mtime_on_symlink_via_nofollow() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("lnk");
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        set_fixed_mtime_path(&link).unwrap();
        let meta = lstat_meta(&link).unwrap();
        assert_eq!(meta.mtime_s, FIXED_EPOCH_SECS as u32);
        assert_eq!(meta.mode & 0o170000, 0o120000, "lstat 不跟随符号链接");
    }

    #[test]
    fn touch_mtime_now_bumps_past_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("a");
        let file = File::create(&file_path).unwrap();
        set_fixed_mtime_fd(&file).unwrap();
        drop(file);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        touch_mtime_now(&file_path).unwrap();
        let meta = lstat_meta(&file_path).unwrap();
        assert!(
            meta.mtime_s > FIXED_EPOCH_SECS as u32,
            "UTIME_NOW 应把 mtime 推到当前时间: {}",
            meta.mtime_s
        );
    }

    #[test]
    fn fchmod_preserves_file_type_bits() {
        let dir = tempfile::tempdir().unwrap();
        let file = File::create(dir.path().join("a")).unwrap();
        fchmod_mode(&file, 0o100755).unwrap();
        assert_eq!(fstat_meta(&file).unwrap().mode, 0o100755);
        fchmod_mode(&file, 0o100644).unwrap();
        assert_eq!(fstat_meta(&file).unwrap().mode, 0o100644);
    }

    #[test]
    fn fdatasync_succeeds_on_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = File::create(dir.path().join("a")).unwrap();
        file.write_all(b"data").unwrap();
        fdatasync_file(&file).unwrap();
    }

    #[test]
    fn file_lock_blocks_try_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        // 父目录（locks/）不存在，acquire 应自动创建。
        let lock_path = dir.path().join("locks/template-abc.lock");
        let guard = FileLock::acquire_exclusive(&lock_path).unwrap();
        assert!(
            FileLock::try_acquire_exclusive(&lock_path)
                .unwrap()
                .is_none()
        );

        let (tx, rx) = std::sync::mpsc::channel();
        let path_for_thread = lock_path.clone();
        let holder = std::thread::spawn(move || {
            let _b = FileLock::acquire_exclusive(&path_for_thread).unwrap();
            tx.send(()).unwrap();
        });
        drop(guard);
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("阻塞锁应在持有者 Drop 后获得");
        holder.join().unwrap();
    }

    #[test]
    fn ficlone_clones_content_on_cow_fs() {
        // /tmp 是 tmpfs（不支持 FICLONE），必须在当前工作区文件系统建临时目录。
        let dir = tempfile::Builder::new()
            .prefix("wtfs-ficlone-test-")
            .tempdir_in(".")
            .unwrap();
        let src_path = dir.path().join("src");
        let dst_path = dir.path().join("dst");
        let mut src = File::create(&src_path).unwrap();
        let payload: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        src.write_all(&payload).unwrap();
        drop(src);
        let dst = File::create(&dst_path).unwrap();
        let src = File::open(&src_path).unwrap();

        match fs_type_name(dir.path()).as_deref() {
            Some(fs_name) if COW_FS_TYPES.contains(&fs_name) => {
                ficlone(&dst, &src).expect("CoW 文件系统上 FICLONE 应成功");
                let cloned = std::fs::read(&dst_path).unwrap();
                assert_eq!(cloned, payload);
                assert_ne!(
                    fstat_meta(&dst).unwrap().ino,
                    fstat_meta(&src).unwrap().ino,
                    "reflink 克隆应产生新 inode（与硬链接区分）"
                );
            }
            // 非 CoW 文件系统（如 ext4）上应确定性失败。
            other => {
                let err = ficlone(&dst, &src).expect_err("非 reflink fs 应返回错误");
                let supported = matches!(
                    err,
                    rustix::io::Errno::OPNOTSUPP
                        | rustix::io::Errno::NOSYS
                        | rustix::io::Errno::INVAL
                        | rustix::io::Errno::XDEV
                );
                assert!(supported, "fs={other:?} 时意外错误: {err:?}");
            }
        }
    }

    #[test]
    fn ficlone_rejects_cross_mount_point() {
        let host_dir = tempfile::Builder::new()
            .prefix("wtfs-ficlone-host-")
            .tempdir_in(".")
            .unwrap();
        let tmp_dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        // 仅当两侧确属不同设备时才断言 EXDEV（保证测试可移植）。
        if device_id(host_dir.path()).unwrap() == device_id(tmp_dir.path()).unwrap() {
            return;
        }
        let src_path = tmp_dir.path().join("src");
        std::fs::write(&src_path, b"cross-device").unwrap();
        let dst = File::create(host_dir.path().join("dst")).unwrap();
        let src = File::open(&src_path).unwrap();
        let err = ficlone(&dst, &src).expect_err("跨挂载点 FICLONE 应返回 EXDEV");
        assert_eq!(err, rustix::io::Errno::XDEV, "实际: {err:?}");
    }

    #[test]
    fn device_id_is_stable_per_fs() {
        assert_eq!(
            device_id(Path::new(".")).unwrap(),
            device_id(Path::new(".")).unwrap()
        );
        // facts §环境：/tmp 为 tmpfs，与工作区（XFS）不同设备。
        if fs_type_name(Path::new("/tmp")).as_deref() == Some("tmpfs") {
            assert_ne!(
                device_id(Path::new("/tmp")).unwrap(),
                device_id(Path::new(".")).unwrap(),
                "tmpfs 与工作区应属不同设备"
            );
        }
    }

    #[test]
    fn fs_type_name_returns_sane_name_when_recognized() {
        // 不假设宿主分区类型：识别成功时必须是非空小写名称；未识别（None）
        // 对未知文件系统同样合法（P2-4 / Nit）。
        for path in [Path::new("."), Path::new("/tmp")] {
            if let Some(name) = fs_type_name(path) {
                assert!(!name.is_empty(), "{path:?}: {name:?}");
                assert_eq!(name, name.to_lowercase());
            }
        }
    }

    #[test]
    fn fs_magic_name_table() {
        // 纯函数覆盖：magic → 名称映射表逐一核对全部已知常量。
        assert_eq!(fs_magic_name(XFS_SUPER_MAGIC), Some("xfs"));
        assert_eq!(fs_magic_name(BTRFS_SUPER_MAGIC), Some("btrfs"));
        assert_eq!(fs_magic_name(BCACHEFS_SUPER_MAGIC), Some("bcachefs"));
        assert_eq!(fs_magic_name(EXT234_SUPER_MAGIC), Some("ext4"));
        assert_eq!(fs_magic_name(TMPFS_MAGIC), Some("tmpfs"));
        assert_eq!(fs_magic_name(OVERLAYFS_SUPER_MAGIC), Some("overlayfs"));
        assert_eq!(fs_magic_name(NFS_SUPER_MAGIC), Some("nfs"));
        assert_eq!(fs_magic_name(FUSE_SUPER_MAGIC), Some("fuse"));
        assert_eq!(fs_magic_name(SQUASHFS_MAGIC), Some("squashfs"));
        assert_eq!(fs_magic_name(ZFS_SUPER_MAGIC), Some("zfs"));
        assert_eq!(fs_magic_name(0xdead_beef), None);
        // COW_FS_TYPES 与映射表保持一致。
        let known: Vec<&str> = [
            XFS_SUPER_MAGIC,
            BTRFS_SUPER_MAGIC,
            BCACHEFS_SUPER_MAGIC,
            EXT234_SUPER_MAGIC,
            TMPFS_MAGIC,
            OVERLAYFS_SUPER_MAGIC,
            NFS_SUPER_MAGIC,
            FUSE_SUPER_MAGIC,
            SQUASHFS_MAGIC,
            ZFS_SUPER_MAGIC,
        ]
        .iter()
        .map(|&magic| fs_magic_name(magic).expect("已知 magic 必须有名称"))
        .collect();
        for cow in COW_FS_TYPES {
            assert!(known.contains(&cow), "{cow} 应在映射表中");
        }
    }

    #[test]
    fn sha1_hex_prefix_known_vector() {
        // sha1("hello") = aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d
        assert_eq!(sha1_hex_prefix(b"hello"), "aaf4c61ddcc5e8a2");
    }

    #[test]
    fn repo_id_is_deterministic_16_hex() {
        let id = repo_id(Path::new("/tmp"));
        assert_eq!(id.len(), 16);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(id, id.to_lowercase());
        assert_eq!(repo_id(Path::new("/tmp")), repo_id(Path::new("/tmp/./")));
        assert_ne!(repo_id(Path::new("/tmp")), repo_id(Path::new("/home")));
    }

    #[test]
    fn normalize_path_resolves_dot_dot_lexically() {
        assert_eq!(
            normalize_path(Path::new("/a/b/../c")),
            PathBuf::from("/a/c")
        );
        assert_eq!(normalize_path(Path::new("/a/./b/")), PathBuf::from("/a/b"));
        assert_eq!(normalize_path(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(normalize_path(Path::new("/")), PathBuf::from("/"));
        let cwd_child = normalize_path(Path::new("child/../child"));
        let expected = normalize_path(&to_absolute(Path::new("child")));
        assert_eq!(cwd_child, expected);
    }

    #[test]
    fn to_absolute_makes_relative_paths_absolute() {
        let abs = to_absolute(Path::new("some/rel"));
        assert!(abs.is_absolute());
        assert!(abs.ends_with("some/rel"));
        let passthrough = to_absolute(Path::new("/abs/path"));
        assert_eq!(passthrough, PathBuf::from("/abs/path"));
    }

    #[test]
    fn valid_worktree_names_pass() {
        for name in ["wt-1", "wt-42", "feature_branch", "a"] {
            ensure_valid_worktree_name(name).unwrap_or_else(|err| panic!("{name:?} 应合法: {err}"));
        }
    }

    #[test]
    fn invalid_worktree_names_rejected() {
        for name in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "wt-1/x",
            "  ",
            "../escape",
            "nul\0",
        ] {
            let err = ensure_valid_worktree_name(name)
                .err()
                .unwrap_or_else(|| panic!("{name:?} 应非法"));
            assert!(
                matches!(err, WtfsError::InvalidWorktreeName(_)),
                "{name:?}: {err:?}"
            );
        }
    }
}
