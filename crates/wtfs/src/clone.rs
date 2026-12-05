//! 源码树 reflink 克隆器（规格 §3.4 第 3 步）。
//!
//! [`clone_tree_and_stat`] 把模板干净检出树克隆到目标 worktree，并单遍采集
//! [`StatMeta`](crate::types::StatMeta)（供 [`crate::dirc::build_dirc_v2`]
//! 合成 index）：
//!
//! - **阶段 1（目录有序预建）**：收集全部条目的父目录与 gitlink 占位目录，
//!   去重后按路径字节序升序 `create_dir_all`——升序保证父目录先于子目录，
//!   并行阶段父目录 100% 就绪、零竞态；
//! - **阶段 2（rayon 并行克隆 + 单遍 stat 采集）**：
//!   - 常规/可执行文件：`ioctl(FICLONE)` reflink → `fchmod`（`0o755`/`0o644`）
//!     → `futimens` 锚定 [`FIXED_EPOCH_SECS`](crate::fs_ops::FIXED_EPOCH_SECS)
//!     → **最后** `fstat`（顺序关键：必须在 chmod 与 utimens 之后采集，保证
//!     ctime/mtime 与最终磁盘状态一致，避免后续修改导致 ctime 漂移触发重哈希）；
//!   - 符号链接：`readlink` + `symlink` 原样重建 → `utimensat(NOFOLLOW)` 锚定
//!     mtime（杜绝 symlink 触发 racily-clean）→ `lstat` 采集；
//!   - gitlink：阶段 1 已建好空占位目录，记 [`StatMeta::default`]。
//!
//! 路径全部按字节经 `OsStr` 转换（完整支持任意合法 POSIX 字节路径），并校验
//! 不含 `..` / 绝对路径分量以防路径穿越。

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use rayon::prelude::*;

use crate::error::{Result, WtfsError};
use crate::fs_ops;
use crate::types::{
    MODE_EXECUTABLE, MODE_GITLINK, MODE_REGULAR, MODE_SYMLINK, ManifestEntry, StatMeta,
};

/// 把模板树按清单克隆到目标树并单遍采集 stat。
///
/// `manifest` 中任一条目失败（含路径校验失败）即向上返回错误；调用方（worktree
/// 流水线）负责整体回滚。
pub fn clone_tree_and_stat(
    template_tree: &Path,
    dst_tree: &Path,
    manifest: &[ManifestEntry],
) -> Result<HashMap<Vec<u8>, StatMeta>> {
    // 路径穿越防护：任何 `..` / 绝对 / NUL / 空路径直接拒绝，先于一切写操作。
    for entry in manifest {
        validate_rel_path(&entry.path)?;
    }

    // ==== 阶段 1：目录顺序预建 ====
    let mut dirs: Vec<&[u8]> = Vec::new();
    for entry in manifest {
        if let Some(parent) = parent_dir(&entry.path) {
            dirs.push(parent);
        }
        if entry.mode == MODE_GITLINK {
            dirs.push(&entry.path);
        }
    }
    // 字节序升序：父目录必为子目录的真前缀，天然排在其前；去重后顺序创建。
    dirs.sort_unstable();
    dirs.dedup();
    for dir in &dirs {
        std::fs::create_dir_all(dst_tree.join(rel_os(dir)))?;
    }

    // ==== 阶段 2：rayon 并行克隆 + 单遍 stat 采集 ====
    manifest
        .par_iter()
        .map(|entry| {
            let meta = clone_entry_and_stat(template_tree, dst_tree, entry)?;
            Ok((entry.path.clone(), meta))
        })
        .collect::<Result<HashMap<_, _>>>()
}

/// 克隆单条目并采集 stat。
fn clone_entry_and_stat(
    template_tree: &Path,
    dst_tree: &Path,
    entry: &ManifestEntry,
) -> Result<StatMeta> {
    let rel = rel_os(&entry.path);
    let src_path = template_tree.join(rel);
    let dst_path = dst_tree.join(rel);
    match entry.mode {
        MODE_REGULAR | MODE_EXECUTABLE => {
            let src = File::open(&src_path)?;
            let dst = OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&dst_path)?;
            ficlone_mapped(&dst, &src, &entry.path)?;
            fs_ops::fchmod_mode(
                &dst,
                if entry.mode == MODE_EXECUTABLE {
                    0o755
                } else {
                    0o644
                },
            )?;
            // mtime 锚定固定历史纪元，从根源杜绝 racily-clean（facts §2.4）。
            fs_ops::set_fixed_mtime_fd(&dst)?;
            // 关键顺序：fstat 必须在 fchmod 与 futimens 之后，采集到的
            // ctime/mtime 才与最终磁盘状态完全一致。
            Ok(fs_ops::fstat_meta(&dst)?)
        }
        MODE_SYMLINK => {
            let target = std::fs::read_link(&src_path)?;
            std::os::unix::fs::symlink(&target, &dst_path)?;
            // utimensat(SYMLINK_NOFOLLOW)：锚定链接自身的 mtime。
            fs_ops::set_fixed_mtime_path(&dst_path)?;
            Ok(fs_ops::lstat_meta(&dst_path)?)
        }
        MODE_GITLINK => {
            // 阶段 1 已建好空占位目录；index 由 dirc 按 Git 规范全 0 + 0o160000 写出。
            Ok(StatMeta::default())
        }
        other => Err(WtfsError::InvalidManifest(format!(
            "克隆器不支持的 index mode: {other:o}（{:?}）",
            String::from_utf8_lossy(&entry.path)
        ))),
    }
}

/// 执行 `ioctl(FICLONE)` 并按 errno 归一到 [`WtfsError`] 语义变体。
fn ficlone_mapped(dst: &File, src: &File, path: &[u8]) -> Result<()> {
    fs_ops::ficlone(dst, src).map_err(|err| {
        let display = String::from_utf8_lossy(path).into_owned();
        match err {
            rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS | rustix::io::Errno::INVAL => {
                WtfsError::CowNotSupported(format!("{display}: {err}"))
            }
            rustix::io::Errno::XDEV => WtfsError::CrossDevice(format!("{display}: {err}")),
            other => WtfsError::Io(std::io::Error::from(other)),
        }
    })
}

/// 相对路径字节转 [`OsStr`]（任意合法 POSIX 字节路径均支持）。
fn rel_os(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

/// 条目路径的父目录字节（无父目录时为 `None`）。
fn parent_dir(path: &[u8]) -> Option<&[u8]> {
    path.iter()
        .rposition(|&b| b == b'/')
        .map(|pos| &path[..pos])
}

/// 校验清单相对路径：非空、不含 NUL、非绝对路径、不含 `..`/`.` 分量
/// （防路径穿越逃出目标树）。
fn validate_rel_path(bytes: &[u8]) -> Result<()> {
    let display = String::from_utf8_lossy(bytes);
    if bytes.is_empty() {
        return Err(WtfsError::InvalidManifest("manifest 条目路径为空".into()));
    }
    if bytes.contains(&0) {
        return Err(WtfsError::InvalidManifest(format!(
            "manifest 条目路径含 NUL 字节: {display:?}"
        )));
    }
    for component in Path::new(OsStr::from_bytes(bytes)).components() {
        if !matches!(component, Component::Normal(_)) {
            // RootDir/ParentDir/CurDir 一律拒绝（`..`、绝对路径、`.` 分量）。
            return Err(WtfsError::InvalidManifest(format!(
                "manifest 条目路径含非法分量（{component:?}）: {display:?}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dirc;
    use crate::git::{self, DEFAULT_GIT_TIMEOUT};
    use crate::types::MODE_GITLINK;
    use std::path::PathBuf;

    fn entry(path: &str, mode: u32) -> ManifestEntry {
        ManifestEntry {
            path: path.as_bytes().to_vec(),
            mode,
            sha1: [1; 20],
        }
    }

    fn sorted(mut entries: Vec<ManifestEntry>) -> Vec<ManifestEntry> {
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        entries
    }

    /// 在当前工作区（XFS）建临时目录——/tmp 是 tmpfs 不支持 FICLONE。
    fn xfs_tempdir(prefix: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(".")
            .unwrap()
    }

    #[test]
    fn clones_regular_exec_symlink_gitlink_with_fixed_epoch_stat() {
        let dir = xfs_tempdir("wtfs-clone-basic-");
        let template = dir.path().join("template");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(template.join("dir")).unwrap();
        std::fs::write(template.join("dir/file.txt"), b"data\n").unwrap();
        std::fs::write(template.join("dir/run.sh"), b"#!/bin/sh\necho hi\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            template.join("dir/run.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("file.txt", template.join("dir/link")).unwrap();
        std::fs::create_dir(template.join("sub")).unwrap(); // gitlink 占位源

        let manifest = sorted(vec![
            entry("dir/file.txt", MODE_REGULAR),
            entry("dir/run.sh", MODE_EXECUTABLE),
            entry("dir/link", MODE_SYMLINK),
            entry("sub", MODE_GITLINK),
        ]);
        let stats = clone_tree_and_stat(&template, &dst, &manifest).unwrap();
        assert_eq!(stats.len(), manifest.len());

        // 内容与权限。
        assert_eq!(std::fs::read(dst.join("dir/file.txt")).unwrap(), b"data\n");
        assert_eq!(
            fs_ops::lstat_meta(&dst.join("dir/file.txt")).unwrap().mode,
            MODE_REGULAR,
            "普通文件必须 0o644"
        );
        assert_eq!(
            fs_ops::lstat_meta(&dst.join("dir/run.sh")).unwrap().mode,
            MODE_EXECUTABLE,
            "可执行文件必须 0o755"
        );
        assert_eq!(
            std::fs::read_link(dst.join("dir/link")).unwrap(),
            PathBuf::from("file.txt")
        );
        assert!(dst.join("sub").is_dir(), "gitlink 占位目录必须存在");

        // stat 对齐：固定纪元 mtime（纳秒 0）、size、类型位。
        let file_meta = &stats[&b"dir/file.txt".to_vec()];
        assert_eq!(file_meta.mtime_s, fs_ops::FIXED_EPOCH_SECS as u32);
        assert_eq!(file_meta.mtime_ns, 0);
        assert_eq!(file_meta.size, 5);
        assert_eq!(file_meta.mode, MODE_REGULAR);
        let link_meta = &stats[&b"dir/link".to_vec()];
        assert_eq!(link_meta.mode & 0o170000, 0o120000);
        assert_eq!(
            link_meta.size,
            b"file.txt".len() as u32,
            "symlink size = 目标长度"
        );
        assert_eq!(link_meta.mtime_s, fs_ops::FIXED_EPOCH_SECS as u32);
        let exec_meta = &stats[&b"dir/run.sh".to_vec()];
        assert_eq!(exec_meta.mode, MODE_EXECUTABLE);
        assert_eq!(exec_meta.size, b"#!/bin/sh\necho hi\n".len() as u32);
        assert_eq!(stats[&b"sub".to_vec()], StatMeta::default());

        // reflink 而非硬链接：inode 必须不同，且源未被动过。
        let src_meta = fs_ops::lstat_meta(&template.join("dir/file.txt")).unwrap();
        assert_ne!(src_meta.ino, file_meta.ino);
        assert_eq!(
            std::fs::read(template.join("dir/file.txt")).unwrap(),
            b"data\n",
            "源模板文件不得被污染"
        );
    }

    #[test]
    fn precreates_all_parent_dirs_in_order() {
        let dir = xfs_tempdir("wtfs-clone-dirs-");
        let template = dir.path().join("template");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(template.join("a/b/c")).unwrap();
        std::fs::write(template.join("a/b/c/deep.txt"), b"x").unwrap();

        let manifest = vec![entry("a/b/c/deep.txt", MODE_REGULAR)];
        clone_tree_and_stat(&template, &dst, &manifest).unwrap();
        assert!(dst.join("a").is_dir());
        assert!(dst.join("a/b").is_dir());
        assert!(dst.join("a/b/c").is_dir());
        assert_eq!(std::fs::read(dst.join("a/b/c/deep.txt")).unwrap(), b"x");
    }

    #[test]
    fn rejects_traversal_absolute_and_empty_paths_before_writes() {
        let dir = xfs_tempdir("wtfs-clone-traversal-");
        let template = dir.path().join("template");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&template).unwrap();
        std::fs::write(template.join("f.txt"), b"x").unwrap();

        for bad in ["../escape.txt", "a/../b.txt", "/abs.txt", "", "nul\0"] {
            let manifest = vec![entry(bad, MODE_REGULAR)];
            let err = clone_tree_and_stat(&template, &dst, &manifest).unwrap_err();
            assert!(
                matches!(err, WtfsError::InvalidManifest(_)),
                "{bad:?} 应报 InvalidManifest: {err:?}"
            );
        }
        assert!(!dst.exists(), "校验必须先于一切写操作");
    }

    #[test]
    fn errors_when_dst_already_exists() {
        let dir = xfs_tempdir("wtfs-clone-exists-");
        let template = dir.path().join("template");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&template).unwrap();
        std::fs::write(template.join("f.txt"), b"src").unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("f.txt"), b"occupied").unwrap();

        let manifest = vec![entry("f.txt", MODE_REGULAR)];
        let err = clone_tree_and_stat(&template, &dst, &manifest).unwrap_err();
        assert!(
            matches!(err, WtfsError::Io(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists),
            "create_new 语义必须拒绝覆写: {err:?}"
        );
        assert_eq!(std::fs::read(dst.join("f.txt")).unwrap(), b"occupied");
    }

    #[test]
    fn cross_mount_clone_maps_to_cow_or_cross_device_error() {
        // 模板在 XFS、目标在 /tmp（tmpfs）：FICLONE 必然失败且错误应映射为
        // CowNotSupported / CrossDevice（跨 superblock 通常 EXDEV）。
        let dir = xfs_tempdir("wtfs-clone-xdev-src-");
        let dst_dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        // 仅当两侧确属不同设备时才断言（保证测试可移植）。
        if fs_ops::device_id(dir.path()).unwrap() == fs_ops::device_id(dst_dir.path()).unwrap() {
            return;
        }
        let template = dir.path().join("template");
        std::fs::create_dir_all(&template).unwrap();
        std::fs::write(template.join("f.txt"), b"payload").unwrap();

        let manifest = vec![entry("f.txt", MODE_REGULAR)];
        let err = clone_tree_and_stat(&template, dst_dir.path(), &manifest).unwrap_err();
        assert!(
            matches!(
                err,
                WtfsError::CowNotSupported(_) | WtfsError::CrossDevice(_)
            ),
            "实际: {err:?}"
        );
    }

    /// 解析 `git ls-tree -r -z HEAD` 为 ManifestEntry 列表（测试专用）。
    fn parse_ls_tree_z(raw: &[u8]) -> Vec<ManifestEntry> {
        fn hex_val(b: u8) -> u8 {
            match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                _ => panic!("非法 hex 字节: {b}"),
            }
        }
        let mut entries = Vec::new();
        for record in raw.split(|&b| b == 0) {
            if record.is_empty() {
                continue;
            }
            let tab = record
                .iter()
                .position(|&b| b == b'\t')
                .expect("ls-tree 记录应含 TAB");
            let (meta, path) = record.split_at(tab);
            let mut fields = meta.split(|&b| b == b' ');
            let mode = fields.next().expect("mode");
            let sha_hex = fields.next_back().expect("sha");
            entries.push(ManifestEntry {
                path: path[1..].to_vec(),
                mode: u32::from_str_radix(String::from_utf8_lossy(mode).as_ref(), 8).unwrap(),
                sha1: {
                    let mut sha = [0u8; 20];
                    for (i, byte) in sha.iter_mut().enumerate() {
                        *byte = (hex_val(sha_hex[2 * i]) << 4) | hex_val(sha_hex[2 * i + 1]);
                    }
                    sha
                },
            });
        }
        entries
    }

    fn hex20(bytes: &[u8; 20]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// 端到端：真实 git 仓 + `--no-checkout` worktree + 合成 index =
    /// 零重哈希、零 racily-clean、修改/删除/新增/重命名/提交全链路正常。
    #[test]
    fn real_git_worktree_zero_rehash_end_to_end() {
        let dir = xfs_tempdir("wtfs-clone-git-e2e-");
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();

        // 源内容：常规、可执行、符号链接、空文件、嵌套子目录文件。
        std::fs::write(repo.join("regular.txt"), b"hello wtfs\n").unwrap();
        std::fs::write(repo.join("empty.txt"), b"").unwrap();
        std::fs::create_dir_all(repo.join("nested/dir")).unwrap();
        std::fs::write(repo.join("nested/dir/script.sh"), b"#!/bin/sh\necho hi\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            repo.join("nested/dir/script.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("regular.txt", repo.join("link.lnk")).unwrap();

        git::git_run(
            &["init", "-q", "-b", "main", repo.to_str().unwrap()],
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        let identity = &[
            "-c",
            "user.email=wtfs-test@example.invalid",
            "-c",
            "user.name=wtfs-test",
        ];
        git::git_run(
            &[identity.as_slice(), &["add", "-A"]].concat(),
            Some(&repo),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        git::git_run(
            &[identity.as_slice(), &["commit", "-q", "-m", "init"]].concat(),
            Some(&repo),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();

        // 模板清单：ls-tree -r -z 后按 index 字节序重排。
        let raw = git::git_output_bytes(
            &["ls-tree", "-r", "-z", "HEAD"],
            Some(&repo),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        let mut manifest = parse_ls_tree_z(&raw);
        assert_eq!(manifest.len(), 4, "4 个跟踪文件");
        manifest.sort_by(|a, b| a.path.cmp(&b.path));
        assert!(
            manifest.windows(2).all(|w| w[0].path < w[1].path),
            "清单必须严格递增"
        );

        // --no-checkout 注册 worktree（工作区与 index 均为空）。
        let wt = dir.path().join("wt");
        git::git_run(
            &[
                "worktree",
                "add",
                "--no-checkout",
                "--detach",
                wt.to_str().unwrap(),
                "HEAD",
            ],
            Some(&repo),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();

        // 解析 `<wt>/.git` 指针得到该 worktree 的 gitdir。
        let pointer = std::fs::read_to_string(wt.join(".git")).unwrap();
        let gitdir_raw = pointer
            .trim()
            .strip_prefix("gitdir: ")
            .expect("worktree .git 指针文件");
        let wt_gitdir = {
            let raw = PathBuf::from(gitdir_raw);
            if raw.is_absolute() { raw } else { wt.join(raw) }
        };
        assert!(wt_gitdir.is_dir());

        // 克隆 + 合成 index + 原子直写。
        let stats = clone_tree_and_stat(&repo, &wt, &manifest).unwrap();
        let dirc_bytes = dirc::build_dirc_v2(&manifest, &stats).unwrap();
        dirc::write_index_atomic(&wt_gitdir, &dirc_bytes).unwrap();

        // 零差异：diff-files 与 status 均为空。
        let diff = git::git_output(&["diff-files"], Some(&wt), DEFAULT_GIT_TIMEOUT).unwrap();
        assert!(diff.is_empty(), "diff-files 应为空: {diff:?}");
        let status =
            git::git_output(&["status", "--porcelain"], Some(&wt), DEFAULT_GIT_TIMEOUT).unwrap();
        assert!(status.is_empty(), "status --porcelain 应为空: {status:?}");

        // index 条目内容逐条对齐（mode/sha/stage/路径）。
        let expected_ls: Vec<String> = manifest
            .iter()
            .map(|e| {
                format!(
                    "{:06o} {} 0\t{}",
                    e.mode,
                    hex20(&e.sha1),
                    String::from_utf8_lossy(&e.path)
                )
            })
            .collect();
        let actual_ls =
            git::git_output(&["ls-files", "-s"], Some(&wt), DEFAULT_GIT_TIMEOUT).unwrap();
        assert_eq!(actual_ls, expected_ls.join("\n"));

        // update-index --refresh 退出码 0 且 index 字节与 mtime 均未变化
        // （100% stat 对齐、零 racily-clean、零 rehash 的最强信号）。
        let index_path = wt_gitdir.join("index");
        let before_bytes = std::fs::read(&index_path).unwrap();
        let before_mtime = std::fs::metadata(&index_path).unwrap().modified().unwrap();
        git::git_output(
            &["update-index", "--refresh"],
            Some(&wt),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&index_path).unwrap(),
            before_bytes,
            "refresh 不应改写 index 字节"
        );
        assert_eq!(
            std::fs::metadata(&index_path).unwrap().modified().unwrap(),
            before_mtime,
            "refresh 不应改写 index mtime"
        );

        // 修改/删除/新增/重命名全链路（porcelain 首列前的空格不可被 trim 掉，
        // 故用原始字节输出断言）。
        let porcelain = |wt: &Path| -> String {
            String::from_utf8_lossy(
                &git::git_output_bytes(&["status", "--porcelain"], Some(wt), DEFAULT_GIT_TIMEOUT)
                    .unwrap(),
            )
            .into_owned()
        };
        std::fs::write(wt.join("regular.txt"), b"hello wtfs\nmodified\n").unwrap();
        let status = porcelain(&wt);
        assert!(status.contains(" M regular.txt"), "实际: {status:?}");
        std::fs::write(wt.join("regular.txt"), b"hello wtfs\n").unwrap();

        std::fs::remove_file(wt.join("empty.txt")).unwrap();
        let status = porcelain(&wt);
        assert!(status.contains(" D empty.txt"), "实际: {status:?}");
        std::fs::write(wt.join("empty.txt"), b"").unwrap();

        std::fs::write(wt.join("untracked.txt"), b"new\n").unwrap();
        let status = porcelain(&wt);
        assert!(status.contains("?? untracked.txt"), "实际: {status:?}");
        std::fs::remove_file(wt.join("untracked.txt")).unwrap();

        git::git_run(
            &["mv", "regular.txt", "renamed.txt"],
            Some(&wt),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        let status = porcelain(&wt);
        assert!(
            status.contains("regular.txt -> renamed.txt"),
            "重命名应被识别: {status:?}"
        );

        // 提交链路正常（reset 回滚重命名后再真实提交一次修改）。
        git::git_run(
            &["reset", "--hard", "-q", "HEAD"],
            Some(&wt),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        std::fs::write(wt.join("regular.txt"), b"hello wtfs\ncommitted\n").unwrap();
        git::git_run(
            &[identity.as_slice(), &["add", "-A"]].concat(),
            Some(&wt),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        git::git_run(
            &[identity.as_slice(), &["commit", "-q", "-m", "wt commit"]].concat(),
            Some(&wt),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        let head = git::git_output(&["rev-parse", "HEAD"], Some(&wt), DEFAULT_GIT_TIMEOUT).unwrap();
        assert_eq!(head.len(), 40);

        // 源模板文件完全未被污染（CoW 隔离）。
        assert_eq!(
            std::fs::read(repo.join("regular.txt")).unwrap(),
            b"hello wtfs\n"
        );
        assert_eq!(std::fs::read(repo.join("empty.txt")).unwrap(), b"");
        assert_eq!(
            std::fs::read_link(repo.join("link.lnk")).unwrap(),
            PathBuf::from("regular.txt")
        );
        assert_eq!(
            fs_ops::lstat_meta(&repo.join("nested/dir/script.sh"))
                .unwrap()
                .mode,
            MODE_EXECUTABLE
        );
        assert!(
            !wt_gitdir.join("index.lock").exists(),
            "index.lock 不得残留"
        );
    }
}
