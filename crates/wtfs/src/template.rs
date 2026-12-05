//! 模板池：`manifest.bin` 紧凑清单、flock 单飞构建、冷启动全量与 prev→next
//! 增量 CoW 演进（规格 §3.3）。
//!
//! 构建流程（`ensure_template`）：
//! 1. 命中快路径（无锁）：`templates/<commit>/READY` 校验通过即刷新 LRU 时间戳
//!    返回复用；
//! 2. 并发单飞：`locks/template-<commit>.lock` 上 [`FileLock`](crate::fs_ops::FileLock)
//!    排他锁，拿锁后二次检查；
//! 3. 在 `templates/.tmp-<pid>-<seq>-<commit>/` 内构建（Drop 守卫兜底清理）：
//!    - **热启动增量**：`FICLONE` 克隆 `templates/<prev>/tree` 后以临时
//!      `GIT_INDEX_FILE` 增量检出，只覆写 `prev..commit` 变动的少量文件；
//!    - **冷启动全量**：临时 linked worktree 检出（复用 `.gitattributes`/LFS
//!      filter 语义）后摘除 `.git` 指针与其 admin 目录；
//! 4. 全树锚定 [`FIXED_EPOCH_SECS`](crate::fs_ops::FIXED_EPOCH_SECS)、固化
//!    `manifest.bin`、写 `READY`（fdatasync）、原子 rename 就位并更新 `latest`。
//!
//! 增量检出（规格 §3.3）：`git read-tree <prev>`（index := prev 树，此时条目
//! 不带 stat 数据）→ `git update-index --refresh`（为磁盘上与 prev 逐字节一致
//! 的 FICLONE 克隆填充 stat 缓存——这是两树合并 `verify_uptodate` 通过的前提，
//! 跳过必然报 `Entry 'x' not uptodate`；prev 树被篡改/缺失时 refresh 非零退出，
//! 上层回退冷启动）→ `git read-tree -m -u <prev> <commit>`（两树合并仅触碰
//! prev..commit 增删改的路径，未变文件保持原 inode 与物理 extent，CoW 共享
//! 不破坏）。克隆出的树先整体锚定 `FIXED_EPOCH`，refresh 记录的时间戳稳定。

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Result, WtfsError};
use crate::fs_ops;
use crate::git;
use crate::types::{
    LATEST_FILE, LOCKS_DIR, MANIFEST_FILE, MODE_EXECUTABLE, MODE_GITLINK, MODE_REGULAR,
    MODE_SYMLINK, ManifestEntry, READY_FILE, TEMPLATES_DIR, TREE_DIR, TemplateInfo,
};

/// `manifest.bin` 的 8 字节魔数（格式版本 1）。
pub const MANIFEST_MAGIC: [u8; 8] = *b"WTFSMAN1";

/// 魔数（8B）+ 大端条目数（4B）的头部总长。
const MANIFEST_HEADER_LEN: usize = 12;

/// 单条记录固定部分长度：mode(4B) + sha1(20B) + 路径长度(4B)。
const MANIFEST_RECORD_HEAD_LEN: usize = 28;

/// 模板构建临时目录的进程内唯一序号。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

// ==== manifest.bin 紧凑二进制格式 ====
//
// 布局：`b"WTFSMAN1"` + `u32::to_be(entry_count)` + 每条记录
// `u32::to_be(mode)` + 20 字节 sha1 + `u32::to_be(path.len())` + path 原始字节。
// 严格校验长度：无多余尾部字节、无截断，损坏一律 [`WtfsError::InvalidManifest`]。

/// 将清单条目以紧凑二进制格式写入 `path`（写入后 `fdatasync` 落盘）。
pub fn write_manifest(path: &Path, entries: &[ManifestEntry]) -> Result<()> {
    if entries.len() > u32::MAX as usize {
        return Err(WtfsError::InvalidManifest(format!(
            "条目数超出 u32 上限: {}",
            entries.len()
        )));
    }
    let mut buf = Vec::with_capacity(MANIFEST_HEADER_LEN + entries.len() * 64);
    buf.extend_from_slice(&MANIFEST_MAGIC);
    buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for entry in entries {
        if entry.path.len() > u32::MAX as usize {
            return Err(WtfsError::InvalidManifest(format!(
                "路径长度超出 u32 上限: {} 字节",
                entry.path.len()
            )));
        }
        buf.extend_from_slice(&entry.mode.to_be_bytes());
        buf.extend_from_slice(&entry.sha1);
        buf.extend_from_slice(&(entry.path.len() as u32).to_be_bytes());
        buf.extend_from_slice(&entry.path);
    }
    let mut file = File::create(path)?;
    file.write_all(&buf)?;
    fs_ops::fdatasync_file(&file)?;
    Ok(())
}

/// 读取并校验 `manifest.bin`；文件不存在按 `WtfsError::Io` 上抛，内容损坏按
/// [`WtfsError::InvalidManifest`] 上抛。
pub fn read_manifest(path: &Path) -> Result<Vec<ManifestEntry>> {
    let raw = std::fs::read(path)?;
    parse_manifest_bytes(&raw)
}

/// 清单字节解析（纯函数便于测试）。
fn parse_manifest_bytes(raw: &[u8]) -> Result<Vec<ManifestEntry>> {
    if raw.len() < MANIFEST_HEADER_LEN || raw[..8] != MANIFEST_MAGIC {
        return Err(WtfsError::InvalidManifest(
            "魔数或文件头不合法（应为 WTFSMAN1 + u32 条目数）".into(),
        ));
    }
    let count = u32::from_be_bytes(raw[8..MANIFEST_HEADER_LEN].try_into().unwrap()) as usize;
    let mut cursor = MANIFEST_HEADER_LEN;
    // with_capacity 设上限防患伪造 count 导致的预分配放大。
    let mut entries = Vec::with_capacity(count.min(1 << 20));
    for _ in 0..count {
        let head = raw
            .get(cursor..cursor + MANIFEST_RECORD_HEAD_LEN)
            .ok_or_else(|| WtfsError::InvalidManifest("记录头被截断".into()))?;
        cursor += MANIFEST_RECORD_HEAD_LEN;
        let mode = u32::from_be_bytes(head[..4].try_into().unwrap());
        let sha1: [u8; 20] = head[4..24].try_into().unwrap();
        let path_len = u32::from_be_bytes(head[24..28].try_into().unwrap()) as usize;
        let path = raw
            .get(cursor..cursor + path_len)
            .ok_or_else(|| WtfsError::InvalidManifest("路径字节被截断".into()))?
            .to_vec();
        cursor += path_len;
        entries.push(ManifestEntry { path, mode, sha1 });
    }
    if cursor != raw.len() {
        return Err(WtfsError::InvalidManifest(format!(
            "存在 {} 字节多余尾部数据",
            raw.len() - cursor
        )));
    }
    Ok(entries)
}

/// 解析 `git ls-tree -r -z <commit>` 输出（每条
/// `<octal-mode> <type> <40-hex-sha>\t<path>\0`）为清单条目。
///
/// 二进制安全：路径不必是 UTF-8，原始字节原样保留。仅保留
/// `MODE_REGULAR`/`MODE_EXECUTABLE`/`MODE_SYMLINK`/`MODE_GITLINK` 四种 index
/// mode（`ls-tree -r` 不输出 tree 条目），并按 Git index 字节序
/// （路径字典序）排序。
pub fn parse_ls_tree_z(raw: &[u8]) -> Result<Vec<ManifestEntry>> {
    let mut entries = Vec::new();
    for record in raw.split(|&byte| byte == 0) {
        if record.is_empty() {
            continue; // 末尾 NUL 产生的空段。
        }
        entries.push(parse_ls_tree_record(record)?);
    }
    // ls-tree 输出本身有序，重排是对 index 字节序契约的防御性保证。
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn parse_ls_tree_record(record: &[u8]) -> Result<ManifestEntry> {
    let tab = record
        .iter()
        .position(|&byte| byte == b'\t')
        .ok_or_else(|| WtfsError::InvalidManifest("ls-tree 记录缺少 TAB 分隔符".into()))?;
    let (meta, path) = (&record[..tab], &record[tab + 1..]);
    let mut fields = meta.splitn(4, |&byte| byte == b' ');
    let mode_bytes = fields.next().unwrap_or_default();
    let type_bytes = fields.next().unwrap_or_default();
    let sha_bytes = fields.next().unwrap_or_default();
    if fields.next().is_some() || mode_bytes.is_empty() || sha_bytes.is_empty() {
        return Err(WtfsError::InvalidManifest(format!(
            "ls-tree 记录元数据字段不合法: {:?}",
            String::from_utf8_lossy(meta)
        )));
    }
    let mode = parse_octal_mode(mode_bytes)?;
    if !matches!(
        mode,
        MODE_REGULAR | MODE_EXECUTABLE | MODE_SYMLINK | MODE_GITLINK
    ) {
        return Err(WtfsError::InvalidManifest(format!(
            "未知 index mode: {mode:o}"
        )));
    }
    match type_bytes {
        b"blob" | b"commit" => {}
        other => {
            return Err(WtfsError::InvalidManifest(format!(
                "ls-tree -r 不应输出类型 {other:?}"
            )));
        }
    }
    let sha1 = decode_sha1_hex(sha_bytes)?;
    Ok(ManifestEntry {
        path: path.to_vec(),
        mode,
        sha1,
    })
}

fn parse_octal_mode(bytes: &[u8]) -> Result<u32> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| WtfsError::InvalidManifest("mode 非合法 UTF-8".into()))?;
    u32::from_str_radix(text, 8)
        .map_err(|_| WtfsError::InvalidManifest(format!("mode 非合法八进制: {text:?}")))
}

fn decode_sha1_hex(bytes: &[u8]) -> Result<[u8; 20]> {
    if bytes.len() != 40 {
        return Err(WtfsError::InvalidManifest(format!(
            "sha1 应为 40 位 hex: {:?}",
            String::from_utf8_lossy(bytes)
        )));
    }
    let mut out = [0u8; 20];
    for (index, chunk) in bytes.chunks_exact(2).enumerate() {
        let high = hex_nibble(chunk[0])?;
        let low = hex_nibble(chunk[1])?;
        out[index] = high << 4 | low;
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(WtfsError::InvalidManifest(format!(
            "非法 hex 字符: {byte:02x}"
        ))),
    }
}

// ==== 模板池 ====

/// 已就绪模板的完整定位信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyTemplate {
    pub commit: String,
    pub template_dir: PathBuf,
    pub tree_path: PathBuf,
    pub manifest_path: PathBuf,
    pub ready_path: PathBuf,
    pub entry_count: u64,
    /// `true` = 命中既有缓存（快路径 / 锁后二次检查 / 并发竞态复用）。
    pub reused: bool,
    /// 增量构建时的基线 commit（`Some(prev)`）；冷启动为 `None`。
    pub created_from: Option<String>,
}

/// 校验通过的就绪模板内部视图。
struct ValidTemplate {
    template_dir: PathBuf,
    ready_path: PathBuf,
    entry_count: u64,
}

impl ValidTemplate {
    fn into_ready(self, commit: &str, reused: bool, created_from: Option<String>) -> ReadyTemplate {
        ReadyTemplate {
            commit: commit.to_owned(),
            tree_path: self.template_dir.join(TREE_DIR),
            manifest_path: self.template_dir.join(MANIFEST_FILE),
            ready_path: self.ready_path,
            template_dir: self.template_dir,
            entry_count: self.entry_count,
            reused,
            created_from,
        }
    }
}

/// 构建期清理守卫：任何失败路径自动删除 `.tmp-*` 临时目录与遗留的临时
/// linked worktree（树目录删除后以 `git worktree prune` 回收 admin 元数据），
/// 保证零残留。成功路径将字段置空解除武装。
struct BuildGuard {
    repo_root: PathBuf,
    tmp_dir: Option<PathBuf>,
    wt_tree: Option<PathBuf>,
}

impl Drop for BuildGuard {
    fn drop(&mut self) {
        if let Some(tree) = self.wt_tree.take() {
            let _ = std::fs::remove_dir_all(tree);
            let _ = git::git_run(
                &["worktree", "prune"],
                Some(&self.repo_root),
                git::DEFAULT_GIT_TIMEOUT,
            );
        }
        if let Some(tmp) = self.tmp_dir.take() {
            let _ = std::fs::remove_dir_all(tmp);
        }
    }
}

/// 模板池句柄：主仓根 / git 公共目录 / store 根三元组不可变，`&self` 并发安全。
#[derive(Clone, Debug)]
pub struct TemplatePool {
    repo_root: PathBuf,
    git_common_dir: PathBuf,
    store_root: PathBuf,
}

impl TemplatePool {
    pub fn new(
        repo_root: impl Into<PathBuf>,
        git_common_dir: impl Into<PathBuf>,
        store_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            repo_root: fs_ops::normalize_path(&repo_root.into()),
            git_common_dir: fs_ops::normalize_path(&git_common_dir.into()),
            store_root: fs_ops::normalize_path(&store_root.into()),
        }
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn git_common_dir(&self) -> &Path {
        &self.git_common_dir
    }

    pub fn store_root(&self) -> &Path {
        &self.store_root
    }

    /// 模板池根目录 `<store_root>/templates/`。
    pub fn templates_dir(&self) -> PathBuf {
        self.store_root.join(TEMPLATES_DIR)
    }

    /// flock 锁目录 `<store_root>/locks/`。
    pub fn locks_dir(&self) -> PathBuf {
        self.store_root.join(LOCKS_DIR)
    }

    /// 单个 commit 的模板目录 `<store_root>/templates/<commit>/`。
    pub fn template_dir(&self, commit_sha: &str) -> PathBuf {
        self.templates_dir().join(commit_sha)
    }

    /// 确保指定 commit 的就绪模板存在并返回定位信息。
    ///
    /// 无锁快路径 → flock 单飞（拿锁后二次检查）→ `.tmp-*` 内构建 → 原子发布。
    pub fn ensure_template(&self, commit_sha: &str) -> Result<ReadyTemplate> {
        validate_commit_sha(commit_sha)?;
        // 1. 无锁快路径。
        if let Some(existing) = self.valid_template(commit_sha) {
            let _ = fs_ops::touch_mtime_now(&existing.ready_path);
            return Ok(existing.into_ready(commit_sha, true, None));
        }
        // 2. 并发单飞锁；拿锁后二次检查（其他 worker 可能已建好）。
        let lock_path = self.locks_dir().join(format!("template-{commit_sha}.lock"));
        let _lock = fs_ops::FileLock::acquire_exclusive(&lock_path)?;
        if let Some(existing) = self.valid_template(commit_sha) {
            let _ = fs_ops::touch_mtime_now(&existing.ready_path);
            return Ok(existing.into_ready(commit_sha, true, None));
        }
        // 3. 单飞构建。
        self.build_template(commit_sha)
    }

    /// 最近一次成功构建的 commit（`templates/latest`）；不存在或内容非法时
    /// 返回 `None`。
    pub fn read_latest(&self) -> Option<String> {
        let raw = std::fs::read_to_string(self.templates_dir().join(LATEST_FILE)).ok()?;
        let commit = raw.trim();
        is_valid_commit_sha(commit).then(|| commit.to_owned())
    }

    /// 列出模板池内全部模板（供 `wtfs status`）：按 `created_at_s` 倒序、
    /// commit 升序。仅统计 40 位小写 hex 命名的目录；`.tmp-*` / `.latest.tmp-*`
    /// 等中间产物被跳过。
    pub fn list_templates(&self) -> Result<Vec<TemplateInfo>> {
        let templates_dir = self.templates_dir();
        let mut templates = Vec::new();
        let read_dir = match std::fs::read_dir(&templates_dir) {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(templates),
            Err(err) => return Err(err.into()),
        };
        for entry in read_dir {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !is_valid_commit_sha(name) || !entry.path().is_dir() {
                continue;
            }
            let valid = self.valid_template(name);
            let ready = valid.is_some();
            let entry_count = valid.as_ref().map(|template| template.entry_count);
            let ready_path = self.template_dir(name).join(READY_FILE);
            let created_at_s = std::fs::metadata(&ready_path).ok().and_then(|meta| {
                meta.modified()
                    .ok()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|since_epoch| since_epoch.as_secs() as i64)
            });
            templates.push(TemplateInfo {
                commit: name.to_owned(),
                path: entry.path(),
                ready,
                created_at_s,
                entry_count,
            });
        }
        templates.sort_by(|a, b| {
            b.created_at_s
                .cmp(&a.created_at_s)
                .then_with(|| a.commit.cmp(&b.commit))
        });
        Ok(templates)
    }

    /// READY 校验：内容 `commit=<sha>` 匹配且 `manifest.bin` 存在、`tree/` 为目录。
    fn valid_template(&self, commit_sha: &str) -> Option<ValidTemplate> {
        let template_dir = self.template_dir(commit_sha);
        let ready_path = template_dir.join(READY_FILE);
        let raw = std::fs::read_to_string(&ready_path).ok()?;
        let (ready_commit, entry_count) = parse_ready_content(&raw)?;
        if ready_commit != commit_sha {
            return None;
        }
        if !template_dir.join(MANIFEST_FILE).is_file() {
            return None;
        }
        if !template_dir.join(TREE_DIR).is_dir() {
            return None;
        }
        Some(ValidTemplate {
            template_dir,
            ready_path,
            entry_count,
        })
    }

    /// 单飞构建（调用方必须已持 `template-<commit>.lock`）。
    fn build_template(&self, commit_sha: &str) -> Result<ReadyTemplate> {
        std::fs::create_dir_all(self.templates_dir())?;
        let tmp_dir = self.templates_dir().join(format!(
            ".tmp-{}-{}-{commit_sha}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed),
        ));
        let mut guard = BuildGuard {
            repo_root: self.repo_root.clone(),
            tmp_dir: Some(tmp_dir.clone()),
            wt_tree: None,
        };
        std::fs::create_dir_all(&tmp_dir)?;
        let tmp_tree = tmp_dir.join(TREE_DIR);
        let tmp_index = tmp_dir.join("tmp.index");
        let mut created_from = None;

        // 热启动增量：prev 模板有效且非本 commit 时，CoW 克隆 prev 树后增量检出。
        let prev = self.read_latest().filter(|prev| prev != commit_sha);
        if let Some(prev) = prev.filter(|prev| self.valid_template(prev).is_some()) {
            match self.build_incremental_tree(&tmp_tree, &tmp_index, &prev, commit_sha) {
                Ok(()) => created_from = Some(prev),
                Err(_incremental_error) => {
                    // 任何失败（prev 树被篡改、检出冲突等）→ 清理半成品树，回退冷启动。
                    let _ = std::fs::remove_dir_all(&tmp_tree);
                }
            }
        }
        // 无论增量成败，发布前一律移除临时 index 脚手架（含回退冷启动路径，
        // 避免 tmp.index 随模板目录一起被 rename 发布）。
        remove_index_scaffold(&tmp_index);
        if created_from.is_none() {
            self.build_cold_tree(&mut guard, &tmp_tree, commit_sha)?;
        }

        // 锚定固定历史 mtime，杜绝后续 DIRC v2 合成的 racily-clean 退化。
        anchor_tree_mtime(&tmp_tree)?;

        // 固化 manifest.bin（一次 ls-tree，之后 worktree-add 无需再 fork git）。
        let raw_ls_tree = git::git_output_bytes(
            &["ls-tree", "-r", "-z", commit_sha],
            Some(&self.repo_root),
            git::DEFAULT_GIT_TIMEOUT,
        )?;
        let entries = parse_ls_tree_z(&raw_ls_tree)?;
        write_manifest(&tmp_dir.join(MANIFEST_FILE), &entries)?;

        // READY 原子就绪标记（内容自校验 + fdatasync）。
        let ready_path = tmp_dir.join(READY_FILE);
        {
            let mut ready = File::create(&ready_path)?;
            ready.write_all(
                format!("commit={commit_sha}\nentries={}\n", entries.len()).as_bytes(),
            )?;
            fs_ops::fdatasync_file(&ready)?;
        }

        // 原子发布：rename 临时目录为模板目录。
        let final_dir = self.template_dir(commit_sha);
        if std::fs::rename(&tmp_dir, &final_dir).is_err() {
            // 极罕见并发竞态：目标已存在——有效则直接复用，损坏则覆盖重建。
            if let Some(existing) = self.valid_template(commit_sha) {
                return Ok(existing.into_ready(commit_sha, true, None));
            }
            if final_dir.is_dir() {
                std::fs::remove_dir_all(&final_dir)?;
            } else if final_dir.exists() {
                std::fs::remove_file(&final_dir)?;
            }
            std::fs::rename(&tmp_dir, &final_dir)?;
        }
        guard.tmp_dir = None; // 已 rename 走，勿再清理。

        // 原子更新 latest（临时文件 + fdatasync + rename）。
        self.write_latest(commit_sha)?;

        Ok(ReadyTemplate {
            commit: commit_sha.to_owned(),
            template_dir: final_dir.clone(),
            tree_path: final_dir.join(TREE_DIR),
            manifest_path: final_dir.join(MANIFEST_FILE),
            ready_path: final_dir.join(READY_FILE),
            entry_count: entries.len() as u64,
            reused: false,
            created_from,
        })
    }

    /// 热启动增量路径：FICLONE 克隆 prev 树 + 临时 index 增量检出。
    fn build_incremental_tree(
        &self,
        tmp_tree: &Path,
        tmp_index: &Path,
        prev: &str,
        commit: &str,
    ) -> Result<()> {
        self.clone_prev_tree(tmp_tree, prev)?;
        self.merge_incremental(tmp_tree, tmp_index, prev, commit)?;
        remove_index_scaffold(tmp_index);
        Ok(())
    }

    /// 把 `templates/<prev>/tree` FICLONE 克隆到 `tmp_tree` 并预锚定
    /// [`FIXED_EPOCH_SECS`]（常规文件 `fs_ops::ficlone` + 保留权限，符号链接
    /// 原样重建；预锚定让 `update-index --refresh` 记录稳定的历史时间戳）。
    fn clone_prev_tree(&self, tmp_tree: &Path, prev: &str) -> Result<()> {
        let prev_tree = self.template_dir(prev).join(TREE_DIR);
        clone_tree_reflink(&prev_tree, tmp_tree)?;
        anchor_tree_mtime(tmp_tree)
    }

    /// 热启动增量合并：`read-tree <prev>` → `update-index --refresh` →
    /// `read-tree -m -u <prev> <commit>`（规格 §3.3 原设计）。
    ///
    /// 从树直接读出的 index 条目不带任何 stat 数据；跳过 refresh 直接两树合并
    /// 时 `verify_uptodate` 必然拒绝（`Entry 'x' not uptodate. Cannot merge.`）。
    /// `update-index --refresh` 为磁盘上与 prev 内容一致的文件填充 stat 缓存
    /// （worktree 是 prev 树的逐字节 FICLONE 克隆，恒全部一致 → 退出码 0；
    /// prev 树被篡改/文件缺失时非零退出 → 上层回退冷启动）。随后的两树合并
    /// 只覆写/检出/删除 prev..commit 增删改的路径，**未变文件保持原 inode 与
    /// 物理 extent**（CoW 共享不破坏）。
    fn merge_incremental(
        &self,
        tmp_tree: &Path,
        tmp_index: &Path,
        prev: &str,
        commit: &str,
    ) -> Result<()> {
        let mut cmd = git::git_command();
        cmd.env("GIT_DIR", &self.git_common_dir)
            .env("GIT_INDEX_FILE", tmp_index)
            .env("GIT_WORK_TREE", tmp_tree)
            .args([OsStr::new("read-tree"), OsStr::new(prev)]);
        git_run_env(cmd)?;

        let mut cmd = git::git_command();
        cmd.env("GIT_DIR", &self.git_common_dir)
            .env("GIT_INDEX_FILE", tmp_index)
            .env("GIT_WORK_TREE", tmp_tree)
            .args([OsStr::new("update-index"), OsStr::new("--refresh")]);
        git_run_env(cmd)?;

        let mut cmd = git::git_command();
        cmd.env("GIT_DIR", &self.git_common_dir)
            .env("GIT_INDEX_FILE", tmp_index)
            .env("GIT_WORK_TREE", tmp_tree)
            .args([
                OsStr::new("read-tree"),
                OsStr::new("-m"),
                OsStr::new("-u"),
                OsStr::new(prev),
                OsStr::new(commit),
            ]);
        git_run_env(cmd)?;
        Ok(())
    }

    /// 冷启动全量路径：临时 linked worktree 检出后摘除 `.git` 与 admin 目录，
    /// 绝不动 `<tmp>/tree` 源码本身。
    fn build_cold_tree(&self, guard: &mut BuildGuard, tmp_tree: &Path, commit: &str) -> Result<()> {
        guard.wt_tree = Some(tmp_tree.to_path_buf());
        git::git_run(
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                tmp_tree.as_os_str(),
                OsStr::new(commit),
            ],
            Some(&self.repo_root),
            git::DEFAULT_GIT_TIMEOUT,
        )?;
        // 从 <tmp>/tree/.git 指针文件取 admin 目录（<git_common_dir>/worktrees/<id>）。
        let dot_git = tmp_tree.join(".git");
        let admin_dir = worktree_admin_dir(&dot_git)?;
        std::fs::remove_file(&dot_git)?;
        std::fs::remove_dir_all(&admin_dir)?;
        // prune 兜底同步 .git/worktrees 元数据。
        git::git_run(
            &["worktree", "prune"],
            Some(&self.repo_root),
            git::DEFAULT_GIT_TIMEOUT,
        )?;
        guard.wt_tree = None;
        Ok(())
    }

    /// 原子更新 `templates/latest`：先写 `.latest.tmp-*` + `fdatasync` 再 rename。
    fn write_latest(&self, commit_sha: &str) -> Result<()> {
        let tmp_path = self.templates_dir().join(format!(
            ".latest.tmp-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed),
        ));
        {
            let mut file = File::create(&tmp_path)?;
            file.write_all(format!("{commit_sha}\n").as_bytes())?;
            fs_ops::fdatasync_file(&file)?;
        }
        std::fs::rename(&tmp_path, self.templates_dir().join(LATEST_FILE))?;
        Ok(())
    }
}

// ==== 构建辅助 ====

/// 删除增量检出的临时 index 脚手架（`tmp.index` 与 `update-index` 可能遗留的
/// `tmp.index.lock`）：无论增量成败都必须在发布前移除，避免随模板目录一起被
/// rename 发布。
fn remove_index_scaffold(tmp_index: &Path) {
    let _ = std::fs::remove_file(tmp_index);
    let mut lock = tmp_index.to_path_buf();
    lock.as_mut_os_string().push(".lock");
    let _ = std::fs::remove_file(&lock);
}

/// 执行已配好 `GIT_*` 环境的 git 命令（经 [`git::run_command_with_timeout`]），
/// 非零退出映射为 [`WtfsError::GitFailed`]。
fn git_run_env(cmd: Command) -> Result<()> {
    let mut display = String::from("git");
    for arg in cmd.get_args() {
        display.push(' ');
        display.push_str(&arg.to_string_lossy());
    }
    let output = git::run_command_with_timeout(cmd, git::DEFAULT_GIT_TIMEOUT)?;
    if !output.success() {
        return Err(WtfsError::GitFailed {
            command: display,
            status: output.code,
            stderr: String::from_utf8_lossy(&output.stderr)
                .trim_end()
                .to_owned(),
        });
    }
    Ok(())
}

/// 递归把 `src_root` 的树克隆到 `dst_root`：常规文件走 [`fs_ops::ficlone`]
/// （同盘 reflink，零数据块复制）并保留权限位，符号链接原样重建，目录递归创建。
fn clone_tree_reflink(src_root: &Path, dst_root: &Path) -> Result<()> {
    std::fs::create_dir_all(dst_root)?;
    for entry in std::fs::read_dir(src_root)? {
        let entry = entry?;
        let src = entry.path();
        let dst = dst_root.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            let target = std::fs::read_link(&src)?;
            std::os::unix::fs::symlink(target, &dst)?;
        } else if file_type.is_dir() {
            clone_tree_reflink(&src, &dst)?;
        } else if file_type.is_file() {
            let src_file = File::open(&src)?;
            let mode = src_file.metadata()?.permissions().mode();
            let dst_file = File::create(&dst)?;
            fs_ops::ficlone(&dst_file, &src_file)?;
            fs_ops::fchmod_mode(&dst_file, mode)?;
        }
        // 其余类型（FIFO/socket/设备）不可能出现在 git 树内，跳过。
    }
    Ok(())
}

/// 递归锚定树内全部常规文件与符号链接的 mtime 为 [`FIXED_EPOCH_SECS`]。
fn anchor_tree_mtime(root: &Path) -> Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            fs_ops::set_fixed_mtime_path(&path)?;
        } else if file_type.is_dir() {
            anchor_tree_mtime(&path)?;
        } else if file_type.is_file() {
            let file = File::open(&path)?;
            fs_ops::set_fixed_mtime_fd(&file)?;
        }
    }
    Ok(())
}

/// 解析 linked worktree 的 `.git` 指针文件（`gitdir: <路径>`）为 admin 目录。
fn worktree_admin_dir(dot_git_file: &Path) -> Result<PathBuf> {
    let content = std::fs::read_to_string(dot_git_file)
        .map_err(|err| WtfsError::Other(format!("读取 worktree .git 指针失败: {err}")))?;
    let target = content
        .trim()
        .strip_prefix("gitdir:")
        .ok_or_else(|| WtfsError::Other(format!(".git 指针内容不合法: {content:?}")))?;
    let target = PathBuf::from(target.trim());
    if target.is_absolute() {
        Ok(target)
    } else {
        // 兼容相对指针（git 实际写入绝对路径，此处防御性处理）。
        let base = dot_git_file.parent().unwrap_or(Path::new("."));
        Ok(fs_ops::normalize_path(&base.join(target)))
    }
}

// ==== 校验与解析 ====

fn is_valid_commit_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_commit_sha(sha: &str) -> Result<()> {
    if is_valid_commit_sha(sha) {
        Ok(())
    } else {
        Err(WtfsError::Other(format!(
            "commit sha 必须为 40 位小写十六进制: {sha:?}"
        )))
    }
}

/// 解析 READY 内容 `commit=<sha>\nentries=<n>\n`。
fn parse_ready_content(raw: &str) -> Option<(String, u64)> {
    let mut commit = None;
    let mut entries = None;
    for line in raw.lines() {
        if let Some(value) = line.strip_prefix("commit=") {
            commit = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("entries=") {
            entries = value.parse().ok();
        }
    }
    Some((commit?, entries?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_ops::FIXED_EPOCH_SECS;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::sync::Barrier;
    use std::thread;

    /// XFS（支持 FICLONE）测试临时根：workspace 的 `target/test-tmp`
    /// （`/tmp` 是 tmpfs；TempDir 自动清理，不污染仓库根）。
    /// `normalize_path` 消除 `../..`，与 git 输出的规范化路径保持一致。
    fn cow_test_root() -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        std::fs::create_dir_all(&root).unwrap();
        fs_ops::normalize_path(&root)
    }

    fn cow_tempdir(label: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("wtfs-template-{label}-"))
            .tempdir_in(cow_test_root())
            .unwrap()
    }

    fn git_run(args: &[&str], cwd: Option<&Path>) {
        git::git_run(args, cwd, git::DEFAULT_GIT_TIMEOUT).unwrap();
    }

    fn commit_all(repo: &Path, message: &str) -> String {
        git_run(&["add", "-A"], Some(repo));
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
                message,
            ],
            Some(repo),
        );
        git::resolve_commit(repo, "HEAD").unwrap()
    }

    /// 建最小测试仓库（常规 + 子目录 + 可执行文件）与配套模板池。
    fn init_pool(label: &str) -> (tempfile::TempDir, PathBuf, TemplatePool) {
        let dir = cow_tempdir(label);
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_run(&["init", "-q", "-b", "main", repo.to_str().unwrap()], None);
        std::fs::write(repo.join("a.txt"), "alpha\n").unwrap();
        std::fs::write(repo.join("b.txt"), "bye\n").unwrap();
        std::fs::create_dir_all(repo.join("dir")).unwrap();
        std::fs::write(repo.join("dir/c.txt"), "shared\n").unwrap();
        let exec = repo.join("exec.sh");
        std::fs::write(&exec, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).unwrap();
        commit_all(&repo, "init");
        std::fs::create_dir_all(repo.join(".tower/comms")).unwrap();
        let git_common_dir = fs_ops::normalize_path(&repo.join(".git"));
        let pool = TemplatePool::new(
            fs_ops::normalize_path(&repo),
            git_common_dir.clone(),
            git_common_dir.join("wtfs"),
        );
        (dir, repo, pool)
    }

    fn assert_no_tmp_residue(pool: &TemplatePool) {
        for entry in std::fs::read_dir(pool.templates_dir()).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let bytes = name.as_encoded_bytes();
            assert!(
                !bytes.starts_with(b".tmp-") && !bytes.starts_with(b".latest.tmp-"),
                "模板池不得有临时残留: {name:?}"
            );
            // 发布的模板目录内不得有 index 脚手架（含回退冷启动路径）。
            if entry.file_type().unwrap().is_dir() {
                assert!(
                    !entry.path().join("tmp.index").exists(),
                    "{name:?} 不应含 tmp.index"
                );
                assert!(
                    !entry.path().join("tmp.index.lock").exists(),
                    "{name:?} 不应含 tmp.index.lock"
                );
            }
        }
    }

    /// 当前测试根目录所在文件系统是否支持 CoW（FICLONE）；非 CoW 环境（ext4 等）
    /// 下增量克隆必然失败回退，相关断言应跳过。
    fn cow_fs_available() -> bool {
        fs_ops::fs_type_name(&cow_test_root())
            .map(|fs| fs_ops::COW_FS_TYPES.contains(&fs.as_str()))
            .unwrap_or(false)
    }

    #[test]
    fn manifest_bin_round_trip_binary_safe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.bin");
        let entries = vec![
            ManifestEntry {
                path: b"\xff\xfe\x9d\xf1.txt".to_vec(),
                mode: MODE_REGULAR,
                sha1: [0xab; 20],
            },
            ManifestEntry {
                path: b"exec.sh".to_vec(),
                mode: MODE_EXECUTABLE,
                sha1: [0x01; 20],
            },
            ManifestEntry {
                path: b"lnk".to_vec(),
                mode: MODE_SYMLINK,
                sha1: [0x02; 20],
            },
            ManifestEntry {
                path: b"sub".to_vec(),
                mode: MODE_GITLINK,
                sha1: [0x33; 20],
            },
        ];
        write_manifest(&path, &entries).unwrap();
        assert_eq!(read_manifest(&path).unwrap(), entries);
        // 字节级：魔数 + 大端条目数。
        let raw = std::fs::read(&path).unwrap();
        assert!(raw.starts_with(&MANIFEST_MAGIC));
        assert_eq!(&raw[8..12], &4u32.to_be_bytes());
    }

    #[test]
    fn manifest_bin_empty_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.bin");
        write_manifest(&path, &[]).unwrap();
        assert_eq!(read_manifest(&path).unwrap(), Vec::<ManifestEntry>::new());
    }

    #[test]
    fn manifest_bin_corruption_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.bin");
        let entry = ManifestEntry {
            path: b"a.txt".to_vec(),
            mode: MODE_REGULAR,
            sha1: [0; 20],
        };
        write_manifest(&path, &[entry]).unwrap();
        let raw = std::fs::read(&path).unwrap();

        // 坏魔数。
        let mut bad_magic = raw.clone();
        bad_magic[0] = b'X';
        std::fs::write(&path, &bad_magic).unwrap();
        assert!(matches!(
            read_manifest(&path),
            Err(WtfsError::InvalidManifest(_))
        ));

        // 截断（砍掉尾部路径字节）。
        std::fs::write(&path, &raw[..raw.len() - 2]).unwrap();
        assert!(matches!(
            read_manifest(&path),
            Err(WtfsError::InvalidManifest(_))
        ));

        // 多余尾部字节。
        let mut trailing = raw.clone();
        trailing.push(0);
        std::fs::write(&path, &trailing).unwrap();
        assert!(matches!(
            read_manifest(&path),
            Err(WtfsError::InvalidManifest(_))
        ));

        // 过短头部。
        std::fs::write(&path, b"WTFS").unwrap();
        assert!(matches!(
            read_manifest(&path),
            Err(WtfsError::InvalidManifest(_))
        ));
    }

    #[test]
    fn parse_ls_tree_z_keeps_raw_bytes_and_sorts() {
        const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
        let mut raw: Vec<u8> = Vec::new();
        raw.extend_from_slice(b"100644 blob 0123456789abcdef0123456789abcdef01234567\tz.txt\0");
        raw.extend_from_slice(b"100755 blob 0123456789abcdef0123456789abcdef01234567\texec.sh\0");
        raw.extend_from_slice(b"120000 blob 0123456789abcdef0123456789abcdef01234567\tlnk\0");
        raw.extend_from_slice(b"160000 commit 0123456789abcdef0123456789abcdef01234567\tsub\0");
        raw.extend_from_slice(
            b"100644 blob 0123456789abcdef0123456789abcdef01234567\t\xff\xfe.bin\0",
        );
        // 末尾无 NUL 也应容忍。
        let entries = parse_ls_tree_z(&raw).unwrap();
        assert_eq!(entries.len(), 5);
        // Git index 字节序：exec.sh < lnk < sub < z.txt < \xff\xfe.bin。
        assert_eq!(entries[0].path, b"exec.sh");
        assert_eq!(entries[0].mode, MODE_EXECUTABLE);
        assert_eq!(entries[1].path, b"lnk");
        assert_eq!(entries[1].mode, MODE_SYMLINK);
        assert_eq!(entries[2].path, b"sub");
        assert_eq!(entries[2].mode, MODE_GITLINK);
        assert_eq!(entries[2].sha1, decode_sha1_hex(SHA.as_bytes()).unwrap());
        assert_eq!(entries[3].path, b"z.txt");
        assert_eq!(entries[3].mode, MODE_REGULAR);
        assert_eq!(entries[4].path, b"\xff\xfe.bin");
        assert!(entries.windows(2).all(|pair| pair[0].path <= pair[1].path));
    }

    #[test]
    fn parse_ls_tree_z_edge_cases() {
        assert!(parse_ls_tree_z(b"").unwrap().is_empty());
        // 缺 TAB。
        assert!(parse_ls_tree_z(b"100644 blob abc\0").is_err());
        // 坏 sha。
        assert!(parse_ls_tree_z(b"100644 blob zzzz\ta\0").is_err());
        // 坏 mode。
        assert!(
            parse_ls_tree_z(b"1007xx blob 0123456789abcdef0123456789abcdef01234567\ta\0").is_err()
        );
        // tree 条目（-r 不应输出）。
        assert!(
            parse_ls_tree_z(b"040000 tree 0123456789abcdef0123456789abcdef01234567\td\0").is_err()
        );
        // 未知类型。
        assert!(
            parse_ls_tree_z(b"100644 tag 0123456789abcdef0123456789abcdef01234567\ta\0").is_err()
        );
    }

    #[test]
    fn cold_build_then_reuse_and_listing() {
        let (_dir, repo, pool) = init_pool("cold");
        let commit_a = git::resolve_commit(&repo, "HEAD").unwrap();
        let ready = pool.ensure_template(&commit_a).unwrap();
        assert!(!ready.reused);
        assert_eq!(ready.created_from, None, "首建无 prev，应冷启动");
        assert_eq!(ready.commit, commit_a);
        assert_eq!(ready.entry_count, 4); // a.txt b.txt dir/c.txt exec.sh

        // 树内容与固定历史 mtime 锚定。
        assert_eq!(
            std::fs::read_to_string(ready.tree_path.join("a.txt")).unwrap(),
            "alpha\n"
        );
        assert_eq!(
            std::fs::symlink_metadata(ready.tree_path.join("a.txt"))
                .unwrap()
                .mtime(),
            FIXED_EPOCH_SECS
        );
        // 可执行权限保留。
        assert_eq!(
            ready
                .tree_path
                .join("exec.sh")
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0o111
        );
        // READY 内容。
        assert_eq!(
            std::fs::read_to_string(&ready.ready_path).unwrap(),
            format!("commit={commit_a}\nentries=4\n")
        );
        assert_eq!(pool.read_latest().as_deref(), Some(commit_a.as_str()));

        // 二次调用走快路径复用。
        let again = pool.ensure_template(&commit_a).unwrap();
        assert!(again.reused);
        assert_eq!(again.entry_count, 4);
        assert_no_tmp_residue(&pool);

        // wtfs status 用的列表视图。
        let list = pool.list_templates().unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].ready);
        assert_eq!(list[0].commit, commit_a);
        assert_eq!(list[0].entry_count, Some(4));
        assert!(list[0].created_at_s.is_some());
        // 冷启动不留 linked worktree admin 目录。
        let admin = repo.join(".git/worktrees");
        assert!(
            !admin.exists() || std::fs::read_dir(&admin).unwrap().next().is_none(),
            "冷启动后不得遗留临时 worktree admin 目录"
        );
    }

    #[test]
    fn incremental_evolution_prev_to_next() {
        // 增量克隆依赖 FICLONE；非 CoW 文件系统（ext4 等）会回退冷启动，
        // created_from 断言无从成立（回退行为由 fallback 专项测试覆盖）。
        if !cow_fs_available() {
            return;
        }
        let (_dir, repo, pool) = init_pool("incremental");
        let commit_a = git::resolve_commit(&repo, "HEAD").unwrap();
        let first = pool.ensure_template(&commit_a).unwrap();
        assert!(!first.reused);

        // prev -> next：修改 a.txt、删除 b.txt、新增 d.txt、dir/c.txt 不动。
        std::fs::write(repo.join("a.txt"), "alpha-v2\n").unwrap();
        std::fs::remove_file(repo.join("b.txt")).unwrap();
        std::fs::write(repo.join("d.txt"), "delta\n").unwrap();
        let commit_b = commit_all(&repo, "second");

        let second = pool.ensure_template(&commit_b).unwrap();
        assert!(!second.reused, "B 应新建模板");
        assert_eq!(
            second.created_from.as_deref(),
            Some(commit_a.as_str()),
            "应走增量路径（created_from = prev）"
        );
        assert_eq!(second.entry_count, 4); // a.txt d.txt dir/c.txt exec.sh

        let tree = &second.tree_path;
        assert_eq!(
            std::fs::read_to_string(tree.join("a.txt")).unwrap(),
            "alpha-v2\n",
            "改动文件应更新"
        );
        assert!(!tree.join("b.txt").exists(), "删除文件应消失");
        assert_eq!(
            std::fs::read_to_string(tree.join("d.txt")).unwrap(),
            "delta\n",
            "新增文件应存在"
        );
        assert_eq!(
            std::fs::read_to_string(tree.join("dir/c.txt")).unwrap(),
            "shared\n"
        );
        assert_eq!(
            std::fs::symlink_metadata(tree.join("dir/c.txt"))
                .unwrap()
                .mtime(),
            FIXED_EPOCH_SECS,
            "未变文件应锚定固定历史 mtime"
        );
        assert_eq!(
            std::fs::symlink_metadata(tree.join("a.txt"))
                .unwrap()
                .mtime(),
            FIXED_EPOCH_SECS,
            "增量覆写的文件同样锚定"
        );
        // manifest.bin 完整往返且与真实 ls-tree 一致。
        let expected_raw = git::git_output_bytes(
            &["ls-tree", "-r", "-z", &commit_b],
            Some(&repo),
            git::DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        let expected = parse_ls_tree_z(&expected_raw).unwrap();
        assert_eq!(second.entry_count as usize, expected.len());
        assert_eq!(read_manifest(&second.manifest_path).unwrap(), expected);
        assert_eq!(pool.read_latest().as_deref(), Some(commit_b.as_str()));
        assert_no_tmp_residue(&pool);
    }

    #[test]
    fn incremental_unchanged_files_keep_inodes_and_extents() {
        // P1 回归测试：未变文件在增量合并前后必须保持同一 inode（未被重写），
        // 且在 CoW 文件系统 + filefrag 可用时与 prev 模板共享同一物理 extent。
        if !cow_fs_available() {
            return;
        }
        let (_dir, repo, pool) = init_pool("extent");
        let mut big = vec![0u8; 128 * 1024];
        for (index, byte) in big.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        std::fs::write(repo.join("big.bin"), &big).unwrap();
        std::fs::write(repo.join("keep.txt"), "unchanged\n").unwrap();
        std::fs::write(repo.join("mod.txt"), "old\n").unwrap();
        std::fs::write(repo.join("del.txt"), "gone\n").unwrap();
        let commit_a = commit_all(&repo, "extent-a");
        let first = pool.ensure_template(&commit_a).unwrap();
        assert!(!first.reused);

        std::fs::write(repo.join("mod.txt"), "new\n").unwrap();
        std::fs::remove_file(repo.join("del.txt")).unwrap();
        std::fs::write(repo.join("new.txt"), "added\n").unwrap();
        let commit_b = commit_all(&repo, "extent-b");

        // 直接驱动增量步骤：克隆 prev 树（预锚定）→ 记录未变文件 inode → 合并。
        let work = cow_tempdir("extent-work");
        let tmp_tree = work.path().join(TREE_DIR);
        let tmp_index = work.path().join("tmp.index");
        pool.clone_prev_tree(&tmp_tree, &commit_a).unwrap();
        let big_ino_before = std::fs::symlink_metadata(tmp_tree.join("big.bin"))
            .unwrap()
            .ino();
        let keep_ino_before = std::fs::symlink_metadata(tmp_tree.join("keep.txt"))
            .unwrap()
            .ino();
        assert_eq!(
            std::fs::symlink_metadata(tmp_tree.join("big.bin"))
                .unwrap()
                .mtime(),
            FIXED_EPOCH_SECS,
            "克隆预锚定后未变文件 mtime 应为固定历史纪元"
        );
        pool.merge_incremental(&tmp_tree, &tmp_index, &commit_a, &commit_b)
            .unwrap();

        // 未变文件 inode 前后完全不变（read-tree -m -u 未重写 → CoW extent 保留），
        // 且 mtime 未被合并扰动。
        assert_eq!(
            std::fs::symlink_metadata(tmp_tree.join("big.bin"))
                .unwrap()
                .ino(),
            big_ino_before,
            "未变大文件不得被增量合并重写"
        );
        assert_eq!(
            std::fs::symlink_metadata(tmp_tree.join("keep.txt"))
                .unwrap()
                .ino(),
            keep_ino_before,
            "未变小文件不得被增量合并重写"
        );
        assert_eq!(
            std::fs::symlink_metadata(tmp_tree.join("big.bin"))
                .unwrap()
                .mtime(),
            FIXED_EPOCH_SECS
        );
        // 增删改正确生效且内容无损。
        assert!(!tmp_tree.join("del.txt").exists(), "删除文件应消失");
        assert_eq!(std::fs::read(tmp_tree.join("mod.txt")).unwrap(), b"new\n");
        assert_eq!(std::fs::read(tmp_tree.join("new.txt")).unwrap(), b"added\n");
        assert_eq!(std::fs::read(tmp_tree.join("big.bin")).unwrap(), big);
        // 被合并重写的文件同样锚定固定历史 mtime（镜像 build_template 的收尾）。
        anchor_tree_mtime(&tmp_tree).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(tmp_tree.join("mod.txt"))
                .unwrap()
                .mtime(),
            FIXED_EPOCH_SECS
        );
        // index 脚手架清理可用且生效。
        assert!(tmp_index.exists(), "合并后应存在 tmp.index 脚手架");
        remove_index_scaffold(&tmp_index);
        assert!(!tmp_index.exists());
        assert!(!work.path().join("tmp.index.lock").exists());

        // XFS 上进一步验证与 prev 模板共享同一物理 extent（filefrag 缺失则跳过）。
        let prev_block = first_physical_block(&first.tree_path.join("big.bin"));
        let next_block = first_physical_block(&tmp_tree.join("big.bin"));
        if let (Some(prev_block), Some(next_block)) = (prev_block, next_block) {
            assert_eq!(
                prev_block, next_block,
                "未变文件应与 prev 模板共享同一物理 extent（filefrag）"
            );
        }
    }

    /// `filefrag -v` 输出中 extent 0 的起始物理块号；工具缺失/解析失败返回
    /// `None`（调用方跳过物理断言，仅保留 inode 断言）。
    fn first_physical_block(path: &Path) -> Option<u64> {
        let output = std::process::Command::new("filefrag")
            .arg("-v")
            .arg(path)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        // 行形如 "   0:        0..    255:      1024..   1279: 4096:"：
        // 第 1 列为逻辑范围，第 2 列为物理范围。
        for line in text.lines() {
            let Some(rest) = line.trim_start().strip_prefix("0:") else {
                continue;
            };
            let physical = rest.split(':').nth(1)?;
            let start = physical.split("..").next()?.trim();
            return start.parse().ok();
        }
        None
    }

    #[test]
    fn incremental_fallback_cold_removes_index_scaffold() {
        // P2 回归测试：增量中途失败回退冷启动时，tmp.index 不得随模板目录发布。
        let (_dir, repo, pool) = init_pool("fallback");
        let commit_a = git::resolve_commit(&repo, "HEAD").unwrap();
        pool.ensure_template(&commit_a).unwrap();

        // 破坏 prev 模板的树（删除跟踪文件）→ update-index --refresh 非零退出
        // → 增量必然失败 → 回退冷启动。
        std::fs::remove_file(pool.template_dir(&commit_a).join(TREE_DIR).join("a.txt")).unwrap();
        std::fs::write(repo.join("d.txt"), "delta\n").unwrap();
        let commit_b = commit_all(&repo, "fallback-b");

        let second = pool.ensure_template(&commit_b).unwrap();
        assert!(!second.reused);
        assert_eq!(
            second.created_from, None,
            "prev 树被破坏时应回退冷启动（created_from = None）"
        );
        assert!(
            second.tree_path.join("a.txt").is_file(),
            "冷启动应完整重建被破坏的文件"
        );
        assert!(second.tree_path.join("d.txt").is_file());
        // 发布目录不得含 index 脚手架。
        assert!(!second.template_dir.join("tmp.index").exists());
        assert!(!second.template_dir.join("tmp.index.lock").exists());
        assert_no_tmp_residue(&pool);
    }

    #[test]
    fn concurrent_ensure_template_builds_once() {
        let (_dir, repo, pool) = init_pool("concurrent");
        let commit = git::resolve_commit(&repo, "HEAD").unwrap();
        let pool = Arc::new(pool);
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let pool = Arc::clone(&pool);
            let barrier = Arc::clone(&barrier);
            let commit = commit.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                pool.ensure_template(&commit).unwrap()
            }));
        }
        let mut fresh = 0;
        let mut reused = 0;
        for handle in handles {
            let ready = handle.join().unwrap();
            if ready.reused {
                reused += 1;
            } else {
                fresh += 1;
            }
            assert!(ready.tree_path.is_dir());
            assert!(ready.manifest_path.is_file());
            assert_eq!(ready.entry_count, 4);
        }
        assert_eq!(fresh, 1, "同一 commit 并发下应恰好构建一次");
        assert_eq!(reused, 7);
        assert_no_tmp_residue(&pool);
    }

    #[test]
    fn corrupted_ready_or_manifest_triggers_rebuild() {
        let (_dir, repo, pool) = init_pool("corrupt");
        let commit = git::resolve_commit(&repo, "HEAD").unwrap();
        pool.ensure_template(&commit).unwrap();

        // 篡改 READY（commit 不匹配）→ 应重建。
        std::fs::write(
            pool.template_dir(&commit).join(READY_FILE),
            "commit=deadbeef\nentries=0\n",
        )
        .unwrap();
        let rebuilt = pool.ensure_template(&commit).unwrap();
        assert!(!rebuilt.reused);
        assert_eq!(rebuilt.commit, commit);
        assert!(rebuilt.tree_path.join("a.txt").is_file());
        assert_eq!(
            std::fs::read_to_string(&rebuilt.ready_path).unwrap(),
            format!("commit={commit}\nentries=4\n")
        );

        // 删除 manifest.bin → 校验失败，应再次重建。
        std::fs::remove_file(&rebuilt.manifest_path).unwrap();
        let again = pool.ensure_template(&commit).unwrap();
        assert!(!again.reused);
        assert!(again.manifest_path.is_file());
        assert_no_tmp_residue(&pool);
    }

    #[test]
    fn ensure_template_rejects_invalid_sha() {
        let (_dir, _repo, pool) = init_pool("invalid-sha");
        for bad in [
            "",
            "HEAD",
            "abc",
            "0123456789ABCDEF0123456789ABCDEF01234567",
            "0123456789abcdef0123456789abcdef0123456", // 39 位
            "0123456789abcdef0123456789abcdef012345678", // 41 位
        ] {
            assert!(
                pool.ensure_template(bad).is_err(),
                "{bad:?} 应被判为非法 sha"
            );
        }
    }

    #[test]
    fn read_latest_ignores_garbage() {
        let (_dir, _repo, pool) = init_pool("latest-garbage");
        assert_eq!(pool.read_latest(), None);
        std::fs::create_dir_all(pool.templates_dir()).unwrap();
        std::fs::write(pool.templates_dir().join(LATEST_FILE), "not-a-sha\n").unwrap();
        assert_eq!(pool.read_latest(), None);
        let sha = "a".repeat(40);
        std::fs::write(pool.templates_dir().join(LATEST_FILE), format!("{sha}\n")).unwrap();
        assert_eq!(pool.read_latest().as_deref(), Some(sha.as_str()));
    }

    #[test]
    fn worktree_admin_dir_parsing() {
        let dir = tempfile::tempdir().unwrap();
        let dot_git = dir.path().join("tree/.git");
        std::fs::create_dir_all(dot_git.parent().unwrap()).unwrap();
        std::fs::write(&dot_git, "gitdir: /repo/.git/worktrees/tree\n").unwrap();
        assert_eq!(
            worktree_admin_dir(&dot_git).unwrap(),
            PathBuf::from("/repo/.git/worktrees/tree")
        );
        // 相对指针按 worktree 根归一。
        std::fs::write(&dot_git, "gitdir: ../.git/worktrees/x\n").unwrap();
        assert_eq!(
            worktree_admin_dir(&dot_git).unwrap(),
            fs_ops::normalize_path(&dir.path().join("tree/../.git/worktrees/x"))
        );
        // 非指针内容报错。
        std::fs::write(&dot_git, "garbage").unwrap();
        assert!(worktree_admin_dir(&dot_git).is_err());
    }
}
