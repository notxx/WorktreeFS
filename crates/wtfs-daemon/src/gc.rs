//! `wtfs gc`（spec §6.6）：dead 目录、孤儿 upper、无引用旧模板、prune 残留
//! cas-wt 与 `.wtfs-tmp*` 残留清扫。
//!
//! 安全规则（M4 任务：绝不碰 `dashboard-fork-*` 等非 Tower 目录）：
//!
//! * 目录候选只认 Tower 命名 `wt-<正整数>`；其他名字（含 `custom-tree`）
//!   一律不进计划。
//! * 存活判定（在线 GC）：内存视图在册（`registry.get_backend` 命中 B1
//!   overlay 或 CAS 视图），或 DB 行仍 `initializing`（B1 初始化窗口：目录
//!   已建、`.git`/checkout 未落）→ 一律视为存活，绝不列入 `dead_dirs`。
//! * dead 目录 = 无 `.git` 或未注册（且不满足上述存活判定）。
//! * 孤儿 upper = `<store>/worktrees/wt-<n>/` 无对应注册行；apply 期删除前
//!   重查注册状态（TOCTOU：同名重建会复用 id），并顺带回收 plan 之后新出现
//!   的孤儿 upper。
//! * 旧模板 = 无任何 worktree 引用、非 `building`（可能在途）、且年龄超过
//!   `max_age` 的 `templates` 行；apply 期删除前重查引用（新 worktree 可能
//!   刚引用），且模板树必须位于 `store_root` 之下才允许 `remove_dir_all`。
//! * prune 残留 cas-wt = `<store>/cas-wt/*` 中 `.git` 指针指向的管理目录已
//!   不存在的目录（无 `.git` 的目录可能是自建模拟目录，不碰）。
//! * `.wtfs-tmp*` 残留 = 存活 `cas-wt/*` 与 `worktrees/*/upper` 内修改时间
//!   早于 10 分钟的文件。
//!
//! 元数据访问：直接开独立 SQLite 连接读 spec §8.2 的稳定 schema（wtfs-core
//! 的 `Db::lock` 是 crate 私有，daemon/CLI 各自的连接经 WAL 与 daemon 共存）。
//!
//! 挂载语义：daemon 在线 GC（`registry = Some`）经注销移除 FS 视图目录，不
//! 物理删除 junction 下的路径；CLI 离线 GC（`registry = None, mounted = false`）
//! 直接 `remove_dir_all` 真实目录。
//!
//! 缓存逐出：`apply_with_cache` 在线/离线均可安全执行 `HydrationCache::gc`
//! （逐出自带 `CachePin` 保护与跨进程 `.gc.lock`）；`apply` 保持既有签名，
//! 以默认缓存根 + 默认预算调用。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use serde::Serialize;

/// hydration 缓存默认保留上限；`wtfs gc` 离线时按 mtime 逐出到该预算内。
pub const DEFAULT_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// `.wtfs-tmp*` 残留判定阈值：修改时间早于该时长的临时文件视为写失败的
/// 残留（活跃写句柄的临时文件 mtime 持续更新，天然免疫）。
const TMP_STALE_AFTER: Duration = Duration::from_secs(10 * 60);

/// 残留清扫的目录递归深度上限（防 junction 环）。
const TMP_SWEEP_DEPTH: u32 = 16;

/// GC 上下文。`registry`/`mounted` 语义见模块文档。
pub struct GcContext<'a> {
    pub mount_root: &'a Path,
    pub store_root: &'a Path,
    /// daemon 在线模式提供（注销路由 + 存活视图判定）；CLI 离线模式 `None`。
    pub registry: Option<&'a wtfs_vfs::VfsRegistry>,
    /// mount_root 当前处于 FS 挂载中（目录是 FS 视图，注销即消失）。
    pub mounted: bool,
    /// 旧模板年龄阈值。
    pub max_age: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeadDir {
    pub name: String,
    pub worktree_id: i64,
    /// `no .git` / `unregistered`。
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OrphanCasMeta {
    pub name: String,
}

/// `.git` 指针指向的管理目录已不存在（被 `git worktree prune`）的 cas-wt 残留。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeadCasWorktree {
    pub name: String,
}

/// 存活 `cas-wt/*` 与 `worktrees/*/upper` 内过期的 `.wtfs-tmp*` 残留文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StaleTmpFile {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OrphanUpper {
    pub dir: String,
    pub worktree_id: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OldTemplate {
    pub id: i64,
    pub base_commit: String,
    /// `ready` / `failed`（`building` 不回收）。
    pub state: String,
    pub age_days: f64,
    /// 模板树目录（apply 时连同 index 快照一起删除）。
    pub tree_dir: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct GcPlan {
    pub dead_dirs: Vec<DeadDir>,
    pub orphan_uppers: Vec<OrphanUpper>,
    pub orphan_cas_meta: Vec<OrphanCasMeta>,
    pub dead_cas_worktrees: Vec<DeadCasWorktree>,
    pub stale_tmp_files: Vec<StaleTmpFile>,
    pub old_templates: Vec<OldTemplate>,
    pub cache_bytes: u64,
    pub cache_files: usize,
}

impl GcPlan {
    pub fn is_empty(&self) -> bool {
        self.dead_dirs.is_empty()
            && self.orphan_uppers.is_empty()
            && self.orphan_cas_meta.is_empty()
            && self.dead_cas_worktrees.is_empty()
            && self.stale_tmp_files.is_empty()
            && self.old_templates.is_empty()
            && self.cache_bytes == 0
    }

    /// 人读摘要（CLI 输出用）。
    pub fn summary(&self) -> String {
        format!(
            "dead dirs: {}, orphan uppers: {}, orphan cas-meta: {}, dead cas-wt: {}, stale tmp: {}, old templates: {}, cache: {} files / {} MB",
            self.dead_dirs.len(),
            self.orphan_uppers.len(),
            self.orphan_cas_meta.len(),
            self.dead_cas_worktrees.len(),
            self.stale_tmp_files.len(),
            self.old_templates.len(),
            self.cache_files,
            self.cache_bytes / (1024 * 1024)
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct GcReport {
    pub removed_dead_dirs: usize,
    pub removed_uppers: usize,
    pub removed_cas_meta: usize,
    #[serde(default)]
    pub removed_cas_worktrees: usize,
    pub removed_templates: usize,
    #[serde(default)]
    pub removed_tmp_files: usize,
    pub removed_cache_files: u64,
    pub removed_cache_bytes: u64,
    pub errors: Vec<String>,
}

impl GcReport {
    pub fn summary(&self) -> String {
        let mut s = format!(
            "removed: {} dead dirs, {} orphan uppers, {} cas-meta, {} dead cas-wt, {} templates, {} tmp files, {} cache files ({} MB)",
            self.removed_dead_dirs,
            self.removed_uppers,
            self.removed_cas_meta,
            self.removed_cas_worktrees,
            self.removed_templates,
            self.removed_tmp_files,
            self.removed_cache_files,
            self.removed_cache_bytes / (1024 * 1024)
        );
        if !self.errors.is_empty() {
            s.push_str(&format!("; {} errors", self.errors.len()));
        }
        s
    }
}

/// 计划（只读，不做任何删除）。
pub fn plan(ctx: &GcContext<'_>) -> anyhow::Result<GcPlan> {
    plan_with_cache(ctx, None)
}

/// 计划（只读）：`cache` 为 `Some` 时按指定缓存实例统计用量（共享缓存模式），
/// 为 `None` 时默认统计 `<store_root>/cas-cache`。
pub fn plan_with_cache(
    ctx: &GcContext<'_>,
    cache: Option<&wtfs_cas::HydrationCache>,
) -> anyhow::Result<GcPlan> {
    let conn = open_meta_db(ctx.store_root)?;
    let (registered, initializing, referenced) = match &conn {
        Some(conn) => {
            let rows = worktree_rows(conn)?;
            let registered: HashSet<i64> = rows.iter().map(|(id, _)| *id).collect();
            let initializing: HashSet<i64> = rows
                .iter()
                .filter(|(_, status)| status == "initializing")
                .map(|(id, _)| *id)
                .collect();
            let referenced = referenced_template_ids(conn)?;
            (registered, initializing, referenced)
        }
        None => (HashSet::new(), HashSet::new(), HashSet::new()),
    };

    let mut gc_plan = GcPlan::default();

    if let Ok(entries) = std::fs::read_dir(ctx.mount_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = parse_tower_worktree_id(&name) else {
                continue; // 非 Tower 命名：一律不碰。
            };
            if !entry.path().is_dir() {
                continue;
            }
            // 存活判定：内存视图在册（B1 overlay / CAS 视图），或 DB 行仍
            // initializing（B1 初始化窗口）→ 一律视为存活，绝不进计划。
            if ctx.registry.is_some_and(|registry| registry.get_backend(&name).is_some()) {
                continue;
            }
            if initializing.contains(&id) {
                continue;
            }
            let has_git = entry.path().join(".git").exists();
            let reason = if !has_git {
                "no .git".to_string()
            } else if !registered.contains(&id) {
                "unregistered".to_string()
            } else {
                continue;
            };
            gc_plan.dead_dirs.push(DeadDir { name, worktree_id: id, reason });
        }
    }

    let uppers_root = ctx.store_root.join("worktrees");
    if let Ok(entries) = std::fs::read_dir(&uppers_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = parse_tower_worktree_id(&name) else {
                continue;
            };
            if !entry.path().is_dir() || registered.contains(&id) {
                continue;
            }
            gc_plan.orphan_uppers.push(OrphanUpper {
                dir: entry.path().to_string_lossy().into_owned(),
                worktree_id: id,
            });
        }
    }

    let cas_meta_root = ctx.store_root.join("cas-meta");
    if let Ok(entries) = std::fs::read_dir(&cas_meta_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !entry.path().is_dir() {
                continue;
            }
            if ctx
                .registry
                .is_some_and(|registry| registry.get_backend(&name).is_some())
            {
                continue;
            }
            if ctx.store_root.join("cas-wt").join(&name).is_dir() {
                continue;
            }
            gc_plan.orphan_cas_meta.push(OrphanCasMeta { name });
        }
    }

    // prune 残留 cas-wt：`.git` 指针指向的管理目录已不存在。无 `.git` 的
    // 目录可能是自建模拟目录，不碰。
    let cas_wt_root = ctx.store_root.join("cas-wt");
    if let Ok(entries) = std::fs::read_dir(&cas_wt_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !entry.path().is_dir() {
                continue;
            }
            if ctx
                .registry
                .is_some_and(|registry| registry.get_backend(&name).is_some())
            {
                continue;
            }
            let Some(target) = read_gitdir_pointer(&entry.path().join(".git")) else {
                continue;
            };
            if target.exists() {
                continue;
            }
            gc_plan.dead_cas_worktrees.push(DeadCasWorktree { name });
        }
    }

    // `.wtfs-tmp*` 残留清扫：存活 cas-wt 与 worktrees/*/upper。
    let mut stale_tmp_files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&cas_wt_root) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                collect_stale_tmp(&entry.path(), TMP_SWEEP_DEPTH, &mut stale_tmp_files);
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(&uppers_root) {
        for entry in entries.flatten() {
            let upper = entry.path().join("upper");
            if upper.is_dir() {
                collect_stale_tmp(&upper, TMP_SWEEP_DEPTH, &mut stale_tmp_files);
            }
        }
    }
    gc_plan.stale_tmp_files = stale_tmp_files;

    let default_cache;
    let effective_cache = match cache {
        Some(c) => c,
        None => {
            default_cache = wtfs_cas::HydrationCache::open(ctx.store_root);
            &default_cache
        }
    };
    let (cache_bytes, cache_files) = effective_cache.cached_usage();
    gc_plan.cache_bytes = cache_bytes;
    gc_plan.cache_files = cache_files;

    if let Some(conn) = &conn {
        gc_plan.old_templates = old_templates(conn, referenced, ctx.max_age)?;
    }

    Ok(gc_plan)
}

/// 执行计划。逐项容错：单项失败记入 `GcReport::errors` 并继续。
pub fn apply(ctx: &GcContext<'_>, gc_plan: &GcPlan) -> anyhow::Result<GcReport> {
    apply_with_cache(ctx, gc_plan, None, DEFAULT_CACHE_MAX_BYTES)
}

/// 执行计划（含在线缓存逐出）。`cache` 未提供时打开 store 根下的默认缓存；
/// `HydrationCache::gc` 自带 `CachePin` 保护与跨进程 `.gc.lock`，在线/离线
/// 均可安全执行。
pub fn apply_with_cache(
    ctx: &GcContext<'_>,
    gc_plan: &GcPlan,
    cache: Option<&wtfs_cas::HydrationCache>,
    cache_max_bytes: u64,
) -> anyhow::Result<GcReport> {
    let mut report = GcReport::default();
    let conn = open_meta_db(ctx.store_root)?;

    // plan→apply 之间的 TOCTOU 防护：wt-N 名字被移除又重建会复用同一 id，
    // 每个删除动作执行前按当前状态重新校验“仍是 dead”。
    let (current_registered, current_initializing) = match &conn {
        Some(conn) => {
            let rows = worktree_rows(conn)?;
            let registered: HashSet<i64> = rows.iter().map(|(id, _)| *id).collect();
            let initializing: HashSet<i64> = rows
                .iter()
                .filter(|(_, status)| status == "initializing")
                .map(|(id, _)| *id)
                .collect();
            (registered, initializing)
        }
        None => (HashSet::new(), HashSet::new()),
    };

    for dead in &gc_plan.dead_dirs {
        // 存活 TOCTOU：内存视图在册（B1 overlay / CAS 视图）或行仍
        // initializing → 不注销、不删除。
        if ctx.registry.is_some_and(|registry| registry.get_backend(&dead.name).is_some())
            || current_initializing.contains(&dead.worktree_id)
        {
            report
                .errors
                .push(format!("dead dir {} is live again; skipped", dead.name));
            continue;
        }
        let mounted_view = ctx.mounted;
        if mounted_view && ctx.registry.is_none() {
            report.errors.push(format!(
                "dead dir {}: mounted but no registry; cannot remove",
                dead.name
            ));
            continue;
        }
        let has_git_now = ctx.mount_root.join(&dead.name).join(".git").exists();
        let registered_now = current_registered.contains(&dead.worktree_id);
        if has_git_now && registered_now {
            // 名字被移除又重建（或仅补回了 .git）：不再是 dead，跳过。
            report
                .errors
                .push(format!("dead dir {} is live again; skipped", dead.name));
            continue;
        }
        // 1. 注销路由（在线模式：FS 视图目录随之消失）。
        if let Some(registry) = ctx.registry {
            if registry.get(&dead.name).is_some() {
                registry.unregister(&dead.name);
            }
        }
        // 2. 物理目录（仅离线模式存在真实目录可删）。
        if !ctx.mounted {
            let path = ctx.mount_root.join(&dead.name);
            if let Err(e) = std::fs::remove_dir_all(&path) {
                if path.exists() {
                    report
                        .errors
                        .push(format!("remove {}: {e}", path.display()));
                    continue;
                }
            }
        }
        // 3. DB 行（级联清 whiteouts/renames；M11 起 schema v3 无派生子表）。
        if let Some(conn) = &conn {
            if let Err(e) = conn.execute("DELETE FROM worktrees WHERE id = ?1", params![dead.worktree_id]) {
                report
                    .errors
                    .push(format!("delete worktree row {}: {e}", dead.worktree_id));
            }
        }
        // 4. upper 残留。
        remove_upper(ctx.store_root, dead.worktree_id, &mut report);
        report.removed_dead_dirs += 1;
    }

    for orphan in &gc_plan.orphan_uppers {
        // TOCTOU：plan 之后可能有新 worktree 复用该 id 注册。
        if current_registered.contains(&orphan.worktree_id)
            || current_initializing.contains(&orphan.worktree_id)
        {
            report.errors.push(format!(
                "orphan upper wt-{} is registered again; skipped",
                orphan.worktree_id
            ));
            continue;
        }
        let dir = PathBuf::from(&orphan.dir);
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            if dir.exists() {
                report.errors.push(format!("remove {}: {e}", dir.display()));
                continue;
            }
        }
        // `dir` 是 `<store>/worktrees/wt-<id>` 本身，已整体删除；其父目录
        // 是所有 worktree 共享的 worktrees 根，保留不动。
        report.removed_uppers += 1;
    }

    // plan→apply 之间新出现的孤儿 upper（daemon 刚注销的 worktree 等）一并
    // 回收；只认 Tower 命名且无注册行。
    let uppers_root = ctx.store_root.join("worktrees");
    if let Ok(entries) = std::fs::read_dir(&uppers_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = parse_tower_worktree_id(&name) else {
                continue;
            };
            if !entry.path().is_dir()
                || current_registered.contains(&id)
                || current_initializing.contains(&id)
                || gc_plan.orphan_uppers.iter().any(|o| o.worktree_id == id)
            {
                continue;
            }
            if let Err(e) = std::fs::remove_dir_all(entry.path()) {
                if entry.path().exists() {
                    report
                        .errors
                        .push(format!("remove {}: {e}", entry.path().display()));
                    continue;
                }
            }
            report.removed_uppers += 1;
        }
    }

    for meta in &gc_plan.orphan_cas_meta {
        let live = ctx
            .registry
            .is_some_and(|registry| registry.get_backend(&meta.name).is_some());
        if live || ctx.store_root.join("cas-wt").join(&meta.name).is_dir() {
            continue;
        }
        let dir = ctx.store_root.join("cas-meta").join(&meta.name);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => report.removed_cas_meta += 1,
            Err(_) if !dir.exists() => report.removed_cas_meta += 1,
            Err(e) => report
                .errors
                .push(format!("remove cas-meta {}: {e}", dir.display())),
        }
    }

    for dead_wt in &gc_plan.dead_cas_worktrees {
        // TOCTOU：视图可能刚注册；`.git` 指针须仍指向不存在的管理目录
        // （指针消失 = 可能是无 `.git` 的自建目录，不碰）。
        if ctx
            .registry
            .is_some_and(|registry| registry.get_backend(&dead_wt.name).is_some())
            || !is_dangling_cas_gitdir(&ctx.store_root.join("cas-wt").join(&dead_wt.name))
        {
            report.errors.push(format!(
                "cas worktree {} is live again; skipped",
                dead_wt.name
            ));
            continue;
        }
        let dir = ctx.store_root.join("cas-wt").join(&dead_wt.name);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => report.removed_cas_worktrees += 1,
            Err(_) if !dir.exists() => report.removed_cas_worktrees += 1,
            Err(e) => report
                .errors
                .push(format!("remove cas-wt {}: {e}", dir.display())),
        }
    }

    // 缓存逐出：在线也可安全执行（CachePin 保护活跃引用 + 跨进程 .gc.lock）。
    let default_cache;
    let cache = match cache {
        Some(cache) => cache,
        None => {
            default_cache = wtfs_cas::HydrationCache::open(ctx.store_root);
            &default_cache
        }
    };
    match cache.gc(cache_max_bytes) {
        Ok(cache_report) => {
            report.removed_cache_files = cache_report.removed_files + cache_report.removed_tmp;
            report.removed_cache_bytes = cache_report.removed_bytes;
        }
        Err(e) => report.errors.push(format!("gc hydration cache: {e}")),
    }

    // `.wtfs-tmp*` 残留：apply 期重查 mtime（plan 后被复用的临时文件不动）。
    for tmp in &gc_plan.stale_tmp_files {
        let path = PathBuf::from(&tmp.path);
        if !is_stale_tmp(&path) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => report.removed_tmp_files += 1,
            Err(_) if !path.exists() => report.removed_tmp_files += 1,
            Err(e) => report
                .errors
                .push(format!("remove tmp {}: {e}", path.display())),
        }
    }

    for template in &gc_plan.old_templates {
        // TOCTOU：plan 之后新 worktree 可能刚引用了该模板。
        let referenced_now = match &conn {
            Some(conn) => referenced_template_ids(conn)?.contains(&template.id),
            None => true,
        };
        if referenced_now {
            report
                .errors
                .push(format!("template {} now referenced; skipped", template.id));
            continue;
        }
        // 防呆：模板树必须位于 store_root 之下才允许 remove_dir_all。
        let tree_dir = PathBuf::from(&template.tree_dir);
        if !is_within(ctx.store_root, &tree_dir) {
            report.errors.push(format!(
                "template tree {} is outside store root; skipped",
                tree_dir.display()
            ));
            continue;
        }
        if let Some(conn) = &conn {
            if let Err(e) = conn
                .execute(
                    "DELETE FROM templates WHERE id = ?1",
                    params![template.id],
                )
                .and_then(|_| {
                    // 外键开启时 template_files 级联；显式删一次兜底无 FK 的连接。
                    conn.execute(
                        "DELETE FROM template_files WHERE template_id = ?1",
                        params![template.id],
                    )
                })
            {
                report
                    .errors
                    .push(format!("delete template row {}: {e}", template.id));
                continue;
            }
        }
        if tree_dir.exists() {
            if let Err(e) = std::fs::remove_dir_all(&tree_dir) {
                report
                    .errors
                    .push(format!("remove template tree {}: {e}", tree_dir.display()));
                continue;
            }
        }
        report.removed_templates += 1;
    }

    Ok(report)
}

// ---- 帮助函数 ----

/// Tower worktree 目录名：`wt-<正整数>`。其他命名（dashboard-fork-*、
/// custom-tree 等）返回 `None`，GC 永不触碰。
pub fn parse_tower_worktree_id(name: &str) -> Option<i64> {
    let rest = name.strip_prefix("wt-")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<i64>().ok().filter(|n| *n > 0)
}

fn remove_upper(store_root: &Path, id: i64, report: &mut GcReport) {
    let dir = store_root.join("worktrees").join(format!("wt-{id}"));
    if !dir.exists() {
        return;
    }
    if let Err(e) = std::fs::remove_dir_all(&dir) {
        report.errors.push(format!("remove upper {}: {e}", dir.display()));
    }
}

/// `.git` 指针文件（linked worktree 布局）解析出管理目录路径；文件缺失/
/// 是目录/无 `gitdir:` 行 → `None`。
fn read_gitdir_pointer(git_file: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(git_file).ok()?;
    let target = text
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:").map(str::trim))?;
    if target.is_empty() {
        return None;
    }
    Some(PathBuf::from(target))
}

/// cas-wt 目录的 `.git` 指针是否悬空（指向的管理目录已不存在 = 已被
/// `git worktree prune`）。指针缺失/不可解析 → `false`（不碰）。
fn is_dangling_cas_gitdir(cas_wt_dir: &Path) -> bool {
    read_gitdir_pointer(&cas_wt_dir.join(".git")).is_some_and(|target| !target.exists())
}

/// `.wtfs-tmp*` 残留判定：修改时间早于 [`TMP_STALE_AFTER`]（future mtime /
/// 时钟回拨视为不残留）。
fn is_stale_tmp(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| m.elapsed().ok())
        .is_some_and(|age| age >= TMP_STALE_AFTER)
}

/// 递归收集 `dir` 树内过期的 `.wtfs-tmp*` 残留文件（深度上限防 junction 环）。
fn collect_stale_tmp(dir: &Path, depth: u32, out: &mut Vec<StaleTmpFile>) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            collect_stale_tmp(&path, depth - 1, out);
            continue;
        }
        if !entry.file_name().to_string_lossy().starts_with(".wtfs-tmp") {
            continue;
        }
        if is_stale_tmp(&path) {
            out.push(StaleTmpFile {
                path: path.to_string_lossy().into_owned(),
            });
        }
    }
}

/// `path` 是否位于 `root` 之下（canonicalize → 剥 `\\?\` / `\\?\UNC\` 前缀 →
/// `\` 归一 `/` → ASCII 小写的前缀比较；canonicalize 失败按原样归一）。
fn is_within(root: &Path, path: &Path) -> bool {
    let normalize = |p: &Path| {
        let candidate = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let raw = candidate.to_string_lossy();
        let stripped = raw.strip_prefix(r"\\?\UNC\").map_or_else(
            || raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string(),
            |rest| format!(r"\\{rest}"),
        );
        stripped.replace('\\', "/").to_ascii_lowercase()
    };
    let mut prefix = normalize(root);
    if !prefix.ends_with('/') {
        prefix.push('/');
    }
    normalize(path).starts_with(&prefix)
}

/// 打开 store 的 meta.db（缺失 → `None`：全新 store 无可回收项）。
/// 独立连接 + WAL，与 daemon 的连接并存。
fn open_meta_db(store_root: &Path) -> anyhow::Result<Option<Connection>> {
    let path = store_root.join("meta.db");
    if !path.is_file() {
        return Ok(None);
    }
    let conn = Connection::open(&path)
        .map_err(|e| anyhow::anyhow!("open {}: {e}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| anyhow::anyhow!("busy_timeout: {e}"))?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|e| anyhow::anyhow!("foreign_keys pragma: {e}"))?;
    Ok(Some(conn))
}

/// (id, status) 全量行；status 为 [`wtfs_core::WorktreeState`] 的小写文本。
fn worktree_rows(conn: &Connection) -> anyhow::Result<Vec<(i64, String)>> {
    let mut stmt = conn
        .prepare("SELECT id, status FROM worktrees")
        .map_err(|e| anyhow::anyhow!("query worktrees: {e}"))?;
    let rows = stmt
        .query_map(params![], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| anyhow::anyhow!("query worktrees: {e}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| anyhow::anyhow!("query worktrees: {e}"))?);
    }
    Ok(out)
}

fn referenced_template_ids(conn: &Connection) -> anyhow::Result<HashSet<i64>> {
    let mut stmt = conn
        .prepare(
            "SELECT DISTINCT template_id FROM worktrees WHERE template_id IS NOT NULL",
        )
        .map_err(|e| anyhow::anyhow!("query referenced templates: {e}"))?;
    let rows = stmt
        .query_map(params![], |r| r.get::<_, i64>(0))
        .map_err(|e| anyhow::anyhow!("query referenced templates: {e}"))?;
    let mut out = HashSet::new();
    for row in rows {
        out.insert(row.map_err(|e| anyhow::anyhow!("query referenced templates: {e}"))?);
    }
    Ok(out)
}

fn old_templates(
    conn: &Connection,
    referenced: HashSet<i64>,
    max_age: Duration,
) -> anyhow::Result<Vec<OldTemplate>> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let cutoff = now_ms.saturating_sub(max_age.as_millis() as i64);

    let mut stmt = conn
        .prepare(
            "SELECT id, base_commit, state, tree_path, created_at
             FROM templates
             WHERE state != 'building' AND created_at < ?1
             ORDER BY id",
        )
        .map_err(|e| anyhow::anyhow!("query templates: {e}"))?;
    let rows = stmt
        .query_map(params![cutoff], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })
        .map_err(|e| anyhow::anyhow!("query templates: {e}"))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, base_commit, state, tree_dir, created_at) =
            row.map_err(|e| anyhow::anyhow!("query templates: {e}"))?;
        if referenced.contains(&id) {
            continue;
        }
        let age_days =
            (now_ms - created_at).max(0) as f64 / (24.0 * 3600.0 * 1000.0);
        out.push(OldTemplate {
            id,
            base_commit,
            state,
            age_days: (age_days * 10.0).round() / 10.0,
            tree_dir,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wtfs_core::Db;

    struct Layout {
        dir: tempfile::TempDir,
        mount_root: PathBuf,
        store_root: PathBuf,
        conn: Connection,
    }

    fn layout() -> Layout {
        let dir = tempfile::tempdir().unwrap();
        let mount_root = dir.path().join(".tower").join("worktrees");
        let store_root = dir.path().join("store");
        std::fs::create_dir_all(&mount_root).unwrap();
        std::fs::create_dir_all(&store_root).unwrap();
        // schema 由 wtfs-core Db::open 创建；GC 用自己的连接读写同一文件。
        let db = Db::open(store_root.join("meta.db")).unwrap();
        drop(db);
        let conn = Connection::open(store_root.join("meta.db")).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        Layout { dir, mount_root, store_root, conn }
    }

    fn insert_worktree(l: &Layout, id: i64) {
        insert_worktree_with_status(l, id, "ready");
    }

    fn insert_worktree_with_status(l: &Layout, id: i64, status: &str) {
        l.conn
            .execute(
                "INSERT INTO worktrees(id, upper_path, status, config_json, created_at)
                 VALUES (?1, 'x', ?2, '{}', 0)",
                params![id, status],
            )
            .unwrap();
    }

    fn insert_template(l: &Layout, id: i64, created_at_ms: i64, state: &str, tree_dir: &Path) {
        l.conn
            .execute(
                "INSERT OR IGNORE INTO repos(id, root, created_at) VALUES (1, 'r', 0)",
                params![],
            )
            .unwrap();
        l.conn
            .execute(
                "INSERT INTO templates(id, repo_id, base_commit, tree_path, index_path, state, created_at)
                 VALUES (?1, 1, ?2, ?3, ?3, ?4, ?5)",
                params![id, format!("commit-{id}"), tree_dir.to_string_lossy(), state, created_at_ms],
            )
            .unwrap();
    }

    fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    fn ctx<'a>(l: &'a Layout, registry: Option<&'a wtfs_vfs::VfsRegistry>, mounted: bool) -> GcContext<'a> {
        GcContext {
            mount_root: &l.mount_root,
            store_root: &l.store_root,
            registry,
            mounted,
            max_age: Duration::from_secs(7 * 24 * 3600),
        }
    }

    fn open_registry(l: &Layout) -> wtfs_vfs::VfsRegistry {
        wtfs_vfs::VfsRegistry::open(wtfs_vfs::VfsConfig::new(
            l.dir.path().join("repo"),
            l.dir.path().join("vfs-store"),
        ))
        .unwrap()
    }

    fn register_cas(l: &Layout, registry: &wtfs_vfs::VfsRegistry, name: &str) {
        let real = l.dir.path().join("cas-real").join(name);
        std::fs::create_dir_all(&real).unwrap();
        let manifest = Arc::new(wtfs_cas::Manifest::parse(b"", "deadbeef").unwrap());
        let shared = Arc::new(wtfs_vfs::CasShared {
            cat: Arc::new(wtfs_cas::CatFile::new(l.dir.path().join("repo"))),
            cache: Arc::new(wtfs_cas::HydrationCache::open(l.dir.path().join("vfs-cache"))),
        });
        wtfs_vfs::register_cas_worktree(registry, name, &real, manifest, shared).unwrap();
    }

    #[test]
    fn parses_tower_names_only() {
        assert_eq!(parse_tower_worktree_id("wt-278"), Some(278));
        assert_eq!(parse_tower_worktree_id("wt-1"), Some(1));
        assert_eq!(parse_tower_worktree_id("wt-0"), None);
        assert_eq!(parse_tower_worktree_id("wt-x"), None);
        assert_eq!(parse_tower_worktree_id("wt-"), None);
        assert_eq!(parse_tower_worktree_id("wt-1a"), None);
        assert_eq!(parse_tower_worktree_id("dashboard-fork-1"), None);
        assert_eq!(parse_tower_worktree_id("custom-tree"), None);
        assert_eq!(parse_tower_worktree_id(""), None);
    }

    #[test]
    fn plan_and_apply_offline_respect_boundaries() {
        let l = layout();
        // 活跃 worktree：有 .git + 已注册 → 不动。
        std::fs::create_dir_all(l.mount_root.join("wt-6")).unwrap();
        std::fs::write(l.mount_root.join("wt-6").join(".git"), "gitdir: x").unwrap();
        insert_worktree(&l, 6);
        // dead：无 .git 但已注册。
        std::fs::create_dir_all(l.mount_root.join("wt-8").join("sub")).unwrap();
        insert_worktree(&l, 8);
        // dead：有 .git 但未注册。
        std::fs::create_dir_all(l.mount_root.join("wt-7")).unwrap();
        std::fs::write(l.mount_root.join("wt-7").join(".git"), "gitdir: x").unwrap();
        // 非 Tower 目录：永不动。
        std::fs::create_dir_all(l.mount_root.join("dashboard-fork-1")).unwrap();
        std::fs::write(l.mount_root.join("dashboard-fork-1").join("keep.txt"), "x").unwrap();
        // 非 wt-N 命名的注册目录：永不动。
        std::fs::create_dir_all(l.mount_root.join("custom-tree")).unwrap();

        // 孤儿 upper（无注册行）。
        let orphan_upper = l.store_root.join("worktrees").join("wt-99").join("upper");
        std::fs::create_dir_all(&orphan_upper).unwrap();
        // 存活 upper（有注册行）→ 不动。
        let live_upper = l.store_root.join("worktrees").join("wt-6").join("upper");
        std::fs::create_dir_all(&live_upper).unwrap();

        // 旧模板（无引用、30 天前）→ 回收；新鲜模板与被引用模板 → 不动。
        let old_tree = l.dir.path().join("store").join("templates").join("old");
        std::fs::create_dir_all(&old_tree).unwrap();
        std::fs::write(old_tree.join("f.txt"), "x").unwrap();
        insert_template(&l, 11, now_ms() - 30 * 24 * 3600 * 1000, "ready", &old_tree);
        let fresh_tree = l.dir.path().join("store").join("templates").join("fresh");
        std::fs::create_dir_all(&fresh_tree).unwrap();
        insert_template(&l, 12, now_ms(), "ready", &fresh_tree);
        let referenced_tree = l.dir.path().join("store").join("templates").join("refd");
        std::fs::create_dir_all(&referenced_tree).unwrap();
        insert_template(&l, 13, now_ms() - 30 * 24 * 3600 * 1000, "ready", &referenced_tree);
        l.conn
            .execute(
                "UPDATE worktrees SET template_id = 13 WHERE id = 6",
                params![],
            )
            .unwrap();
        // building 状态：即便旧也不回收。
        let building_tree = l.dir.path().join("store").join("templates").join("bld");
        std::fs::create_dir_all(&building_tree).unwrap();
        insert_template(&l, 14, now_ms() - 30 * 24 * 3600 * 1000, "building", &building_tree);

        let gc_ctx = ctx(&l, None, false);
        let gc_plan = plan(&gc_ctx).unwrap();

        assert_eq!(
            gc_plan
                .dead_dirs
                .iter()
                .map(|d| (d.name.as_str(), d.reason.as_str()))
                .collect::<Vec<_>>(),
            vec![("wt-7", "unregistered"), ("wt-8", "no .git")]
        );
        assert_eq!(gc_plan.orphan_uppers.len(), 1);
        assert_eq!(gc_plan.orphan_uppers[0].worktree_id, 99);
        assert_eq!(
            gc_plan.old_templates.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![11]
        );
        assert!(!gc_plan.is_empty());

        let report = apply(&gc_ctx, &gc_plan).unwrap();
        assert_eq!(report.removed_dead_dirs, 2);
        assert_eq!(report.removed_uppers, 1);
        assert_eq!(report.removed_templates, 1);
        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);

        // 活跃项完好。
        assert!(l.mount_root.join("wt-6").join(".git").exists());
        assert!(live_upper.exists());
        assert!(l.mount_root.join("dashboard-fork-1").join("keep.txt").exists());
        assert!(l.mount_root.join("custom-tree").exists());
        assert!(fresh_tree.exists());
        assert!(referenced_tree.exists());
        assert!(building_tree.exists());
        // dead 已清。
        assert!(!l.mount_root.join("wt-7").exists());
        assert!(!l.mount_root.join("wt-8").exists());
        assert!(!orphan_upper.exists());
        assert!(!old_tree.exists());
        // DB 行已删（8）、保留（6）。
        let count: i64 = l
            .conn
            .query_row("SELECT COUNT(*) FROM worktrees", params![], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let count: i64 = l
            .conn
            .query_row("SELECT COUNT(*) FROM templates", params![], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 3);
    }

    #[test]
    fn daemon_mode_keeps_memory_views_and_clears_unrouted_dead() {
        let l = layout();
        // 内存态 B1 视图（auto_register）：存活，绝不注销删除。
        std::fs::create_dir_all(l.mount_root.join("wt-5").join("sub")).unwrap();
        std::fs::write(l.mount_root.join("wt-5").join("stale.txt"), "x").unwrap();
        let registry = open_registry(&l);
        registry.auto_register("wt-5").unwrap();
        assert!(registry.get("wt-5").is_some());

        // 无路由的 dead：ready 行 + 无 .git → 回收（注销为 no-op，挂载视图
        // 目录由 FS 持有，不物理删）。
        std::fs::create_dir_all(l.mount_root.join("wt-8").join("sub")).unwrap();
        insert_worktree(&l, 8);
        let upper8 = l.store_root.join("worktrees").join("wt-8").join("upper");
        std::fs::create_dir_all(&upper8).unwrap();

        let gc_ctx = ctx(&l, Some(&registry), true);
        let gc_plan = plan(&gc_ctx).unwrap();
        assert!(
            !gc_plan.dead_dirs.iter().any(|d| d.name == "wt-5"),
            "内存态 B1 视图不得判 dead"
        );
        assert!(gc_plan.dead_dirs.iter().any(|d| d.name == "wt-8"));
        let report = apply(&gc_ctx, &gc_plan).unwrap();
        assert_eq!(report.removed_dead_dirs, 1);
        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
        assert!(registry.get("wt-5").is_some(), "存活视图路由保留");
        assert!(l.mount_root.join("wt-5").exists(), "存活视图目录保留");
        assert!(!upper8.exists(), "dead 的 upper 已清");
        assert!(
            l.mount_root.join("wt-8").exists(),
            "mounted 模式不物理删挂载视图目录（由 FS 注销）"
        );
    }

    #[test]
    fn live_cas_view_is_never_dead() {
        let l = layout();
        // 挂载视图目录：带 .git、无 DB 行——无视图时本应判 "unregistered"。
        std::fs::create_dir_all(l.mount_root.join("wt-9").join("sub")).unwrap();
        std::fs::write(l.mount_root.join("wt-9").join(".git"), "gitdir: x").unwrap();

        let registry = open_registry(&l);
        register_cas(&l, &registry, "wt-9");

        let gc_ctx = ctx(&l, Some(&registry), true);
        let gc_plan = plan(&gc_ctx).unwrap();
        assert!(
            !gc_plan.dead_dirs.iter().any(|d| d.name == "wt-9"),
            "存活 CAS 视图不得判 dead"
        );
        let report = apply(&gc_ctx, &gc_plan).unwrap();
        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
        assert!(l.mount_root.join("wt-9").exists(), "存活视图目录保留");
        assert!(registry.get_backend("wt-9").is_some());
    }

    #[test]
    fn initializing_b1_row_is_never_dead() {
        let l = layout();
        // B1 初始化窗口：目录已建（mkdir 钩子），.git/checkout 未落。
        std::fs::create_dir_all(l.mount_root.join("wt-4").join("sub")).unwrap();
        insert_worktree_with_status(&l, 4, "initializing");

        let gc_ctx = ctx(&l, None, false);
        let gc_plan = plan(&gc_ctx).unwrap();
        assert!(
            !gc_plan.dead_dirs.iter().any(|d| d.name == "wt-4"),
            "Initializing 行的 B1 worktree 不得判 dead"
        );
        let report = apply(&gc_ctx, &gc_plan).unwrap();
        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
        assert!(l.mount_root.join("wt-4").exists());
        let status: String = l
            .conn
            .query_row(
                "SELECT status FROM worktrees WHERE id = 4",
                params![],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "initializing");
    }

    #[test]
    fn empty_store_plans_nothing() {
        // store 无 meta.db（全新布局）：计划为空，不报错。
        // 注意：不能先建库再删文件——Windows 上 SQLite 连接持有句柄时删除失败。
        let dir = tempfile::tempdir().unwrap();
        let mount_root = dir.path().join(".tower").join("worktrees");
        let store_root = dir.path().join("store");
        std::fs::create_dir_all(&mount_root).unwrap();
        std::fs::create_dir_all(&store_root).unwrap();
        let gc_ctx = GcContext {
            mount_root: &mount_root,
            store_root: &store_root,
            registry: None,
            mounted: false,
            max_age: Duration::from_secs(7 * 24 * 3600),
        };
        let gc_plan = plan(&gc_ctx).unwrap();
        assert!(gc_plan.is_empty());
    }

    #[test]
    fn orphan_cas_meta_is_planned_and_removed() {
        let l = layout();
        let meta = l.store_root.join("cas-meta").join("wt-7");
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::write(meta.join("markers.log"), b"x").unwrap();
        let gc_ctx = ctx(&l, None, false);
        let gc_plan = plan(&gc_ctx).unwrap();
        assert!(gc_plan.orphan_cas_meta.iter().any(|m| m.name == "wt-7"));
        let report = apply(&gc_ctx, &gc_plan).unwrap();
        assert_eq!(report.removed_cas_meta, 1);
        assert!(!meta.exists());
    }

    #[test]
    fn cas_meta_with_real_worktree_is_kept() {
        let l = layout();
        let meta = l.store_root.join("cas-meta").join("wt-8");
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::create_dir_all(l.store_root.join("cas-wt").join("wt-8")).unwrap();
        let gc_ctx = ctx(&l, None, false);
        let gc_plan = plan(&gc_ctx).unwrap();
        assert!(!gc_plan.orphan_cas_meta.iter().any(|m| m.name == "wt-8"));
        assert!(
            !gc_plan.dead_cas_worktrees.iter().any(|d| d.name == "wt-8"),
            "无 .git 的自建模拟目录不碰"
        );
    }

    #[test]
    fn pruned_cas_wt_is_planned_and_removed() {
        let l = layout();
        let wt = l.store_root.join("cas-wt").join("wt-3");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join("a.txt"), b"x").unwrap();
        // `.git` 指针指向已不存在的管理目录（被 git worktree prune）。
        let gone_meta = l.store_root.join("cas-meta-gone").join("wt-3");
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gone_meta.display())).unwrap();

        let gc_ctx = ctx(&l, None, false);
        let gc_plan = plan(&gc_ctx).unwrap();
        assert!(gc_plan.dead_cas_worktrees.iter().any(|d| d.name == "wt-3"));

        let report = apply(&gc_ctx, &gc_plan).unwrap();
        assert_eq!(report.removed_cas_worktrees, 1);
        assert!(!wt.exists(), "prune 残留需清理");
    }

    #[test]
    fn cas_wt_with_live_gitdir_or_no_git_is_kept() {
        let l = layout();
        // `.git` 指向仍存在的管理目录：存活，保留。
        let live = l.store_root.join("cas-wt").join("wt-4");
        std::fs::create_dir_all(&live).unwrap();
        let managed = l.dir.path().join("git-common").join("worktrees").join("wt-4");
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::write(live.join(".git"), format!("gitdir: {}\n", managed.display())).unwrap();
        // 无 `.git` 的空目录（自建模拟目录）：不碰。
        let bare = l.store_root.join("cas-wt").join("wt-5");
        std::fs::create_dir_all(&bare).unwrap();

        let gc_ctx = ctx(&l, None, false);
        let gc_plan = plan(&gc_ctx).unwrap();
        assert!(
            gc_plan.dead_cas_worktrees.is_empty(),
            "{:?}",
            gc_plan.dead_cas_worktrees
        );

        let report = apply(&gc_ctx, &gc_plan).unwrap();
        assert_eq!(report.removed_cas_worktrees, 0);
        assert!(live.exists());
        assert!(bare.exists());
    }

    #[test]
    fn pruned_cas_wt_repaired_between_plan_and_apply_is_kept() {
        let l = layout();
        let wt = l.store_root.join("cas-wt").join("wt-3");
        std::fs::create_dir_all(&wt).unwrap();
        let managed = l.dir.path().join("git-common").join("worktrees").join("wt-3");
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", managed.display())).unwrap();

        let gc_ctx = ctx(&l, None, false);
        let gc_plan = plan(&gc_ctx).unwrap();
        assert!(gc_plan.dead_cas_worktrees.iter().any(|d| d.name == "wt-3"));

        // plan→apply 之间管理目录回来了（worktree repair）→ 跳过。
        std::fs::create_dir_all(&managed).unwrap();
        let report = apply(&gc_ctx, &gc_plan).unwrap();
        assert_eq!(report.removed_cas_worktrees, 0);
        assert!(wt.exists(), "指针恢复后不得删除");
        assert!(
            report.errors.iter().any(|e| e.contains("live again")),
            "errors: {:?}",
            report.errors
        );
    }

    #[test]
    fn gc_sweeps_hydration_tmp_files() {
        let l = layout();
        let shard = l.store_root.join("cas-cache").join("aa");
        std::fs::create_dir_all(&shard).unwrap();
        let tmp = shard.join(".tmp-1-1");
        std::fs::write(&tmp, b"x").unwrap();
        let gc_ctx = ctx(&l, None, false);
        let gc_plan = plan(&gc_ctx).unwrap();
        let report = apply_with_cache(&gc_ctx, &gc_plan, None, DEFAULT_CACHE_MAX_BYTES).unwrap();
        assert!(!tmp.exists());
        assert!(report.removed_cache_files >= 1);
    }

    #[test]
    fn apply_with_cache_evicts_explicit_cache_online() {
        let l = layout();
        // 在线模式（registry Some）：缓存逐出也必须执行。预算压到 1KiB，
        // 使唯一的 4KiB 缓存条目（合法 oid 命名）必被逐出。
        let shard = l.dir.path().join("shared-cache").join("ab");
        std::fs::create_dir_all(&shard).unwrap();
        let old = shard.join("ababccddeeff00112233445566778899aabbccdd");
        std::fs::write(&old, vec![0u8; 4096]).unwrap();
        set_mtime(&old, std::time::SystemTime::now() - Duration::from_secs(3600));

        let registry = open_registry(&l);
        let gc_ctx = ctx(&l, Some(&registry), true);
        let gc_plan = plan(&gc_ctx).unwrap();
        let cache = wtfs_cas::HydrationCache::open_cache_dir(l.dir.path().join("shared-cache"));
        let report = apply_with_cache(&gc_ctx, &gc_plan, Some(&cache), 1024).unwrap();
        assert!(!old.exists(), "在线模式显式缓存也需逐出");
        assert!(report.removed_cache_files >= 1);
    }

    #[test]
    fn stale_wtfs_tmp_files_are_swept() {
        let l = layout();
        // 存活 upper（wt-6 有注册行）内的陈旧 tmp（含子目录层级）。
        let upper = l
            .store_root
            .join("worktrees")
            .join("wt-6")
            .join("upper")
            .join("sub");
        std::fs::create_dir_all(&upper).unwrap();
        let old_tmp = upper.join(".wtfs-tmp-old");
        std::fs::write(&old_tmp, b"x").unwrap();
        set_mtime(&old_tmp, std::time::SystemTime::now() - Duration::from_secs(11 * 60));
        // 存活 cas-wt 内的新鲜 tmp：不扫。
        let cas_wt = l.store_root.join("cas-wt").join("wt-7");
        std::fs::create_dir_all(&cas_wt).unwrap();
        std::fs::write(cas_wt.join(".wtfs-tmp-fresh"), b"x").unwrap();
        insert_worktree(&l, 6);

        let gc_ctx = ctx(&l, None, false);
        let gc_plan = plan(&gc_ctx).unwrap();
        assert!(
            gc_plan
                .stale_tmp_files
                .iter()
                .any(|t| t.path.ends_with(".wtfs-tmp-old")),
            "{:?}",
            gc_plan.stale_tmp_files
        );
        assert!(
            !gc_plan
                .stale_tmp_files
                .iter()
                .any(|t| t.path.ends_with(".wtfs-tmp-fresh")),
            "新鲜 tmp 不得清扫"
        );

        let report = apply(&gc_ctx, &gc_plan).unwrap();
        assert_eq!(report.removed_tmp_files, 1);
        assert!(!old_tmp.exists());
        assert!(cas_wt.join(".wtfs-tmp-fresh").exists());
        assert!(upper.exists(), "upper 目录本身保留");
    }

    #[test]
    fn orphan_upper_recheck_skips_newly_registered() {
        let l = layout();
        let orphan_upper = l.store_root.join("worktrees").join("wt-99").join("upper");
        std::fs::create_dir_all(&orphan_upper).unwrap();
        std::fs::write(orphan_upper.join("f.txt"), b"x").unwrap();

        let gc_ctx = ctx(&l, None, false);
        let gc_plan = plan(&gc_ctx).unwrap();
        assert_eq!(gc_plan.orphan_uppers.len(), 1);

        // plan→apply 之间该 id 被新 worktree 复用注册。
        insert_worktree(&l, 99);
        let report = apply(&gc_ctx, &gc_plan).unwrap();
        assert!(orphan_upper.exists(), "重新注册的 upper 不得删除");
        assert_eq!(report.removed_uppers, 0);
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("wt-99") && e.contains("registered again")),
            "errors: {:?}",
            report.errors
        );
    }

    #[test]
    fn orphan_upper_appearing_after_plan_is_removed() {
        let l = layout();
        let late = l.store_root.join("worktrees").join("wt-77").join("upper");
        let gc_ctx = ctx(&l, None, false);
        let gc_plan = plan(&gc_ctx).unwrap();
        assert!(gc_plan.is_empty());

        // plan→apply 之间新出现的孤儿 upper（daemon 刚注销的 worktree）。
        std::fs::create_dir_all(&late).unwrap();
        let report = apply(&gc_ctx, &gc_plan).unwrap();
        assert!(!late.exists(), "apply 期新孤儿 upper 也需回收");
        assert_eq!(report.removed_uppers, 1);
        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
    }

    #[test]
    fn template_recheck_and_store_root_containment() {
        let l = layout();
        // 旧模板 A：apply 前被新 worktree 引用 → 跳过。
        let tree_a = l.dir.path().join("store").join("templates").join("re-refd");
        std::fs::create_dir_all(&tree_a).unwrap();
        std::fs::write(tree_a.join("f.txt"), b"x").unwrap();
        insert_template(&l, 21, now_ms() - 30 * 24 * 3600 * 1000, "ready", &tree_a);
        // 旧模板 B：树目录在 store_root 之外 → 整体跳过（不删行不删树）。
        let tree_b = l.dir.path().join("outside").join("evil-template");
        std::fs::create_dir_all(&tree_b).unwrap();
        std::fs::write(tree_b.join("keep.txt"), b"x").unwrap();
        insert_template(&l, 22, now_ms() - 30 * 24 * 3600 * 1000, "ready", &tree_b);

        let gc_ctx = ctx(&l, None, false);
        let gc_plan = plan(&gc_ctx).unwrap();
        assert_eq!(
            gc_plan.old_templates.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![21, 22]
        );

        // plan→apply 之间模板 A 被 worktree 引用。
        insert_worktree(&l, 6);
        l.conn
            .execute(
                "UPDATE worktrees SET template_id = 21 WHERE id = 6",
                params![],
            )
            .unwrap();

        let report = apply(&gc_ctx, &gc_plan).unwrap();
        assert_eq!(report.removed_templates, 0);
        assert!(tree_a.exists(), "被引用的模板树保留");
        assert!(tree_b.exists(), "store_root 之外的树目录绝不删除");
        let count: i64 = l
            .conn
            .query_row("SELECT COUNT(*) FROM templates", params![], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2, "两个模板行都必须保留");
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("template 21") && e.contains("referenced")),
            "errors: {:?}",
            report.errors
        );
        assert!(
            report.errors.iter().any(|e| e.contains("outside store root")),
            "errors: {:?}",
            report.errors
        );
    }

    fn set_mtime(path: &Path, t: std::time::SystemTime) {
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap();
        file.set_modified(t).unwrap();
    }
}
