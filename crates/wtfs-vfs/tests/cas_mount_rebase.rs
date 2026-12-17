//! CAS 视图里"删除后重建 / base 移动后重写"的回归锚点。
//!
//! 现场（kimi-code tower 会话，ovis 仓库）：`TowerRebase` 在 CAS 工作副本里
//! 反复失败为 `Your local changes to the following files would be overwritten by
//! merge`，而这些文件本身已经提交；工作副本里的 `crates/proto/src/lib.rs`、
//! `noise.rs`、`Cargo.toml` 都变成了"旧内容 + 新版本尾部片段"的混合体。
//!
//! 两个用例都走真实 WinFSP 挂载 + git CLI：
//! * `cas_mount_rewrite_after_unlink_starts_from_empty_file`：直接定位机制——
//!   删除已跟踪文件后写回更短的内容，旧内容尾部不得残留；
//! * `cas_mount_rebase_rewrites_base_changed_files_exactly`：现场复现——
//!   base 前进后 `git rebase` 必须能让 git 重写被 base 改过的文件。
//!
//! 两者默认 `#[ignore]`（需要 WinFSP 运行时与 git CLI）：
//! `cargo test -p wtfs-vfs --test cas_mount_rebase -- --ignored --test-threads 1`

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use tempfile::TempDir;
use wtfs_cas::{
    CatFile, HydrationCache, Manifest, add_worktree_no_checkout, clear_skip_worktree,
    seed_stat_aligned, write_stat_config,
};
use wtfs_core::FIXED_STAT_EPOCH_UNIX_NS;
use wtfs_vfs::{
    CasShared, MountedVolume, VfsConfig, VfsRegistry, mount_directory, register_cas_worktree,
};

fn git(repo: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new("git")
        .arg("-c")
        .arg("user.name=wtfs-cas-rebase-test")
        .arg("-c")
        .arg("user.email=wtfs-cas-rebase-test@example.com")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git CLI must be available");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn assert_git(repo: &Path, args: &[&str]) -> String {
    let (ok, out) = git(repo, args);
    assert!(ok, "git {args:?} failed: {out}");
    out
}

fn lines(prefix: &str, count: usize) -> Vec<u8> {
    let mut out = String::new();
    for i in 0..count {
        out.push_str(&format!("{prefix} line {i}\n"));
    }
    out.into_bytes()
}

/// 内容比对失败时打印分歧位置与两侧片段——现场症状是"旧内容 + 新内容尾部"，
/// 只靠 assert_eq 的整串输出认不出来。
fn assert_same_bytes(actual: &[u8], expected: &[u8], label: &str) {
    if actual == expected {
        return;
    }
    let common = actual.iter().zip(expected).take_while(|(a, b)| a == b).count();
    let from = common.saturating_sub(40);
    let clip = |buf: &[u8]| {
        let start = from.min(buf.len());
        String::from_utf8_lossy(&buf[start..buf.len().min(start + 240)]).into_owned()
    };
    panic!(
        "{label}: 内容与预期不一致（实际 {} 字节，期望 {} 字节，共同前缀 {common} 字节）\n\
         --- 实际[{from}..] ---\n{}\n--- 期望[{from}..] ---\n{}",
        actual.len(),
        expected.len(),
        clip(actual),
        clip(expected)
    );
}

/// 挂载中的 CAS 视图；`volume` 先于临时目录 drop（先卸载再删目录）。
struct Mounted {
    volume: MountedVolume,
    view: PathBuf,
    #[allow(dead_code)] // 只用来拖住临时目录
    dir: TempDir,
}

fn init_repo(dir: &Path, files: &[(&str, &[u8])]) -> PathBuf {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    for (name, content) in files {
        std::fs::write(repo.join(name), content).unwrap();
    }
    assert_git(&repo, &["init", "-b", "master"]);
    assert_git(&repo, &["config", "core.autocrlf", "false"]);
    assert_git(&repo, &["add", "."]);
    assert_git(&repo, &["commit", "-m", "init", "-q"]);
    repo
}

/// 把 `branch`（`create_new` 时从当前 HEAD 新建）做成挂载点下的 CAS 视图。
fn mount_cas_view(dir: TempDir, branch: &str, create_new: bool) -> Mounted {
    let repo = dir.path().join("repo");
    let store_root = dir.path().join("store");
    let real_wt = dir.path().join("cas-wt").join("wt-rebase");
    let mount_point = repo.join(".tower").join("worktrees");
    std::fs::create_dir_all(&mount_point).unwrap();
    let registry = Arc::new(VfsRegistry::open(VfsConfig::new(&repo, &store_root)).unwrap());
    let volume = mount_directory(&mount_point, registry.clone())
        .expect("WinFSP directory mount must succeed (is the WinFSP runtime installed?)");

    if create_new {
        add_worktree_no_checkout(&repo, &real_wt, branch).expect("worktree add --no-checkout");
    } else {
        assert_git(
            &repo,
            &[
                "worktree",
                "add",
                "--no-checkout",
                &real_wt.to_string_lossy(),
                branch,
            ],
        );
    }
    let tip = assert_git(&repo, &["rev-parse", branch]).trim().to_string();
    let manifest = Arc::new(Manifest::load(&repo, &tip).expect("manifest load"));
    seed_stat_aligned(
        &real_wt,
        &tip,
        &manifest,
        registry.config().volume_serial,
        FIXED_STAT_EPOCH_UNIX_NS,
    )
    .expect("seed_stat_aligned");
    write_stat_config(&real_wt).expect("write stat config");
    let shared = Arc::new(CasShared {
        cat: Arc::new(CatFile::new(&repo)),
        cache: Arc::new(HydrationCache::open(&store_root)),
    });
    register_cas_worktree(&registry, "wt-rebase", &real_wt, manifest, shared)
        .expect("register cas view");
    clear_skip_worktree(&real_wt).expect("clear skip-worktree");

    Mounted {
        volume,
        view: mount_point.join("wt-rebase"),
        dir,
    }
}

/// 最小复现：git 更新工作树文件 = unlink + CREATE_NEW + 全量写。新建文件的
/// EOF 必须是 0，写回更短的内容后不得残留旧内容尾部。
#[test]
#[ignore = "requires a real WinFSP runtime and the git CLI"]
fn cas_mount_rewrite_after_unlink_starts_from_empty_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let long = lines("old", 400);
    init_repo(dir.path(), &[("doc.txt", &long)]);
    let mounted = mount_cas_view(dir, "wt-direct", true);
    let view = mounted.view.clone();

    let status = assert_git(&view, &["status", "--porcelain"]);
    assert_eq!(status.trim(), "", "种子后视图必须干净: {status:?}");

    let short = lines("new", 3);
    std::fs::remove_file(view.join("doc.txt")).expect("unlink through mount");
    std::fs::write(view.join("doc.txt"), &short).expect("rewrite through mount");

    assert_same_bytes(
        &std::fs::read(view.join("doc.txt")).expect("read back"),
        &short,
        "删除后重写更短内容",
    );
    mounted.volume.unmount();
}

/// 现场复现：feat 只改自己的文件，base 前进时把 `grown.txt` 变长、
/// `shrunk.txt` 变短；rebase 先重写这两个文件，随后重放 feat 的提交。
#[test]
#[ignore = "requires a real WinFSP runtime and the git CLI"]
fn cas_mount_rebase_rewrites_base_changed_files_exactly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let grown_old = lines("old", 3);
    let shrunk_old = lines("old", 400);
    let repo = init_repo(
        dir.path(),
        &[
            ("grown.txt", &grown_old),
            ("shrunk.txt", &shrunk_old),
            ("feat.txt", b"base\n"),
        ],
    );

    assert_git(&repo, &["checkout", "-b", "feat", "-q"]);
    std::fs::write(repo.join("feat.txt"), "feat change\n").unwrap();
    assert_git(&repo, &["commit", "-am", "feat change", "-q"]);
    assert_git(&repo, &["checkout", "master", "-q"]);

    let grown_new = lines("new", 400);
    let shrunk_new = lines("new", 3);
    std::fs::write(repo.join("grown.txt"), &grown_new).unwrap();
    std::fs::write(repo.join("shrunk.txt"), &shrunk_new).unwrap();
    assert_git(&repo, &["commit", "-am", "base moves", "-q"]);
    let base_tip = assert_git(&repo, &["rev-parse", "HEAD"]).trim().to_string();

    let mounted = mount_cas_view(dir, "feat", false);
    let view = mounted.view.clone();
    let status = assert_git(&view, &["status", "--porcelain"]);
    assert_eq!(status.trim(), "", "种子后视图必须干净: {status:?}");

    let (ok, out) = git(&view, &["rebase", "master"]);
    if !ok {
        let diag = diagnostics(&view);
        let _ = git(&view, &["rebase", "--abort"]);
        panic!("git rebase 必须成功（现场失败为 local changes would be overwritten）: {out}\n{diag}");
    }

    let status = assert_git(&view, &["status", "--porcelain"]);
    assert_eq!(status.trim(), "", "rebase 之后工作副本必须干净: {status:?}");
    assert_eq!(
        assert_git(&view, &["rev-parse", "HEAD~1"]).trim(),
        base_tip,
        "重放后的父提交必须是新 base"
    );
    assert_same_bytes(
        &std::fs::read(view.join("grown.txt")).expect("read grown"),
        &grown_new,
        "grown.txt（base 变长）",
    );
    assert_same_bytes(
        &std::fs::read(view.join("shrunk.txt")).expect("read shrunk"),
        &shrunk_new,
        "shrunk.txt（base 变短）",
    );
    assert_same_bytes(
        &std::fs::read(view.join("feat.txt")).expect("read feat"),
        b"feat change\n",
        "feat.txt（feat 分支保留）",
    );
    mounted.volume.unmount();
}

/// rebase 失败时的现场取证：git 眼里的脏文件与工作树内容。
fn diagnostics(view: &Path) -> String {
    let mut out = String::new();
    for args in [
        vec!["status", "--porcelain"],
        vec!["diff", "--stat"],
        vec!["ls-files", "--debug", "--", "feat.txt", "grown.txt", "shrunk.txt"],
    ] {
        let (_, text) = git(view, &args);
        out.push_str(&format!("\n--- git {args:?} ---\n{text}"));
    }
    for name in ["feat.txt", "grown.txt", "shrunk.txt"] {
        let (_, diff) = git(view, &["diff", "--", name]);
        out.push_str(&format!(
            "\n--- git diff {name} ---\n{}\n",
            diff.chars().take(600).collect::<String>()
        ));
    }
    out
}
