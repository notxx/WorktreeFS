//! Git 隔离区（Quarantine）准备、纯 Rust `.git` 零信任校验与安全归并（主力档计划 §3.3）。
//!
//! 核心职责：
//! 1. [`verify_worktree_dot_git`]：在不调用 `git -C <wt>` 的前提下，纯 Rust 双向校验
//!    `<wt>/.git` 常规文件指针与其指向的 `<git_common_dir>/worktrees/<admin_id>/gitdir`，
//!    彻底堵死工作区 `.git` 调包触发宿主机 `git` RCE 的“回马枪”攻击面；
//! 2. [`prepare_sandbox_dir`]：在 `<store_root>/sandbox/<name>` 下准备隔离对象目录、
//!    私有 `refs`/`logs_refs` 副本与单文件只读合成控制文件；
//! 3. [`promote_sandbox_git`]：退出后对沙箱内新增松散对象逐个执行 SHA-1 密码学完整性
//!    校验（O(新增对象数)）并以不覆盖语义迁入主仓 `objects`，且仅允许 CAS 更新该
//!    worktree 启动前绑定的目标分支，丢弃并记录一切对 `main` 或其他分支的越权改动。

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use sha1::{Digest, Sha1};

use crate::error::{Result, WtfsError};
use crate::fs_ops;
use crate::git;
use crate::sandbox::SANDBOX_GIT_COMMON_DIR;

/// `<wt>/.git` 与 `<wt_gitdir>/gitdir` 指针文件的最大合法读取字节数（防大文件 DoS）。
const MAX_POINTER_FILE_BYTES: u64 = 4096;

/// 沙箱启动前记录的 worktree `HEAD` 初始状态，用于退出后限制仅更新原绑定分支。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitialHeadState {
    /// 符号引用对应的短分支名（`ref: refs/heads/<branch>` 中的 `<branch>`）；detached 为 `None`。
    pub branch: Option<String>,
    /// 启动前该分支（或 detached HEAD）对应的完整 40 位 commit sha（未出生分支为 `None`）。
    pub sha: Option<String>,
    /// 原始 `<wt_gitdir>/HEAD` 文本（若沙箱篡改 `HEAD` 指向无关分支则按此恢复）。
    pub raw_head: String,
    /// 启动前主仓 `refs/` 下的所有 ref 快照（相对 `refs/` 路径 -> 文本内容），用于审计越权改动。
    pub initial_refs: BTreeMap<String, String>,
}

/// 已就绪的宿主机沙箱隔离目录句柄。
#[derive(Debug)]
pub struct PreparedSandbox {
    pub sandbox_dir: PathBuf,
    pub wt_gitdir: PathBuf,
    /// 启动前 `<wt_gitdir>/config.worktree` 是否不存在（用于退出后清理由单文件挂载点产生的 0 字节哨兵）。
    pub created_config_worktree_sentinel: bool,
}

impl PreparedSandbox {
    /// 清理宿主机隔离目录及（如本次创建的）0 字节 `config.worktree` 哨兵。
    pub fn cleanup(&self) {
        if self.created_config_worktree_sentinel {
            let sentinel = self.wt_gitdir.join("config.worktree");
            if let Ok(meta) = fs::symlink_metadata(&sentinel) {
                if meta.is_file() && meta.len() == 0 {
                    let _ = fs::remove_file(&sentinel);
                }
            }
        }
        let _ = fs::remove_dir_all(&self.sandbox_dir);
    }
}

impl Drop for PreparedSandbox {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Quarantine 归并报告。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromotionReport {
    /// 校验通过并迁入主仓 `objects` 的新对象数量（松散对象 + pack）。
    pub promoted_objects: u64,
    /// 本次原子更新的绑定分支名（无变更或 detached 时为 `None`）。
    pub updated_branch: Option<String>,
    /// 被拦截并丢弃的越权引用/HEAD 修改列表（例如尝试改写 `refs/heads/main`）。
    pub blocked_ref_mutations: Vec<String>,
}

/// 纯 Rust 零信任校验 `<wt_path>/.git` 指针文件并返回规范化的 `<wt_gitdir>`。
///
/// 校验不变量：
/// 1. `<wt_path>/.git` 必须是真实常规文件（拒绝符号链接、目录与超大文件）；
/// 2. 内容必须为 `gitdir: <target>`，规范化后严格位于 `<git_common_dir>/worktrees/` 之下
///    （且不得等于 `worktrees` 管理根本身）；
/// 3. 反向校验 `<wt_gitdir>/gitdir` 为常规文件且指向 `<wt_path>/.git`，形成双向闭环。
pub fn verify_worktree_dot_git(wt_path: &Path, git_common_dir: &Path) -> Result<PathBuf> {
    let dot_git = wt_path.join(".git");
    let raw = read_bounded_regular_file(&dot_git).map_err(|err| {
        WtfsError::SandboxFailed(format!(
            "worktree .git 指针校验失败（{}）: {err}",
            dot_git.display()
        ))
    })?;
    let line = raw.trim_end_matches(['\r', '\n']);
    let Some(target_raw) = line.strip_prefix("gitdir: ") else {
        return Err(WtfsError::SandboxFailed(format!(
            "worktree .git 指针格式非法（缺少 'gitdir: ' 前缀）: {}",
            dot_git.display()
        )));
    };
    let mut target = PathBuf::from(target_raw.trim());
    if !target.is_absolute() {
        target = wt_path.join(target);
    }

    let canon_target = fs::canonicalize(&target).map_err(|err| {
        WtfsError::SandboxFailed(format!(
            "worktree gitdir 不存在或不可解析（{}）: {err}",
            target.display()
        ))
    })?;
    if !canon_target.is_dir() {
        return Err(WtfsError::SandboxFailed(format!(
            "worktree gitdir 不是目录: {}",
            canon_target.display()
        )));
    }

    let canon_common = fs::canonicalize(git_common_dir).map_err(|err| {
        WtfsError::SandboxFailed(format!(
            "git_common_dir 不可解析（{}）: {err}",
            git_common_dir.display()
        ))
    })?;
    let admin_root = canon_common.join("worktrees");
    if canon_target == admin_root || canon_target.parent() != Some(admin_root.as_path()) {
        return Err(WtfsError::SandboxFailed(format!(
            "worktree gitdir 越界（不在 {}/ 下的直接子目录）: {}",
            admin_root.display(),
            canon_target.display()
        )));
    }

    // 反向指针校验：<wt_gitdir>/gitdir 必须指回 <wt_path>/.git。
    let back_pointer_path = canon_target.join("gitdir");
    let back_raw = read_bounded_regular_file(&back_pointer_path).map_err(|err| {
        WtfsError::SandboxFailed(format!(
            "worktree 反向 gitdir 文件缺失或非法（{}）: {err}",
            back_pointer_path.display()
        ))
    })?;
    let back_trimmed = back_raw.trim_end_matches(['\r', '\n']);
    let back_path = Path::new(back_trimmed);
    let canon_dot_git = fs::canonicalize(&dot_git)?;
    let canon_back = fs::canonicalize(back_path).unwrap_or_else(|_| fs_ops::normalize_path(back_path));
    if canon_back != canon_dot_git {
        return Err(WtfsError::SandboxFailed(format!(
            "worktree 双向指针不一致: {} 指向 {}，实际为 {}",
            back_pointer_path.display(),
            canon_back.display(),
            canon_dot_git.display()
        )));
    }

    Ok(canon_target)
}

/// 读取 `<wt_gitdir>/HEAD` 与主仓 `refs/` 初始快照，用于沙箱退出后做最小权限归并。
pub fn read_initial_head_state(
    wt_gitdir: &Path,
    git_common_dir: &Path,
) -> Result<InitialHeadState> {
    let raw_head = read_bounded_regular_file(&wt_gitdir.join("HEAD")).map_err(|err| {
        WtfsError::SandboxFailed(format!("读取 worktree HEAD 失败: {err}"))
    })?;
    let trimmed = raw_head.trim();
    let (branch, sha) = if let Some(ref_name) = trimmed.strip_prefix("ref: ") {
        let ref_name = ref_name.trim();
        let branch = ref_name.strip_prefix("refs/heads/").map(str::to_owned);
        let sha = resolve_ref_sha_from_common(git_common_dir, ref_name);
        (branch, sha)
    } else if is_40_hex(trimmed) {
        (None, Some(trimmed.to_ascii_lowercase()))
    } else {
        (None, None)
    };

    let mut initial_refs = BTreeMap::new();
    let refs_root = git_common_dir.join("refs");
    if refs_root.is_dir() {
        collect_ref_files(&refs_root, &refs_root, &mut initial_refs)?;
    }

    Ok(InitialHeadState {
        branch,
        sha,
        raw_head,
        initial_refs,
    })
}

/// 准备 `<store_root>/sandbox/<name>` 宿主机隔离目录、私有 `refs` 副本与只读合成控制文件。
pub fn prepare_sandbox_dir(
    sandbox_dir: &Path,
    repo_root: &Path,
    git_common_dir: &Path,
    wt_gitdir: &Path,
    wt_name: &str,
) -> Result<PreparedSandbox> {
    if fs::symlink_metadata(sandbox_dir).is_ok() {
        fs::remove_dir_all(sandbox_dir)?;
    }
    fs::create_dir_all(sandbox_dir.join("mnt"))?;
    fs::create_dir_all(sandbox_dir.join("objects"))?;
    fs::create_dir_all(sandbox_dir.join("refs"))?;
    fs::create_dir_all(sandbox_dir.join("logs_refs"))?;

    let ro_dir = sandbox_dir.join("ro");
    fs::create_dir_all(ro_dir.join("empty_dir"))?;

    // 拷贝主仓 refs/ 与 logs/refs/（仅常规文件与目录，拒绝符号链接防越界）。
    let host_refs = git_common_dir.join("refs");
    if host_refs.is_dir() {
        copy_regular_tree(&host_refs, &sandbox_dir.join("refs"))?;
    }
    let host_logs_refs = git_common_dir.join("logs").join("refs");
    if host_logs_refs.is_dir() {
        copy_regular_tree(&host_logs_refs, &sandbox_dir.join("logs_refs"))?;
    }

    // 合成沙箱内单文件只读控制指针。
    fs::write(
        ro_dir.join("dot_git"),
        format!("gitdir: {SANDBOX_GIT_COMMON_DIR}/worktrees/{wt_name}\n"),
    )?;
    fs::write(
        ro_dir.join("gitdir"),
        format!("{}/.git\n", repo_root.display()),
    )?;
    fs::write(ro_dir.join("commondir"), "../..\n")?;
    fs::write(ro_dir.join("empty_file"), b"")?;

    let created_config_worktree_sentinel =
        fs::symlink_metadata(wt_gitdir.join("config.worktree")).is_err();

    Ok(PreparedSandbox {
        sandbox_dir: sandbox_dir.to_path_buf(),
        wt_gitdir: wt_gitdir.to_path_buf(),
        created_config_worktree_sentinel,
    })
}

/// 将沙箱内新增的 Git 对象与受控分支引用安全归并至主仓。
///
/// 安全保证：
/// 1. 每个松散对象在迁入前均经 `git cat-file --batch` 解压并在纯 Rust 中重算
///    `SHA-1("{type} {size}\0" + content)`，校验不符立即报错拒绝；
/// 2. 迁入采用 `hard_link`（跨盘兜底 `O_CREAT | O_EXCL` 临时文件写入），**绝不覆盖**主仓既有对象；
/// 3. 仅允许 CAS 更新 `initial.branch` 指定的绑定分支；任何对 `main` 或其他分支的修改
///    全部丢弃并记录到 `blocked_ref_mutations`；若沙箱篡改 `<wt_gitdir>/HEAD` 指向其他分支则自动恢复。
pub fn promote_sandbox_git(
    sandbox_dir: &Path,
    git_common_dir: &Path,
    wt_gitdir: &Path,
    initial: &InitialHeadState,
) -> Result<PromotionReport> {
    let mut report = PromotionReport::default();

    // 1. 审计 sandbox/refs/ 下一切越权引用修改。
    let sandbox_refs_root = sandbox_dir.join("refs");
    let mut after_refs = BTreeMap::new();
    if sandbox_refs_root.is_dir() {
        collect_ref_files(&sandbox_refs_root, &sandbox_refs_root, &mut after_refs)?;
    }
    let allowed_rel = initial
        .branch
        .as_deref()
        .map(|branch| format!("heads/{branch}"));

    for (rel, new_val) in &after_refs {
        if allowed_rel.as_deref() == Some(rel.as_str()) {
            continue;
        }
        if initial.initial_refs.get(rel) != Some(new_val) {
            report.blocked_ref_mutations.push(format!("refs/{rel}"));
        }
    }
    for rel in initial.initial_refs.keys() {
        if allowed_rel.as_deref() == Some(rel.as_str()) {
            continue;
        }
        if !after_refs.contains_key(rel) {
            report
                .blocked_ref_mutations
                .push(format!("delete:refs/{rel}"));
        }
    }

    // 2. 审计并校正 <wt_gitdir>/HEAD（防止沙箱 git checkout -B main 劫持 HEAD 指向无关分支）。
    let current_head = read_bounded_regular_file(&wt_gitdir.join("HEAD")).unwrap_or_default();
    let current_trimmed = current_head.trim();
    if let Some(ref_target) = current_trimmed.strip_prefix("ref: ") {
        let ref_target = ref_target.trim();
        let expected_ref = initial
            .branch
            .as_deref()
            .map(|b| format!("refs/heads/{b}"));
        if expected_ref.as_deref() != Some(ref_target) {
            report
                .blocked_ref_mutations
                .push(format!("HEAD->{ref_target}"));
            // 恢复启动前的 HEAD，保证工作区不挂到越权分支上。
            let _ = fs::write(wt_gitdir.join("HEAD"), &initial.raw_head);
        }
    }

    // 3. 校验并迁移 Quarantine 对象（松散对象 + pack）。
    let sandbox_objects = sandbox_dir.join("objects");
    if sandbox_objects.is_dir() {
        report.promoted_objects =
            verify_and_promote_objects(&sandbox_objects, git_common_dir)?;
    }

    // 4. 若 worktree 有绑定分支，仅当该分支在私有 refs 中产生了新的合法 commit sha 时执行宿主侧 CAS 更新。
    if let (Some(branch), Some(rel)) = (initial.branch.as_deref(), allowed_rel.as_deref()) {
        if let Some(candidate) = after_refs.get(rel) {
            let new_sha = candidate.trim().to_ascii_lowercase();
            if is_40_hex(&new_sha) && initial.sha.as_deref() != Some(new_sha.as_str()) {
                // 确认新 SHA 指向主仓中真实存在的 commit 对象。
                let obj_type = git_output_on_common(git_common_dir, &["cat-file", "-t", &new_sha])?;
                if obj_type != "commit" {
                    return Err(WtfsError::SandboxFailed(format!(
                        "沙箱分支 {branch} 目标对象 {new_sha} 类型为 {obj_type:?}，拒绝提升"
                    )));
                }
                let full_ref = format!("refs/heads/{branch}");
                let mut args = vec!["update-ref", full_ref.as_str(), new_sha.as_str()];
                if let Some(old_sha) = initial.sha.as_deref() {
                    args.push(old_sha);
                }
                git_run_on_common(git_common_dir, &args)?;
                report.updated_branch = Some(branch.to_owned());
            }
        }
    }

    Ok(report)
}

/// 校验并迁移 `sandbox_objects` 中所有新增对象到 `git_common_dir/objects`（绝不覆盖既有文件）。
fn verify_and_promote_objects(sandbox_objects: &Path, git_common_dir: &Path) -> Result<u64> {
    let mut loose: Vec<(String, PathBuf)> = Vec::new();
    let mut packs: Vec<PathBuf> = Vec::new();

    for entry in fs::read_dir(sandbox_objects)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_bytes = name.as_encoded_bytes();
        let path = entry.path();
        let ft = entry.file_type()?;
        if !ft.is_dir() {
            continue;
        }
        if name_bytes == b"pack" {
            for pack_entry in fs::read_dir(&path)? {
                let pack_entry = pack_entry?;
                if pack_entry.file_type()?.is_file() {
                    let p = pack_entry.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("pack") {
                        packs.push(p);
                    }
                }
            }
        } else if name_bytes.len() == 2 && name_bytes.iter().all(u8::is_ascii_hexdigit) {
            let prefix = String::from_utf8_lossy(name_bytes).to_ascii_lowercase();
            for obj_entry in fs::read_dir(&path)? {
                let obj_entry = obj_entry?;
                if !obj_entry.file_type()?.is_file() {
                    continue;
                }
                let tail_os = obj_entry.file_name();
                let tail_bytes = tail_os.as_encoded_bytes();
                if tail_bytes.len() == 38 && tail_bytes.iter().all(u8::is_ascii_hexdigit) {
                    let oid = format!(
                        "{prefix}{}",
                        String::from_utf8_lossy(tail_bytes).to_ascii_lowercase()
                    );
                    loose.push((oid, obj_entry.path()));
                }
            }
        }
    }

    if loose.is_empty() && packs.is_empty() {
        return Ok(0);
    }

    // 1. 密码学校验全部松散对象：经单次 `git cat-file --batch` 解压并在纯 Rust 重算 SHA-1。
    if !loose.is_empty() {
        verify_loose_objects_sha1(sandbox_objects, git_common_dir, &loose)?;
    }

    // 2. 校验 packfile（若有）。
    for pack in &packs {
        verify_packfile(sandbox_objects, git_common_dir, pack)?;
    }

    // 3. 以无覆盖语义迁入主仓 objects 目录。
    let host_objects = git_common_dir.join("objects");
    let mut promoted = 0u64;

    for (oid, src) in &loose {
        let dir = host_objects.join(&oid[..2]);
        fs::create_dir_all(&dir)?;
        let dst = dir.join(&oid[2..]);
        if link_or_copy_excl(src, &dst)? {
            promoted += 1;
        }
    }

    if !packs.is_empty() {
        let host_pack_dir = host_objects.join("pack");
        fs::create_dir_all(&host_pack_dir)?;
        for pack in &packs {
            let idx = pack.with_extension("idx");
            if idx.is_file() {
                if let Some(name) = idx.file_name() {
                    let _ = link_or_copy_excl(&idx, &host_pack_dir.join(name))?;
                }
            }
            if let Some(name) = pack.file_name() {
                if link_or_copy_excl(pack, &host_pack_dir.join(name))? {
                    promoted += 1;
                }
            }
        }
    }

    Ok(promoted)
}

/// 通过单次受控 `git cat-file --batch` 仅针对 `loose` 列表重算 SHA-1，O(新增对象数) 验证。
fn verify_loose_objects_sha1(
    sandbox_objects: &Path,
    git_common_dir: &Path,
    loose: &[(String, PathBuf)],
) -> Result<()> {
    let mut cmd = git::git_command();
    cmd.arg("--git-dir")
        .arg(git_common_dir)
        .args(["cat-file", "--batch"])
        .env("GIT_OBJECT_DIRECTORY", sandbox_objects)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            WtfsError::GitNotFound
        } else {
            WtfsError::Io(err)
        }
    })?;

    let mut stdin = child.stdin.take().expect("stdin piped");
    let oids_input: String = loose.iter().map(|(oid, _)| format!("{oid}\n")).collect();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(oids_input.as_bytes());
    });

    let stdout = child.stdout.take().expect("stdout piped");
    let mut reader = BufReader::new(stdout);
    let mut header_line = String::new();

    for (expected_oid, src_path) in loose {
        header_line.clear();
        let n = reader.read_line(&mut header_line)?;
        if n == 0 {
            let _ = child.kill();
            let _ = child.wait();
            let _ = writer.join();
            return Err(WtfsError::SandboxFailed(format!(
                "Quarantine 对象校验提前 EOF（预期 {expected_oid}）"
            )));
        }
        let trimmed = header_line.trim_end_matches(['\r', '\n']);
        let parts: Vec<&str> = trimmed.split(' ').collect();
        if parts.len() != 3 || parts[0] != expected_oid {
            let _ = child.kill();
            let _ = child.wait();
            let _ = writer.join();
            return Err(WtfsError::SandboxFailed(format!(
                "Quarantine 对象 {} 校验失败（cat-file 返回: {trimmed:?}）",
                src_path.display()
            )));
        }
        let obj_type = parts[1];
        let size: usize = parts[2].parse().map_err(|_| {
            WtfsError::SandboxFailed(format!("Quarantine 对象大小非法: {:?}", parts[2]))
        })?;
        let mut content = vec![0u8; size];
        reader.read_exact(&mut content)?;
        // 读取 batch 条目结尾的 '\n'。
        let mut lf = [0u8; 1];
        reader.read_exact(&mut lf)?;

        let mut hasher = Sha1::new();
        hasher.update(format!("{obj_type} {size}\0").as_bytes());
        hasher.update(&content);
        let computed_hex = hex_encode_20(&hasher.finalize());
        if computed_hex != *expected_oid {
            let _ = child.kill();
            let _ = child.wait();
            let _ = writer.join();
            return Err(WtfsError::SandboxFailed(format!(
                "Quarantine 对象 SHA-1 篡改拦截: 文件名={expected_oid}, 实际哈希={computed_hex}"
            )));
        }
    }

    let _ = writer.join();
    let status = child.wait()?;
    if !status.success() {
        return Err(WtfsError::SandboxFailed(format!(
            "git cat-file --batch 校验退出异常: {:?}",
            status.code()
        )));
    }
    Ok(())
}

fn verify_packfile(sandbox_objects: &Path, git_common_dir: &Path, pack: &Path) -> Result<()> {
    let mut cmd = git::git_command();
    cmd.arg("--git-dir")
        .arg(git_common_dir)
        .args(["verify-pack", "-v"])
        .arg(pack)
        .env("GIT_OBJECT_DIRECTORY", sandbox_objects)
        .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", git_common_dir.join("objects"));
    let out = git::run_command_with_timeout(cmd, git::DEFAULT_GIT_TIMEOUT)?;
    if !out.success() {
        return Err(WtfsError::SandboxFailed(format!(
            "Quarantine pack 校验失败（{}）: {}",
            pack.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// 将 `src` 无覆盖地迁入 `dst`：优先同分区 `hard_link`，遇 `EXDEV` 回退至 `O_CREAT | O_EXCL` 写入。
/// 返回 `Ok(true)` 表示本次新建，`Ok(false)` 表示目标已存在（跳过不覆盖）。
fn link_or_copy_excl(src: &Path, dst: &Path) -> Result<bool> {
    match fs::hard_link(src, dst) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            let mut in_file = File::open(src)?;
            match OpenOptions::new().write(true).create_new(true).open(dst) {
                Ok(mut out_file) => {
                    io::copy(&mut in_file, &mut out_file)?;
                    Ok(true)
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                Err(e) => Err(WtfsError::Io(e)),
            }
        }
        Err(err) => Err(WtfsError::Io(err)),
    }
}

fn read_bounded_regular_file(path: &Path) -> io::Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "不是常规文件（拒绝符号链接或目录）",
        ));
    }
    if meta.len() > MAX_POINTER_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("文件超过 {} 字节上限", MAX_POINTER_FILE_BYTES),
        ));
    }
    fs::read_to_string(path)
}

fn resolve_ref_sha_from_common(git_common_dir: &Path, ref_name: &str) -> Option<String> {
    let spec = format!("{ref_name}^{{commit}}");
    git_output_on_common(git_common_dir, &["rev-parse", "--verify", &spec])
        .ok()
        .filter(|s| is_40_hex(s))
        .map(|s| s.to_ascii_lowercase())
}

fn git_output_on_common(git_common_dir: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = git::git_command();
    cmd.arg("--git-dir").arg(git_common_dir).args(args);
    let out = git::run_command_with_timeout(cmd, git::DEFAULT_GIT_TIMEOUT)?;
    if !out.success() {
        return Err(WtfsError::GitFailed {
            command: format!("git {}", args.join(" ")),
            status: out.code,
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn git_run_on_common(git_common_dir: &Path, args: &[&str]) -> Result<()> {
    let _ = git_output_on_common(git_common_dir, args)?;
    Ok(())
}

fn collect_ref_files(
    base: &Path,
    current: &Path,
    out: &mut BTreeMap<String, String>,
) -> Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let path = entry.path();
        if ft.is_dir() {
            collect_ref_files(base, &path, out)?;
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(base)
                .map_err(|e| WtfsError::Other(e.to_string()))?
                .to_string_lossy()
                .into_owned();
            if let Ok(content) = read_bounded_regular_file(&path) {
                out.insert(rel, content.trim().to_owned());
            }
        }
    }
    Ok(())
}

fn copy_regular_tree(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_regular_tree(&src_path, &dst_path)?;
        } else if ft.is_file() {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn is_40_hex(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn hex_encode_20(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(40);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo(dir: &Path) -> PathBuf {
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git::git_run(
            &["init", "-q", "-b", "main", repo.to_str().unwrap()],
            None,
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        fs::write(repo.join("hello.txt"), "hello\n").unwrap();
        git::git_run(&["add", "-A"], Some(&repo), git::DEFAULT_GIT_TIMEOUT).unwrap();
        git::git_run(
            &[
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "user.name=test",
                "commit",
                "-q",
                "-m",
                "init",
            ],
            Some(&repo),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        repo
    }

    #[test]
    fn verify_dot_git_accepts_real_worktree_and_rejects_tampering() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo(tmp.path());
        let common = repo.join(".git");
        let wt = repo.join(".tower/worktrees/wt-1");
        fs::create_dir_all(wt.parent().unwrap()).unwrap();
        git::git_run(
            &["worktree", "add", "--detach", wt.to_str().unwrap(), "HEAD"],
            Some(&repo),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();

        // 合法 worktree 通过纯 Rust 双向校验。
        let wt_gitdir = verify_worktree_dot_git(&wt, &common).unwrap();
        assert!(wt_gitdir.ends_with("worktrees/wt-1"));

        // 篡改 .git 指向工作区内部伪造目录 → 立即被拦截（绝不调用 git -C <wt>）。
        let evil = wt.join(".evil-git");
        fs::create_dir_all(&evil).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}", evil.display())).unwrap();
        assert!(verify_worktree_dot_git(&wt, &common).is_err());

        // 替换为符号链接 → 立即被拦截。
        fs::remove_file(wt.join(".git")).unwrap();
        std::os::unix::fs::symlink(&wt_gitdir, wt.join(".git")).unwrap();
        assert!(verify_worktree_dot_git(&wt, &common).is_err());
    }

    #[test]
    fn quarantine_promotes_valid_objects_blocks_hijack_and_rejects_corrupt_sha1() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo(tmp.path());
        let common = repo.join(".git");
        let main_before = git::resolve_commit(&repo, "main").unwrap();

        let wt = repo.join(".tower/worktrees/wt-q");
        fs::create_dir_all(wt.parent().unwrap()).unwrap();
        git::git_run(
            &[
                "worktree",
                "add",
                "-b",
                "task-q",
                wt.to_str().unwrap(),
                "HEAD",
            ],
            Some(&repo),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        let wt_gitdir = verify_worktree_dot_git(&wt, &common).unwrap();
        let initial = read_initial_head_state(&wt_gitdir, &common).unwrap();
        assert_eq!(initial.branch.as_deref(), Some("task-q"));

        let sb_dir = common.join("wtfs/sandbox/wt-q");
        let _prepared = prepare_sandbox_dir(&sb_dir, &repo, &common, &wt_gitdir, "wt-q").unwrap();

        // 1) 在隔离对象库写入一个合法新 commit 对象，同时模拟沙箱篡改私有 refs/heads/main 与合法更新 task-q。
        let mut cmd = git::git_command();
        cmd.arg("--git-dir")
            .arg(&common)
            .args(["commit-tree", "HEAD^{tree}", "-p", &main_before, "-m", "from-sandbox"])
            .env("GIT_OBJECT_DIRECTORY", sb_dir.join("objects"))
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", common.join("objects"))
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid");
        let out = git::run_command_with_timeout(cmd, git::DEFAULT_GIT_TIMEOUT).unwrap();
        assert!(out.success());
        let new_commit = String::from_utf8_lossy(&out.stdout).trim().to_owned();

        fs::write(sb_dir.join("refs/heads/task-q"), format!("{new_commit}\n")).unwrap();
        fs::write(sb_dir.join("refs/heads/main"), format!("{new_commit}\n")).unwrap();

        let report = promote_sandbox_git(&sb_dir, &common, &wt_gitdir, &initial).unwrap();
        assert_eq!(report.promoted_objects, 1);
        assert_eq!(report.updated_branch.as_deref(), Some("task-q"));
        assert!(
            report
                .blocked_ref_mutations
                .iter()
                .any(|m| m == "refs/heads/main"),
            "应记录并拦下对 main 的越权修改: {:?}",
            report.blocked_ref_mutations
        );
        // 宿主 main 纹丝不动，task-q 已原子提升到 new_commit。
        assert_eq!(git::resolve_commit(&repo, "main").unwrap(), main_before);
        assert_eq!(git::resolve_commit(&repo, "task-q").unwrap(), new_commit);

        // 2) 伪造松散对象文件名（SHA-1 不匹配）→ 必须直接拒绝并报错。
        let bad_dir = sb_dir.join("objects/aa");
        fs::create_dir_all(&bad_dir).unwrap();
        // 复制刚生成的合法 zlib 对象到错误哈希文件名下。
        let real_obj = sb_dir.join("objects").join(&new_commit[..2]).join(&new_commit[2..]);
        let fake_oid = "aa00000000000000000000000000000000000000";
        fs::copy(&real_obj, bad_dir.join(&fake_oid[2..])).unwrap();
        let err = promote_sandbox_git(&sb_dir, &common, &wt_gitdir, &initial).unwrap_err();
        assert!(
            err.to_string().contains("SHA-1") || err.to_string().contains("校验失败"),
            "篡改对象名必须被拦截: {err}"
        );
    }
}
