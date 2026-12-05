//! CoW 能力探测与同盘 `store_root` 决策（规格 §3.2）。
//!
//! `wtfs detect` 全链路只读：解析主仓根 → 校验 git / `.tower` 工作区 /
//! object-format → 决策 `store_root`（分离 `.git` 跨盘时自动回退
//! `<repo>/.tower/.wtfs/`，规格 §2.1）→ 在同设备的**已存在**目录内即建即删地
//! 跑一次真实 4KiB `ioctl(FICLONE)` 探针，按 errno 映射 `reason` 原因码。
//! 全程绝不创建 `.tower/` 或任何新目录，避免在无权/未初始化仓库留下痕迹。

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Result, WtfsError};
use crate::fs_ops;
use crate::git;
use crate::types::{DetectReport, PROBE_DIR};

/// 探针临时文件的进程内唯一序号。
static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 解析同盘 `store_root`（规格 §2.1）。
///
/// - 显式传入 `explicit` 时直接 [`fs_ops::to_absolute`] 返回（同盘校验由调用方
///   在 detect 第 7 步完成）；
/// - 默认 `<git_common_dir>/wtfs/`（常规仓库即 `<repo>/.git/wtfs/`，天然与仓库
///   同盘且不污染工作区）；
/// - 跨盘检测：比较 `git_common_dir` 与目标 worktree 所在分区（`<main_root>/.tower`
///   存在时取其 `device_id`，否则取 `main_root` 的）——`st_dev` 不同（如
///   `--separate-git-dir` 落在另一块盘）时自动回退 `<main_root>/.tower/.wtfs/`，
///   确保与 `<main_root>/.tower/worktrees/` 100% 同分区，根除 FICLONE 的 `EXDEV`。
pub fn resolve_store_root(
    main_root: &Path,
    git_common_dir: &Path,
    explicit: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(explicit) = explicit {
        return Ok(fs_ops::to_absolute(explicit));
    }
    let default = git_common_dir.join("wtfs");
    let anchor = if main_root.join(".tower").exists() {
        main_root.join(".tower")
    } else {
        main_root.to_path_buf()
    };
    let cross_device = match (
        fs_ops::device_id(&anchor),
        fs_ops::device_id(git_common_dir),
    ) {
        (Ok(anchor_dev), Ok(store_dev)) => anchor_dev != store_dev,
        // 设备号不可得（极端文件系统状态）：保守按跨盘处理，回退路径必然与
        // <main_root>/.tower/worktrees 同盘（它是 main_root 的子目录）。
        _ => true,
    };
    if cross_device {
        Ok(main_root.join(".tower").join(".wtfs"))
    } else {
        Ok(default)
    }
}

/// 探针临时文件的 Drop 清理守卫：无论成败都不留任何残留文件。
struct ProbeFileCleanup {
    src: PathBuf,
    dst: PathBuf,
}

impl Drop for ProbeFileCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.src);
        let _ = std::fs::remove_file(&self.dst);
    }
}

/// 在 `probe_dir`（必须已存在）内执行真实的同盘 4096 字节 `FICLONE` 探针。
///
/// 创建含 pid + 原子序号的唯一临时源/目标文件（源写入 4096 字节非零数据），
/// 调用 [`fs_ops::ficlone`] 后由 Drop 守卫立即删除两个临时文件。错误精确映射：
/// `EOPNOTSUPP`/`ENOSYS`/`EINVAL` → [`WtfsError::CowNotSupported`]；
/// `EXDEV` → [`WtfsError::CrossDevice`]；其余 I/O 错误原样返回
/// （含目录不存在时的 `NotFound`——本函数不建目录，保持 detect 只读语义）。
pub fn probe_ficlone(probe_dir: &Path) -> Result<()> {
    let unique = format!(
        "{}-{}",
        std::process::id(),
        PROBE_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let cleanup = ProbeFileCleanup {
        src: probe_dir.join(format!(".wtfs-probe-src-{unique}")),
        dst: probe_dir.join(format!(".wtfs-probe-dst-{unique}")),
    };
    {
        let mut src = File::create(&cleanup.src)?;
        src.write_all(&[0x5Au8; 4096])?;
    }
    let dst = File::create(&cleanup.dst)?;
    let src = File::open(&cleanup.src)?;
    match fs_ops::ficlone(&dst, &src) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS | rustix::io::Errno::INVAL) => {
            Err(WtfsError::CowNotSupported(format!(
                "ioctl(FICLONE) 探针不受该文件系统支持: {}",
                probe_dir.display()
            )))
        }
        Err(rustix::io::Errno::XDEV) => Err(WtfsError::CrossDevice(format!(
            "FICLONE 探针源与目标跨设备: {}",
            probe_dir.display()
        ))),
        Err(err) => Err(WtfsError::Io(io::Error::from(err))),
    }
}

/// `stat` 给定路径；不存在时沿父目录向上找最近存在的祖先目录再 `stat`
/// （用于校验尚不存在的显式 `--store-root` 落点所在分区）。
fn nearest_existing_device(path: &Path) -> io::Result<u64> {
    let mut current = path;
    loop {
        match fs_ops::device_id(current) {
            Ok(dev) => return Ok(dev),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "路径无已存在的祖先目录",
                ));
            }
        }
    }
}

/// `wtfs detect`：只读探测当前仓库的 CoW 可用性并组装 [`DetectReport`]。
///
/// 校验链路（任一步失败立即返回 `supported: false` + 对应 `reason` 码）：
/// 1. 解析 cwd（显式 `--repo` 转绝对路径，否则 `current_dir()`）→
///    `"repo-path-not-found"`；
/// 2. [`git::preflight_git`] 失败 → `"git-not-found"`；
/// 3. [`git::main_repo_root`] 失败 → `"not-a-git-repo"`；
/// 4. 填充 `repo_root` / `repo_id` / `git_common_dir` / `tower_dir` /
///    `mount_point`（`<tower_dir>/worktrees`，对齐 Windows `master` 契约）/
///    `store_root` / `fs_type`；
/// 5. `<main_root>/.tower/comms` 与 `.tower/worktrees` 均不存在 →
///    `"tower-workspace-missing"`（严禁创建 `.tower/`，保持只读语义）；
/// 6. object-format：`sha256` → `"sha256-not-supported"`；其余非 `sha1` →
///    `"unsupported-object-format"`；
/// 7. 显式 `--store-root` 时校验其（最近存在祖先目录的）`device_id` 与
///    `tower_dir` 一致，不一致 → `"cross-device-store"`；stat 失败（不可搜索
///    祖先目录等）同样保守失败：权限不足 → `"probe-permission-denied"`，
///    其余无法确认同盘 → `"cross-device-store"`，绝不静默放行；
/// 8. 同盘真实 FICLONE 探针：优先 `<store_root>/probe/`；`store_root` 尚不存在
///    时改在同设备的已存在目录（`tower_dir` / `git_common_dir`）内即建即删，
///    避免留下多余空目录；目标目录无写权限 → `"probe-permission-denied"`，
///    其余意外 I/O 失败 → `"probe-failed"`；
/// 9. 探针成功 → `supported: true, reason: None`；`CowNotSupported` →
///    `"cow-not-supported"`；`CrossDevice` → `"cross-device-store"`。
pub fn detect(repo: Option<&Path>, explicit_store_root: Option<&Path>) -> DetectReport {
    let mut report = DetectReport {
        supported: false,
        reason: None,
        repo_root: None,
        repo_id: None,
        pipe_name: None,
        git_common_dir: None,
        tower_dir: None,
        store_root: None,
        mount_point: None,
        fs_type: None,
        version: env!("CARGO_PKG_VERSION").to_string(),
    };

    // 1. 解析 cwd。
    let cwd = match repo.map(fs_ops::to_absolute) {
        Some(path) => path,
        None => match std::env::current_dir() {
            Ok(dir) => dir,
            Err(_) => {
                report.reason = Some("repo-path-not-found".into());
                return report;
            }
        },
    };
    if !cwd.is_dir() {
        report.reason = Some("repo-path-not-found".into());
        return report;
    }

    // 2. git 可执行文件存在性。
    if git::preflight_git().is_err() {
        report.reason = Some("git-not-found".into());
        return report;
    }

    // 3. 归一到主仓根（兼容子目录 / linked worktree 内调用）。
    let layout = match git::main_repo_root(&cwd) {
        Ok(layout) => layout,
        Err(_) => {
            report.reason = Some("not-a-git-repo".into());
            return report;
        }
    };
    let main_root = layout.main_root;
    let git_common_dir = layout.git_common_dir;

    // 4. 填充契约字段。
    let tower_dir = main_root.join(".tower");
    let store_root = resolve_store_root(&main_root, &git_common_dir, explicit_store_root)
        .unwrap_or_else(|_| main_root.join(".tower").join(".wtfs"));
    report.repo_root = Some(main_root.clone());
    report.repo_id = Some(fs_ops::repo_id(&main_root));
    report.git_common_dir = Some(git_common_dir.clone());
    report.tower_dir = Some(tower_dir.clone());
    report.mount_point = Some(tower_dir.join("worktrees"));
    report.store_root = Some(store_root.clone());
    report.fs_type = fs_ops::fs_type_name(&main_root);

    // 5. tower 工作区存在性（只读检查，绝不创建）。
    if !tower_dir.join("comms").is_dir() && !tower_dir.join("worktrees").is_dir() {
        report.reason = Some("tower-workspace-missing".into());
        return report;
    }

    // 6. 仓库哈希算法。
    match git::object_format(&main_root) {
        Ok(format) if format == "sha1" => {}
        Ok(format) if format == "sha256" => {
            report.reason = Some("sha256-not-supported".into());
            return report;
        }
        _ => {
            report.reason = Some("unsupported-object-format".into());
            return report;
        }
    }

    // 7. 显式 --store-root 的同盘校验（默认路径已由 resolve_store_root 保证同盘）。
    //    stat 失败（不可搜索祖先目录等）时保守失败，绝不静默放行。
    if explicit_store_root.is_some() {
        match (
            nearest_existing_device(&store_root),
            fs_ops::device_id(&tower_dir),
        ) {
            (Ok(store_dev), Ok(tower_dev)) => {
                if store_dev != tower_dev {
                    report.reason = Some("cross-device-store".into());
                    return report;
                }
            }
            (Err(err), _) | (_, Err(err)) if err.kind() == io::ErrorKind::PermissionDenied => {
                report.reason = Some("probe-permission-denied".into());
                return report;
            }
            (Err(_), _) | (_, Err(_)) => {
                // 无法确认同盘（设备号不可得）：保守按跨盘拒绝。
                report.reason = Some("cross-device-store".into());
                return report;
            }
        }
    }

    // 8. 同盘真实 FICLONE 探针（只使用已存在的目录，绝不留空目录）。
    let probe_dir = if store_root.join(PROBE_DIR).is_dir() {
        store_root.join(PROBE_DIR)
    } else if store_root.is_dir() {
        store_root.clone()
    } else if tower_dir.is_dir() {
        tower_dir.clone()
    } else {
        git_common_dir.clone()
    };
    match probe_ficlone(&probe_dir) {
        Ok(()) => {
            report.supported = true;
            report.reason = None;
        }
        Err(WtfsError::CowNotSupported(_)) => {
            report.reason = Some("cow-not-supported".into());
        }
        Err(WtfsError::CrossDevice(_)) => {
            report.reason = Some("cross-device-store".into());
        }
        Err(WtfsError::Io(err)) if err.kind() == io::ErrorKind::PermissionDenied => {
            report.reason = Some("probe-permission-denied".into());
        }
        Err(_) => {
            report.reason = Some("probe-failed".into());
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// XFS（支持 FICLONE）测试临时根：workspace 的 `target/test-tmp`
    /// （`/tmp` 是 tmpfs 不支持 FICLONE；TempDir 自动清理，不污染仓库根）。
    /// `normalize_path` 消除 `../..`，与 git 输出的规范化路径保持一致。
    fn cow_test_root() -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        std::fs::create_dir_all(&root).unwrap();
        fs_ops::normalize_path(&root)
    }

    fn cow_tempdir(label: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("wtfs-probe-{label}-"))
            .tempdir_in(cow_test_root())
            .unwrap()
    }

    fn git_run(args: &[&str], cwd: Option<&Path>) {
        git::git_run(args, cwd, git::DEFAULT_GIT_TIMEOUT).unwrap();
    }

    fn commit_all(repo: &Path) {
        git_run(&["add", "-A"], Some(repo));
        git_run(
            &[
                "-c",
                "user.email=wtfs-test@example.invalid",
                "-c",
                "user.name=wtfs-test",
                "commit",
                "-q",
                "-m",
                "init",
            ],
            Some(repo),
        );
    }

    /// 最小测试仓库（sha1），`with_tower` 控制是否建 `.tower/comms`。
    fn init_repo(dir: &Path, name: &str, with_tower: bool) -> PathBuf {
        let repo = dir.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        git_run(&["init", "-q", "-b", "main", repo.to_str().unwrap()], None);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        commit_all(&repo);
        if with_tower {
            std::fs::create_dir_all(repo.join(".tower/comms")).unwrap();
        }
        repo
    }

    /// 建一个 `--separate-git-dir` 仓库（gitdir 落在 `sep_base` 下）。
    fn init_repo_with_separate_gitdir(dir: &Path, sep_base: &Path) -> PathBuf {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let sep = sep_base.join("proj.git");
        std::fs::create_dir_all(sep.parent().unwrap()).unwrap();
        git_run(
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--separate-git-dir",
                sep.to_str().unwrap(),
                repo.to_str().unwrap(),
            ],
            None,
        );
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        commit_all(&repo);
        std::fs::create_dir_all(repo.join(".tower/comms")).unwrap();
        repo
    }

    #[test]
    fn probe_ficlone_leaves_no_residue_on_any_fs() {
        // CoW 文件系统（XFS/Btrfs）上成功；非 CoW 文件系统（ext4 等）上确定性
        // 返回 CowNotSupported——两者皆合法，核心断言是不留任何残留文件。
        let dir = cow_tempdir("ficlone-any-fs");
        match probe_ficlone(dir.path()) {
            Ok(()) => {}
            Err(WtfsError::CowNotSupported(_)) => {}
            Err(other) => panic!("意外错误: {other:?}"),
        }
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "探针不得留下任何残留文件"
        );
    }

    #[test]
    fn probe_ficlone_maps_tmpfs_to_cow_not_supported() {
        let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        if fs_ops::fs_type_name(dir.path()).as_deref() != Some("tmpfs") {
            return; // 环境非 tmpfs 时无从验证，跳过（可移植性）。
        }
        let err = probe_ficlone(dir.path()).unwrap_err();
        assert!(
            matches!(err, WtfsError::CowNotSupported(_)),
            "实际: {err:?}"
        );
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[test]
    fn probe_ficlone_requires_existing_dir() {
        let dir = cow_tempdir("ficlone-missing");
        let missing = dir.path().join("no-such-dir");
        let err = probe_ficlone(&missing).unwrap_err();
        assert!(matches!(err, WtfsError::Io(_)), "实际: {err:?}");
        assert!(!missing.exists(), "探针不得自动创建目录");
    }

    #[test]
    fn resolve_store_root_default_same_device() {
        let dir = cow_tempdir("store-default");
        let main = dir.path().join("repo");
        let common = main.join(".git");
        std::fs::create_dir_all(&common).unwrap();
        assert_eq!(
            resolve_store_root(&main, &common, None).unwrap(),
            common.join("wtfs")
        );
        // .tower 存在时以其 device 为参照：同盘仍走默认路径。
        std::fs::create_dir_all(main.join(".tower")).unwrap();
        assert_eq!(
            resolve_store_root(&main, &common, None).unwrap(),
            common.join("wtfs")
        );
    }

    #[test]
    fn resolve_store_root_cross_device_falls_back_to_tower() {
        let host = cow_tempdir("store-cross");
        let sep = tempfile::tempdir_in(std::env::temp_dir()).unwrap(); // /tmp 通常为 tmpfs
        if fs_ops::device_id(host.path()).unwrap() == fs_ops::device_id(sep.path()).unwrap() {
            return; // 环境同盘时无从验证（可移植性）。
        }
        let main = host.path().join("repo");
        let common = sep.path().join("proj.git");
        std::fs::create_dir_all(&common).unwrap();
        // .tower 不存在：anchor 取 main_root；存在：anchor 取 .tower——均应回退。
        assert_eq!(
            resolve_store_root(&main, &common, None).unwrap(),
            main.join(".tower").join(".wtfs")
        );
        std::fs::create_dir_all(main.join(".tower")).unwrap();
        assert_eq!(
            resolve_store_root(&main, &common, None).unwrap(),
            main.join(".tower").join(".wtfs")
        );
    }

    #[test]
    fn resolve_store_root_explicit_passthrough() {
        let dir = cow_tempdir("store-explicit");
        let explicit = dir.path().join("custom");
        assert_eq!(
            resolve_store_root(dir.path(), dir.path(), Some(&explicit)).unwrap(),
            explicit
        );
        // 相对路径按进程 cwd 转绝对。
        let rel = Path::new("rel-store");
        assert_eq!(
            resolve_store_root(dir.path(), dir.path(), Some(rel)).unwrap(),
            fs_ops::to_absolute(rel)
        );
    }

    #[test]
    fn detect_reports_full_contract_on_cow_fs() {
        let dir = cow_tempdir("detect-ok");
        let repo = init_repo(dir.path(), "repo", true);
        let report = detect(Some(&repo), None);
        assert_eq!(report.pipe_name, None);
        assert_eq!(report.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(report.repo_root, Some(fs_ops::normalize_path(&repo)));
        assert_eq!(report.repo_id, Some(fs_ops::repo_id(&repo)));
        assert_eq!(
            report.git_common_dir,
            Some(fs_ops::normalize_path(&repo.join(".git")))
        );
        assert_eq!(report.tower_dir, Some(repo.join(".tower")));
        assert_eq!(
            report.mount_point,
            Some(repo.join(".tower").join("worktrees"))
        );
        assert_eq!(report.store_root, Some(repo.join(".git").join("wtfs")));
        assert_eq!(report.fs_type, fs_ops::fs_type_name(&repo));
        // CoW 文件系统上必须真实支持；其余文件系统（ext4 等）诚实报不支持。
        let cow = fs_ops::fs_type_name(&repo)
            .map(|fs| fs_ops::COW_FS_TYPES.contains(&fs.as_str()))
            .unwrap_or(false);
        assert_eq!(
            report.supported, cow,
            "reason={:?} fs_type={:?}",
            report.reason, report.fs_type
        );
        if cow {
            assert_eq!(report.reason, None);
        } else {
            assert_eq!(report.reason.as_deref(), Some("cow-not-supported"));
        }
        // 只读语义：store 根与探针文件都不残留。
        assert!(!repo.join(".git/wtfs").exists());
    }

    #[test]
    fn detect_on_tmpfs_reports_cow_not_supported() {
        let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        if fs_ops::fs_type_name(dir.path()).as_deref() != Some("tmpfs") {
            return; // 环境非 tmpfs 时跳过（可移植性）。
        }
        let repo = init_repo(dir.path(), "repo", true);
        let report = detect(Some(&repo), None);
        assert!(!report.supported);
        assert_eq!(report.reason.as_deref(), Some("cow-not-supported"));
        // 默认 store_root 指向 .git/wtfs 且未被创建；探针零残留。
        assert_eq!(report.store_root, Some(repo.join(".git").join("wtfs")));
        assert!(!repo.join(".git/wtfs").exists());
        assert_eq!(
            std::fs::read_dir(repo.join(".tower")).unwrap().count(),
            1,
            ".tower 下应只有 comms，无探针残留"
        );
    }

    #[test]
    fn detect_without_tower_workspace_is_read_only() {
        let dir = cow_tempdir("detect-no-tower");
        let repo = init_repo(dir.path(), "repo", false);
        let report = detect(Some(&repo), None);
        assert!(!report.supported);
        assert_eq!(report.reason.as_deref(), Some("tower-workspace-missing"));
        // 字段已在失败前填充（对齐 §3.2 输出契约）。
        assert_eq!(report.repo_root, Some(fs_ops::normalize_path(&repo)));
        assert!(report.store_root.is_some());
        assert!(report.mount_point.is_some());
        // 绝不创建 .tower。
        assert!(!repo.join(".tower").exists());
    }

    #[test]
    fn detect_separate_gitdir_cross_device_falls_back_store() {
        let host = cow_tempdir("detect-sep");
        let sep = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        if fs_ops::device_id(host.path()).unwrap() == fs_ops::device_id(sep.path()).unwrap() {
            return; // 环境同盘时无从验证（可移植性）。
        }
        let repo = init_repo_with_separate_gitdir(host.path(), sep.path());
        let sep_dir = sep.path().join("proj.git");
        let report = detect(Some(&repo), None);
        assert_eq!(
            report.git_common_dir,
            Some(fs_ops::normalize_path(&sep_dir)),
            "git_common_dir 应指向分离 gitdir"
        );
        assert_eq!(
            report.store_root,
            Some(repo.join(".tower").join(".wtfs")),
            "跨盘分离 gitdir 应回退 <main_root>/.tower/.wtfs"
        );
        // 回退后 store 与 .tower/worktrees 同盘，仓库又是 CoW fs → 应支持。
        let cow = fs_ops::fs_type_name(&repo)
            .map(|fs| fs_ops::COW_FS_TYPES.contains(&fs.as_str()))
            .unwrap_or(false);
        assert_eq!(report.supported, cow, "reason={:?}", report.reason);
    }

    #[test]
    fn detect_explicit_cross_device_store_rejected() {
        let dir = cow_tempdir("detect-xstore");
        let repo = init_repo(dir.path(), "repo", true);
        let other = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        if fs_ops::device_id(dir.path()).unwrap() == fs_ops::device_id(other.path()).unwrap() {
            return; // 环境同盘时无从验证（可移植性）。
        }
        let report = detect(Some(&repo), Some(other.path()));
        assert!(!report.supported);
        assert_eq!(report.reason.as_deref(), Some("cross-device-store"));
        assert_eq!(
            report.store_root,
            Some(fs_ops::to_absolute(other.path())),
            "store_root 字段仍应回填显式路径"
        );
    }

    #[test]
    fn detect_explicit_same_device_store_probes_ok() {
        let dir = cow_tempdir("detect-store-ok");
        let repo = init_repo(dir.path(), "repo", true);
        // 尚不存在的同盘显式 store：以最近存在祖先（dir）校验设备号。
        let custom = dir.path().join("custom-store");
        let report = detect(Some(&repo), Some(&custom));
        assert_eq!(report.store_root, Some(fs_ops::normalize_path(&custom)));
        let cow = fs_ops::fs_type_name(&repo)
            .map(|fs| fs_ops::COW_FS_TYPES.contains(&fs.as_str()))
            .unwrap_or(false);
        assert_eq!(
            report.supported, cow,
            "reason={:?} fs_type={:?}",
            report.reason, report.fs_type
        );
        assert!(!custom.exists(), "detect 不得创建显式 store 目录");
    }

    #[test]
    fn detect_probe_permission_denied() {
        let dir = cow_tempdir("detect-perm");
        let repo = init_repo(dir.path(), "repo", true);
        let tower = repo.join(".tower");
        std::fs::set_permissions(&tower, std::fs::Permissions::from_mode(0o555)).unwrap();
        // root / 权限语义异常环境下无法验证，跳过（可移植性）。
        let canary = tower.join(".perm-canary");
        let writable = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&canary)
            .is_ok();
        let _ = std::fs::remove_file(&canary);
        if writable {
            std::fs::set_permissions(&tower, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let report = detect(Some(&repo), None);
        std::fs::set_permissions(&tower, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!report.supported);
        assert_eq!(report.reason.as_deref(), Some("probe-permission-denied"));
    }

    #[test]
    fn detect_explicit_unsearchable_ancestor_rejected() {
        // 显式 store root 的祖先目录不可搜索（chmod 000）→ device_id 校验无法
        // 完成，必须保守失败（probe-permission-denied），绝不静默放行。
        let dir = cow_tempdir("detect-vault");
        let repo = init_repo(dir.path(), "repo", true);
        let vault = dir.path().join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let store = vault.join("inner").join("store");
        std::fs::set_permissions(&vault, std::fs::Permissions::from_mode(0o000)).unwrap();
        // root / 权限语义异常环境下无法验证，跳过（可移植性）。
        let canary = vault.join(".perm-canary");
        let accessible = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&canary)
            .is_ok();
        let _ = std::fs::remove_file(&canary);
        if accessible {
            std::fs::set_permissions(&vault, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let report = detect(Some(&repo), Some(&store));
        std::fs::set_permissions(&vault, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!report.supported);
        assert_eq!(
            report.reason.as_deref(),
            Some("probe-permission-denied"),
            "stat 失败必须保守失败而非静默放行"
        );
    }

    #[test]
    fn detect_sha256_repo_rejected() {
        let dir = cow_tempdir("detect-sha256");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let initialized = git::git_run(
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--object-format=sha256",
                repo.to_str().unwrap(),
            ],
            None,
            git::DEFAULT_GIT_TIMEOUT,
        )
        .is_ok();
        if !initialized || git::object_format(&repo).unwrap_or_default() != "sha256" {
            return; // git 过旧不支持 sha256 时跳过（可移植性）。
        }
        git_run(
            &[
                "-c",
                "user.email=wtfs-test@example.invalid",
                "-c",
                "user.name=wtfs-test",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
            Some(&repo),
        );
        std::fs::create_dir_all(repo.join(".tower/comms")).unwrap();
        let report = detect(Some(&repo), None);
        assert!(!report.supported);
        assert_eq!(report.reason.as_deref(), Some("sha256-not-supported"));
    }

    #[test]
    fn detect_reason_chain_early_exits() {
        // 路径不存在。
        let report = detect(Some(Path::new("/nonexistent/wtfs-detect-test")), None);
        assert!(!report.supported);
        assert_eq!(report.reason.as_deref(), Some("repo-path-not-found"));
        assert_eq!(report.repo_root, None);
        assert_eq!(report.pipe_name, None);

        // 非 git 目录。
        let dir = tempfile::tempdir().unwrap();
        let report = detect(Some(dir.path()), None);
        assert!(!report.supported);
        assert_eq!(report.reason.as_deref(), Some("not-a-git-repo"));
        assert_eq!(report.repo_root, None);
    }
}
