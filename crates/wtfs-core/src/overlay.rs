//! 单个 worktree 的 overlay 视图引擎（spec §6.5/§7：[`OverlayStore`] 之上的语义层）。
//!
//! * 解析顺序：upper > whiteout/opaque > lower；目录 = lower ∪ upper 再剔除
//!   被隐藏项。
//! * 文件级重命名 = whiteout 源 + upper 搬移/copy-up；目录级重命名默认
//!   EXDEV（OverlayFS 无 redirect_dir 的默认行为；仅 upper-only 目录可纯物理
//!   rename）。rename 映射（redirect 标记）只由 v3→v4 迁移产生并继续可读。
//! * 写入路径 dedupe：流式写临时文件并同步 blake3，与模板一致则丢弃副本回落
//!   lower，不同则落 upper；模板缺失时全部 upper（全量 copy 兜底），绝不丢数据。
//! * stat 纯推导（M11/B110100，OverlayFS 三态口径）：lower 文件固定
//!   dev/ino/mtime/ctime（size/mode 来自模板，mtime = per-worktree epoch）；
//!   upper 文件/目录 = 真实文件系统 mtime；ino = 路径稳定哈希（根目录固定值）；
//!   whiteout/not-found → None。**零写副作用、零 DB 读**：标记树
//!   （[`crate::overlay_markers`]）在打开时一次性装载进内存镜像，模板清单在
//!   打开时构建成目录索引（目录集合 + 每目录子项），status/list 热路径不再
//!   逐 entry 查库或扫标记。
//! * M12/B120100 标记日志：删除墓碑（whiteout，含目录 opaque 语义）持久化
//!   为 `meta/markers.log` 的 **append-only 日志**（ready 态每删除/撤销一条
//!   µs 级追加记录，句柄常驻，无 fsync；撕裂尾记录在重放时忽略——被删
//!   lower 内容可能重现，spec §8.3 允许，与 M11 一致）；rename 映射
//!   （redirect，仅迁移产物）在 `meta/redirect/`。内存镜像（[`MetaState`]）
//!   是读路径真相（打开时重放装载，写路径同步追加），零标记文件 I/O。
//!   readdir 合并按目录应用标记（逐名 whiteout/redirect 过滤），不做全树
//!   扫描；被删目录重建后仅显示 upper 内容。**initializing 期删除标记只
//!   缓冲在内存**（git checkout 的 unlink→重建循环每文件产生一对标记增删，
//!   缓冲后干净检出零标记写入），[`Overlay::mark_ready`] 把存活集合一次性
//!   写成快照再切状态（崩溃丢缓冲 = 被删 lower 内容重现）；ready 态即时
//!   追加。
//! * M9/B090100 暂存写零拷贝终裁：[`Overlay::finish_staged`] 接收暂存期已
//!   流式算好的哈希/长度/内容（内存或溢写路径），一致 → 丢弃回落 lower
//!   （零 upper 文件、零临时副本；内存暂存零 fsync）；否则溢写同卷改名 /
//!   内存经 TEMP_PREFIX 临时文件原子改名，恰好一次 fsync（溢写的 fsync 在
//!   元数据锁外完成）。copy_up / rename 的 lower 源拷贝同样经同目录临时
//!   文件 + fsync + 原子 rename。[`Overlay::write_from`]
//!   保留给 ready 就地与通用写；[`OverlayIoStats`] 插桩 upper 物化与 fsync
//!   次数（测试/诊断）。
//! * M11：`dedupe` / `file_ids` / `stat_cache` 三张派生表删除（schema v3）。
//!   写入决策仍然当场计算（决定内容回落 lower 还是留 upper），只是不再落库
//!   ——upper 物理文件存在即 Upper、缺失即 Lower，状态天然可推导；copy-up /
//!   lower 经 rename 落 upper 的内容与模板一致，mtime 归一到 per-worktree
//!   epoch，index 对齐不因 copy-up 破坏。
//!
//! 约定：upper 根下以 `.wtfs-tmp` 开头的名字是写入临时文件，对视图不可见；
//! 写入请求若使用该前缀名会被拒绝。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use lru::LruCache;
use parking_lot::{Mutex, MutexGuard};

use std::sync::atomic::AtomicI64 as DiagAtomic;
/// 诊断：initializing 期缓冲的删除标记 add/remove 次数（mark_ready 时随
/// 观测日志输出；O(1) 原子计数，不构成热路径成本）。
static DIAG_W_ADD: DiagAtomic = DiagAtomic::new(0);
static DIAG_W_DEL: DiagAtomic = DiagAtomic::new(0);

use crate::overlay_markers::MarkerStore;
use crate::overlay_store::{SqliteOverlayStore, derive_ino};
use crate::profiling::{Metric, Span};
use crate::{
    DedupeState, Error, FileAttributes, FileHash, FileHashMap, OverlayConfig, OverlayStore,
    Result, Stat, TemplateFile, WorktreeId, validate_relative_path,
};

/// upper 内写入临时文件的名字前缀（对视图隐藏，崩溃残留由 gc 清理）。
pub const TEMP_PREFIX: &str = ".wtfs-tmp";

/// 暂存写终裁的内容来源（[`Overlay::finish_staged`]）。
#[derive(Debug)]
pub enum StagedContent<'a> {
    /// 完整内容已在内存。
    Memory(&'a [u8]),
    /// 溢写文件（upper 目录内 `.wtfs-tmp-w-*`，与最终 upper 路径同卷）。
    /// 调用方必须已关闭句柄（Windows 不允许 rename 打开中的文件）；
    /// core 负责 fsync 与 rename/删除消费。
    Spill(&'a Path),
}

/// overlay I/O 计数器（M9/B090100 测试插桩/诊断）：upper 物化与 fsync
/// （`sync_all`）累计次数。按 overlay 实例隔离，并行测试可各自断言；
/// 非稳定性承诺，不作为公共 API 维护。
#[derive(Debug, Default)]
pub struct OverlayIoStats {
    upper_writes: AtomicU64,
    fsyncs: AtomicU64,
}

impl OverlayIoStats {
    /// upper 侧文件物化次数（`finish_staged`/`write_from` 落 upper、
    /// `copy_up`、VFS 新建 upper 写句柄）。
    pub fn upper_writes(&self) -> u64 {
        self.upper_writes.load(Ordering::Relaxed)
    }

    /// `File::sync_all` 调用次数（物化 upper 的文件数 + copy_up/rename 的
    /// lower 源拷贝 + 溢写锁前预 fsync；溢写随后 dedupe 回落只计 fsync 不计
    /// 物化，内存暂存的干净 checkout 为 0）。
    pub fn fsyncs(&self) -> u64 {
        self.fsyncs.load(Ordering::Relaxed)
    }

    /// 清零（测试分段断言用）。
    pub fn reset(&self) {
        self.upper_writes.store(0, Ordering::Relaxed);
        self.fsyncs.store(0, Ordering::Relaxed);
    }

    /// 记一次 upper 物化（core 内部写路径 + VFS 新建 upper 写句柄共用）。
    pub fn record_upper_write(&self) {
        self.upper_writes.fetch_add(1, Ordering::Relaxed);
    }

    fn record_fsync(&self) {
        self.fsyncs.fetch_add(1, Ordering::Relaxed);
    }
}

/// overlay 根目录的固定 ino（路径哈希前的特例值）。
pub const ROOT_FILE_ID: u64 = 1;

/// 解析结果（spec §6.5）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    NotFound,
    /// 被 whiteout 删除且 upper/lower 均无（VFS 语义 = 不存在）。
    Whiteout,
    /// upper 命中；`path` 为 upper 物理路径。
    Upper { path: PathBuf },
    /// lower 命中；`path` 为模板树内物理路径。
    Lower { file: TemplateFile, path: PathBuf },
    /// 目录：lower/upper 两侧存在性（合并枚举时用）。
    Directory { has_lower: bool, has_upper: bool },
}

/// 目录条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Directory,
}

/// [`Overlay::list`] 的条目；`rel` 是相对 overlay 根的完整路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayDirEntry {
    pub name: String,
    pub rel: String,
    pub kind: EntryKind,
}

/// lower 侧查找时经过 redirect 映射改写的结果（映射来源 = redirect 标记，
/// 仅 v3→v4 迁移会产生；M12 起目录级 rename 默认 EXDEV，不再新增映射）。
/// `Same` 借用调用方路径（M13：读路径零分配；`Mapped` 仅迁移产物才会走
/// 堆分配路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LowerLookup<'a> {
    /// 无 redirect 命中，lower 路径即原路径。
    Same(std::borrow::Cow<'a, str>),
    /// 命中 redirect：lower 侧应查改写后的路径。
    Mapped(std::borrow::Cow<'a, str>),
    /// 位于某 redirect 的 from 子树下（目录改名前已搬走），lower 侧不可见。
    MovedAway,
}

/// rename/redirect 映射的纯改写（单层映射；链式 rename 不支持）。
pub(crate) fn map_to_lower_with<'a>(renames: &[(String, String)], rel: &'a str) -> LowerLookup<'a> {
    let span = Span::start();
    let out = map_to_lower_with_inner(renames, rel);
    span.done(Metric::OvMapToLower);
    out
}

fn map_to_lower_with_inner<'a>(renames: &[(String, String)], rel: &'a str) -> LowerLookup<'a> {
    for (from, to) in renames {
        if rel == to {
            return LowerLookup::Mapped(std::borrow::Cow::Owned(from.clone()));
        }
        if let Some(suffix) = rel.strip_prefix(&format!("{to}/")) {
            return LowerLookup::Mapped(std::borrow::Cow::Owned(format!("{from}/{suffix}")));
        }
    }
    for (from, _) in renames {
        if rel == from || rel.starts_with(&format!("{from}/")) {
            return LowerLookup::MovedAway;
        }
    }
    LowerLookup::Same(std::borrow::Cow::Borrowed(rel))
}

/// `mapped` 是否被删除标记挡住（自身或任一祖先目录命中）。
pub(crate) fn whiteout_blocks(mapped: &str, whites: &HashSet<String>) -> bool {
    if mapped.is_empty() {
        return false;
    }
    if whites.contains(mapped) {
        return true;
    }
    ancestor_whiteout_blocks(mapped, whites)
}

/// 仅祖先目录命中（不含路径自身）。路径自身的 whiteout 可以被
/// `remove_whiteout` 精确撤销，回落 lower 后仍然可见；祖先目录的删除标记
/// 则会继续隐藏子树，回落会导致"写入成功但文件不可见"。
pub(crate) fn ancestor_whiteout_blocks(mapped: &str, whites: &HashSet<String>) -> bool {
    let mut cur = mapped;
    while let Some(idx) = cur.rfind('/') {
        cur = &cur[..idx];
        if whites.contains(cur) {
            return true;
        }
    }
    false
}

fn basename(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn is_temp_name(name: &str) -> bool {
    name.starts_with(TEMP_PREFIX)
}


fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// upper 负存在缓存容量（有界 LRU；超容逐出最久未用条目，防长会话无界增长）。
const UPPER_NEG_CACHE_CAP: usize = 65_536;

fn new_upper_neg_cache() -> LruCache<String, ()> {
    LruCache::new(std::num::NonZeroUsize::new(UPPER_NEG_CACHE_CAP).unwrap())
}

/// upper 负存在缓存的精确失效：pop 该视图路径及其全部祖先目录键（单文件
/// upper 变更只影响这条链的存在性，其余负条目保持有效）。
fn upper_neg_pop_path(neg: &mut LruCache<String, ()>, rel: &str) {
    let _ = neg.pop(rel);
    let mut cur = rel;
    while let Some(idx) = cur.rfind('/') {
        cur = &cur[..idx];
        let _ = neg.pop(cur);
    }
}

/// copy-up / rename 的 lower 源拷贝临时文件名（`TEMP_PREFIX` 前缀：视图隐藏、
/// 崩溃残留由 gc 回收；`-c-` 段区分于写入暂存，便于诊断残留来源）。
fn copy_temp_name() -> String {
    format!(
        "{TEMP_PREFIX}-c-{}-{}",
        std::process::id(),
        TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// 临时文件原子替换最终 upper 路径；失败清理临时文件（upper 端零半截可见
/// 文件；崩溃残留由 gc 回收）。
fn rename_tmp_into_place(tmp: &Path, final_path: &Path) -> Result<()> {
    if let Err(e) = std::fs::rename(tmp, final_path) {
        let _ = std::fs::remove_file(tmp);
        return Err(e.into());
    }
    Ok(())
}

/// lower（模板清单）的内存索引：文件表 + 目录集合 + 每目录直接子项。
/// Overlay 打开时一次构建（O(模板文件数)）；解析/枚举/stat 全部内存查询——
/// 旧的"list 全表前缀过滤"与"has_lower_dir 逐 key starts_with"分别被
/// O(子项数) 与 O(1) 取代。
#[derive(Debug)]
struct LowerIndex {
    files: FileHashMap,
    /// 全部目录路径（不含根 `""`）；`a/b.txt` 注册 `a`。
    dirs: HashSet<String>,
    /// 目录 → 直接子项（name → kind）；根目录键 `""`。
    children: HashMap<String, BTreeMap<String, EntryKind>>,
}

impl LowerIndex {
    fn build(files: FileHashMap) -> Self {
        let mut dirs = HashSet::new();
        let mut children: HashMap<String, BTreeMap<String, EntryKind>> = HashMap::new();
        for path in files.keys() {
            let comps: Vec<&str> = path.split('/').collect();
            let mut parent = String::new();
            for (i, comp) in comps.iter().enumerate() {
                let is_last = i + 1 == comps.len();
                children
                    .entry(parent.clone())
                    .or_default()
                    .insert(
                        (*comp).to_string(),
                        if is_last { EntryKind::File } else { EntryKind::Directory },
                    );
                if !is_last {
                    parent = if parent.is_empty() {
                        (*comp).to_string()
                    } else {
                        format!("{parent}/{comp}")
                    };
                    dirs.insert(parent.clone());
                }
            }
        }
        Self { files, dirs, children }
    }

    fn file(&self, mapped: &str) -> Option<&TemplateFile> {
        self.files.get(mapped)
    }

    fn has_dir(&self, mapped: &str) -> bool {
        self.dirs.contains(mapped)
    }

    fn has_file_or_dir(&self, mapped: &str) -> bool {
        self.files.contains_key(mapped) || self.dirs.contains(mapped)
    }

    fn children_of(&self, mapped: &str) -> Option<&BTreeMap<String, EntryKind>> {
        self.children.get(mapped)
    }
}

/// overlay 视图：config + lower 模板索引 + 元数据存储 + 标记树内存镜像。
pub struct Overlay {
    config: OverlayConfig,
    /// lower 模板索引；`None` = 无模板（全量 copy 模式）。
    lower: Option<LowerIndex>,
    store: Arc<SqliteOverlayStore>,
    /// worktree 私有标记存储（upper 内 whiteout + meta/redirect）。
    markers: MarkerStore,
    /// initializing 标志 + 标记树内存镜像（同锁）：标志缓存自
    /// worktrees.status；镜像在打开时从标记树一次装载，写路径同步更新镜像
    /// 与标记文件。per-file 操作不再查库、不再扫标记树。
    meta: Mutex<MetaState>,
    /// upper 负存在缓存（M14/B140100）：确证"upper 无此视图路径"的 rel 集合
    /// （探测错误仅 raw_os_error 2/3 视为确证不存在，见 [`Overlay::probe_upper`]）。
    /// 只缓存负结果——"存在"永不缓存（正结果一律真探测，脏 worktree 的
    /// stat/读取语义与无缓存时逐字节一致）。有界 LRU
    /// （[`UPPER_NEG_CACHE_CAP`]，超容逐出最久未用条目）。失效策略：
    /// core 写路径的单文件变更精确失效该路径及其祖先目录键
    /// （[`MetaCtx::touch_upper_path`] / [`Overlay::touch_upper_path_unlocked`]），
    /// 目录级 rename/remove 与 VFS 旁路变更（[`Overlay::note_upper_mutation`]）
    /// 整表清空——git worktree remove 这类"只删 lower"的窗口里零 upper 变更，
    /// 整窗缓存存活，每 unlink ~10 次 NT 探测收敛为每路径首次一次。独立于
    /// `meta` 锁；加锁次序恒为 meta → upper_neg（probe_upper 在持 meta 时
    /// 获取本锁），无反向路径。旁路直写 upper（绕过 FS 的外部编辑）在下一次
    /// 失效前不可见；upper 目录是 daemon 私有存储，不在受支持语义内
    /// （docs §限制）。
    upper_neg: Mutex<LruCache<String, ()>>,
    /// I/O 插桩计数（upper 物化 / fsync；测试与诊断用）。
    io: OverlayIoStats,
}

/// [`Overlay::meta` 的守卫状态]：initializing 标志 + 标记树内存镜像。
///
/// 打开时从标记树一次性装载；写路径先更新镜像再写标记文件（同一把锁内，
/// 两者不发散）。标记文件是持久真相，镜像只服务读热路径。
#[derive(Debug, Default)]
struct MetaState {
    initializing: bool,
    /// 删除标记路径（lower 命名空间；文件与目录删除共用，阻塞语义同构）。
    whites: HashSet<String>,
    /// 目录改名映射 (from → to)，保持插入序（与标记树装载序一致；仅迁移产生）。
    redirects: Vec<(String, String)>,
}

/// 元数据操作上下文：持锁镜像 + 标记树句柄。写方法同步更新镜像与标记文件，
/// initializing / ready 行为一致（标记即时持久，零事务）。
struct MetaCtx<'a> {
    guard: MutexGuard<'a, MetaState>,
    markers: &'a MarkerStore,
    /// upper 负存在缓存（[`Overlay::upper_neg`] 文档）；加锁次序 meta → 本锁。
    upper_neg: &'a Mutex<LruCache<String, ()>>,
}

impl<'a> MetaCtx<'a> {
    /// 全部目录改名映射 (from → to)；内存镜像，零 I/O。
    fn redirects(&self) -> &[(String, String)] {
        &self.guard.redirects
    }

    /// 记 whiteout（删除 lower 文件/目录）：镜像 + 标记文件。
    ///
    /// **initializing 期仅缓冲在内存（M8 模式的 M12 适配）**：git checkout
    /// 对按名可见的 lower 文件走"lstat→unlink→CREATE_NEW 重建"，每个文件
    /// 产生一对标记创建/撤销——立即落盘会让干净检出多出 ~1 万次 NTFS
    /// 创建/删除（评审 P1 实测 add +6s）。缓冲到 mark_ready 时一次性把
    /// 存活集合同步为 `meta/markers.log` 快照（空集 = 零写入）；ready 态即时追加。
    fn add_whiteout(&mut self, path: &str) -> Result<()> {
        validate_relative_path(path)?;
        DIAG_W_ADD.fetch_add(1, Ordering::Relaxed);
        if self.guard.initializing {
            self.guard.whites.insert(path.to_string());
            return Ok(());
        }
        if self.guard.whites.insert(path.to_string()) {
            self.markers.create_whiteout(path)?;
        }
        Ok(())
    }

    /// 撤销 whiteout（重建/写回）：initializing 期仅动缓冲；ready 态镜像
    /// 无条目时零 I/O（无用功短路）。
    fn remove_whiteout(&mut self, path: &str) -> Result<()> {
        validate_relative_path(path)?;
        DIAG_W_DEL.fetch_add(1, Ordering::Relaxed);
        if self.guard.initializing {
            self.guard.whites.remove(path);
            return Ok(());
        }
        if self.guard.whites.remove(path) {
            self.markers.remove_whiteout(path)?;
        }
        Ok(())
    }

    /// upper 目录级物理变更（整树搬迁/删除）：负存在缓存整表失效（调用方
    /// 已持镜像锁）。单文件变更用 [`MetaCtx::touch_upper_path`]。
    fn touch_upper(&mut self) {
        self.upper_neg.lock().clear();
    }

    /// upper 单文件变更：精确失效该视图路径及其祖先目录键，其余负条目
    /// 保留（删除不产生新的正存在，同样只需 pop）。
    fn touch_upper_path(&mut self, rel: &str) {
        upper_neg_pop_path(&mut self.upper_neg.lock(), rel);
    }
}

impl Overlay {
    /// 新建并注册（写 `worktrees` 行，状态 initializing）；同 id 已注册则报错
    /// （恢复既有注册用 [`Overlay::reopen`]）。注册成功后清除同路径可能残留的
    /// 旧标记树（v4 起标记在 `meta/`；同 id 重建必须从零开始，防旧墓碑复活）。
    pub fn new(
        config: OverlayConfig,
        lower_files: Option<FileHashMap>,
        store: Arc<SqliteOverlayStore>,
    ) -> Result<Self> {
        store.register(&config)?;
        let markers = MarkerStore::new(config.upper_root.clone());
        markers.clear()?;
        Ok(Self {
            lower: lower_files.map(LowerIndex::build),
            store,
            markers,
            meta: Mutex::new(MetaState {
                initializing: true,
                ..MetaState::default()
            }),
            upper_neg: Mutex::new(new_upper_neg_cache()),
            config,
            io: OverlayIoStats::default(),
        })
    }

    /// 重新挂到已注册的 worktree（崩溃恢复/重开视图）；未注册报 [`Error::NotFound`]。
    /// 标记树一次性装载进内存镜像（whiteout/opaque/redirect），之后读路径零
    /// 标记 I/O、写路径同步镜像。initializing / ready 的写路径一致——标记
    /// 即时持久（M12 起崩溃不再丢墓碑）。
    pub fn reopen(
        config: OverlayConfig,
        lower_files: Option<FileHashMap>,
        store: Arc<SqliteOverlayStore>,
    ) -> Result<Self> {
        let state = store
            .state(config.worktree_id)?
            .ok_or_else(|| Error::NotFound(format!("worktree {} not registered", config.worktree_id)))?;
        let initializing = state.hides_entries();
        let markers = MarkerStore::new(config.upper_root.clone());
        let loaded = markers.load()?;
        Ok(Self {
            lower: lower_files.map(LowerIndex::build),
            store,
            markers,
            meta: Mutex::new(MetaState {
                initializing,
                whites: loaded.whites,
                redirects: loaded.redirects,
            }),
            upper_neg: Mutex::new(new_upper_neg_cache()),
            config,
            io: OverlayIoStats::default(),
        })
    }

    pub fn config(&self) -> &OverlayConfig {
        &self.config
    }

    pub fn store(&self) -> &Arc<SqliteOverlayStore> {
        &self.store
    }

    /// lower 模板清单快照；`None` = 无模板（全量 copy 模式）。
    pub fn lower(&self) -> Option<&FileHashMap> {
        self.lower.as_ref().map(|idx| &idx.files)
    }

    pub fn worktree_id(&self) -> WorktreeId {
        self.config.worktree_id
    }

    /// I/O 插桩计数（upper 物化 / fsync；测试与诊断用，非稳定性承诺）。
    pub fn io_stats(&self) -> &OverlayIoStats {
        &self.io
    }

    // ---- 状态机 ----

    /// initializing 标志（内存缓存；per-file 调用不再查询 `worktrees.status`）。
    pub fn is_initializing(&self) -> Result<bool> {
        Ok(self.meta.lock().initializing)
    }

    /// `initializing → ready`：M12 起无批量缓冲可 flush——标记树即时持久，
    /// 本方法只做一次状态切换事务（崩溃安全：切换前崩溃保持 initializing，
    /// upper 文件与标记都完整，spec §6.3.6）。幂等：已 ready 的重开/重复调用
    /// 仅重写同一状态，不触碰任何标记。
    pub fn mark_ready(&self) -> Result<()> {
        let mut guard = self.meta.lock();
        if guard.initializing {
            // 缓冲的删除标记一次性同步为 meta/markers.log 快照（只写存
            // 活集合，空集 = 零写入）；先同步后切状态——提交窗口内崩溃
            // 重开仍为 initializing，缓冲续写并在下次 mark_ready 收敛。
            let created = self.markers.sync(&guard.whites)?;
            tracing::info!(
                target: "ov_mark_ready",
                worktree = %self.config.worktree_id,
                buffered_adds = DIAG_W_ADD.swap(0, Ordering::Relaxed),
                buffered_removes = DIAG_W_DEL.swap(0, Ordering::Relaxed),
                materialized = created,
                surviving = guard.whites.len(),
                "initializing marker buffer flushed"
            );
            self.store
                .set_state(self.config.worktree_id, crate::WorktreeState::Ready)?;
            guard.initializing = false;
            Ok(())
        } else {
            self.store
                .set_state(self.config.worktree_id, crate::WorktreeState::Ready)?;
            guard.initializing = false;
            Ok(())
        }
    }

    /// 初始化失败标记：标记树保留（已即时持久；worktree 目录随后由
    /// unregister/gc 整体回收），状态落库为 failed——不允许 worker 在半
    /// 初始化的 worktree 上启动（spec §6.3.6）。
    pub fn mark_failed(&self) -> Result<()> {
        let mut guard = self.meta.lock();
        self.store
            .set_state(self.config.worktree_id, crate::WorktreeState::Failed)?;
        guard.initializing = false;
        Ok(())
    }

    /// 元数据操作上下文：持锁镜像 + 标记树句柄（initializing / ready 一致）。
    fn meta_ctx(&self) -> MetaCtx<'_> {
        MetaCtx {
            guard: self.meta.lock(),
            markers: &self.markers,
            upper_neg: &self.upper_neg,
        }
    }

    /// upper 物理变更（VFS 侧入口）：负存在缓存整体失效。create_inner /
    /// open_fresh_upper 等不经 wtfs-core 写路径的 upper 变更点调用；持锁
    /// 镜像的 core 内部路径用 [`MetaCtx::touch_upper`] /
    /// [`MetaCtx::touch_upper_path`]（勿与本方法在持 meta 锁时混用，次序见
    /// [`Overlay::upper_neg`] 文档）。
    pub fn note_upper_mutation(&self) {
        self.upper_neg.lock().clear();
    }

    /// upper 单文件变更的锁外精确失效（[`MetaCtx::touch_upper_path`] 的无
    /// 镜像锁形态；write_from 的 staging 段在获取 meta 锁前调用）。只 pop
    /// 不 put，与持锁路径并发时缓存只会朝"更空"漂移，无陈旧正存在风险。
    fn touch_upper_path_unlocked(&self, rel: &str) {
        upper_neg_pop_path(&mut self.upper_neg.lock(), rel);
    }

    /// resolve 的 upper 探测（M14）：负存在缓存命中即跳过 NT 探测。
    /// 仅限非根、非 temp 名的 rel（调用方保证）；正结果不缓存。
    ///
    /// 并发安全采用"先登记后探测再回收"的乐观序：探测前先写入登记，
    /// 探得存在时撤销——探测-登记窗口内并发 touch（整体清空）只会丢掉
    /// 本次登记（下次重新真探测），不会留下"已存在却缓存为不存在"的
    /// 陈旧条目（缓存在并发下只会朝"更空"漂移）。
    ///
    /// 已知边界（P2-4，不改并发设计）：从本线程乐观登记到探测返回之间
    /// （一次 `symlink_metadata` 的 µs 级窗口），其他线程对同一 rel 的
    /// resolve 可能读到该登记而得到一次假负——受支持的用法（每 worktree
    /// 单写者的 git 流）不可达；且登记随本线程探测结果立即修正（正结果
    /// 回收、整体清空兜底），无持久陈旧。
    fn probe_upper(&self, rel: &str, upper_path: &std::path::Path) -> Option<std::fs::Metadata> {
        {
            let mut neg = self.upper_neg.lock();
            if neg.contains(rel) {
                return None;
            }
            let _ = neg.put(rel.to_string(), ());
        }
        let span = Span::start();
        let md = std::fs::symlink_metadata(upper_path);
        span.done_with_path(Metric::NtSymlinkMetadata, || rel.to_string());
        match md {
            Ok(md) => {
                let _ = self.upper_neg.lock().pop(rel);
                Some(md)
            }
            Err(e) => {
                // P2-3：仅"确实不存在"（ERROR_FILE_NOT_FOUND /
                // ERROR_PATH_NOT_FOUND）维持乐观登记（=负缓存）。sharing
                // violation 等其他错误可能是瞬态，若登记会把"存在"钉成
                // "不存在"，立即回收登记、下次重探。（错误本身仍按既有
                // 语义视为无 upper，与 M14 前的 `md.ok()` 一致。）
                if !matches!(e.raw_os_error(), Some(2) | Some(3)) {
                    let _ = self.upper_neg.lock().pop(rel);
                }
                None
            }
        }
    }

    // ---- 路径与映射 ----

    fn validate_rel(&self, rel: &str) -> Result<()> {
        if rel.is_empty() {
            return Err(Error::InvalidPath {
                path: String::new(),
                reason: "empty".into(),
            });
        }
        validate_relative_path(rel)
    }

    /// 解析/stat/list 接受 `""`（overlay 根）。
    fn validate_rel_or_root(&self, rel: &str) -> Result<()> {
        if rel.is_empty() {
            return Ok(());
        }
        validate_relative_path(rel)
    }

    /// lower 命名空间改写；`MovedAway` 时写入场景退回原路径（upper 物理位置）。
    /// `ctx` 由调用方持有（勿经 [`Overlay::meta_ctx`] 重复加锁）。
    fn mapped_or_same(&self, ctx: &MetaCtx<'_>, rel: &str) -> Result<String> {
        match map_to_lower_with(ctx.redirects(), rel) {
            LowerLookup::Same(s) | LowerLookup::Mapped(s) => Ok(s.into_owned()),
            LowerLookup::MovedAway => Ok(rel.to_string()),
        }
    }

    fn lookup_lower(&self, mapped: &str) -> Option<TemplateFile> {
        self.lower.as_ref().and_then(|m| m.file(mapped)).cloned()
    }

    fn has_lower_dir(&self, mapped: &str) -> bool {
        self.lower.as_ref().is_some_and(|m| m.has_dir(mapped))
    }

    fn lower_has_file_or_dir(&self, mapped: &str) -> bool {
        self.lower.as_ref().is_some_and(|m| m.has_file_or_dir(mapped))
    }

    /// lower（模板树）物理路径。
    pub fn lower_abs(&self, mapped: &str) -> Option<PathBuf> {
        self.config
            .lower_root
            .as_ref()
            .map(|root| if mapped.is_empty() { root.clone() } else { root.join(mapped) })
    }

    /// upper 物理路径。
    pub fn upper_abs(&self, rel: &str) -> PathBuf {
        if rel.is_empty() {
            self.config.upper_root.clone()
        } else {
            self.config.upper_root.join(rel)
        }
    }

    // ---- 解析与枚举 ----

    /// 解析顺序：upper > whiteout/opaque > lower（spec §6.5）。`ctx` 由调用方
    /// 持有，同一逻辑操作的元数据视图一致（initializing/ready 均为内存镜像，
    /// 零 DB 读、零标记 I/O）。
    fn resolve_with(&self, ctx: &MetaCtx<'_>, rel: &str) -> Result<Resolution> {
        let span = Span::start();
        let out = self.resolve_with_md(ctx, rel).map(|(r, _)| r);
        span.done_with_path(Metric::OvResolve, || rel.to_string());
        out
    }

    /// 解析 + upper 侧已取得的元数据（M13/B130100）：调用方（stat/list_stat）
    /// 复用这次 `symlink_metadata`，消除 upper 臂的第二次 metadata 调用。
    /// upper 目录判断从同一份元数据推导——M0 无 symlink，与 `Path::is_dir`
    /// 等价，原先的第二次 NTFS 探测（`is_dir`）整体消失。
    fn resolve_with_md(
        &self,
        ctx: &MetaCtx<'_>,
        rel: &str,
    ) -> Result<(Resolution, Option<std::fs::Metadata>)> {
        self.validate_rel_or_root(rel)?;
        if !rel.is_empty() && is_temp_name(basename(rel)) {
            return Ok((Resolution::NotFound, None));
        }
        let upper_path = self.upper_abs(rel);
        // M14：upper 探测走负存在缓存（命中"已探得不存在"时零 NT 调用）；
        // 根路径维持原样（探测结果透传给 stat 的目录 mtime，无缓存意义）。
        let upper_md = if rel.is_empty() {
            let span = Span::start();
            let md = std::fs::symlink_metadata(&upper_path);
            span.done_with_path(Metric::NtSymlinkMetadata, || rel.to_string());
            md.ok()
        } else {
            self.probe_upper(rel, &upper_path)
        };
        if let Some(md) = &upper_md {
            if !md.is_dir() {
                return Ok((Resolution::Upper { path: upper_path }, Some(md.clone())));
            }
        }
        let upper_is_dir = upper_md.as_ref().is_some_and(|md| md.is_dir());
        if rel.is_empty() {
            return Ok((
                Resolution::Directory {
                    has_lower: self.lower.is_some(),
                    has_upper: true,
                },
                upper_md,
            ));
        }
        let mapped = match map_to_lower_with(ctx.redirects(), rel) {
            LowerLookup::Same(s) | LowerLookup::Mapped(s) => s,
            // 目录改名（迁移来的 redirect）前已搬走的旧路径：不可见。
            LowerLookup::MovedAway => return Ok((Resolution::NotFound, None)),
        };
        let blocked = whiteout_blocks(&mapped, &ctx.guard.whites);
        let lower_file = self.lookup_lower(&mapped);
        let has_lower_dir = !blocked && lower_file.is_none() && self.has_lower_dir(&mapped);
        if blocked {
            // upper 文件已查无；upper 目录可能已重建（opaque 语义：只显示
            // upper 内容，lower 子树继续隐藏）。
            if upper_is_dir {
                return Ok((
                    Resolution::Directory {
                        has_lower: false,
                        has_upper: true,
                    },
                    upper_md,
                ));
            }
            return Ok((Resolution::Whiteout, None));
        }
        if let Some(file) = lower_file {
            let path = self
                .lower_abs(&mapped)
                .ok_or_else(|| Error::Overlay("lower_root missing for template file".into()))?;
            return Ok((Resolution::Lower { file, path }, None));
        }
        if has_lower_dir || upper_is_dir {
            return Ok((
                Resolution::Directory {
                    has_lower: has_lower_dir,
                    has_upper: upper_is_dir,
                },
                upper_md,
            ));
        }
        Ok((Resolution::NotFound, None))
    }

    /// 解析顺序：upper > whiteout > lower（spec §6.5）。
    pub fn resolve(&self, rel: &str) -> Result<Resolution> {
        let ctx = self.meta_ctx();
        self.resolve_with(&ctx, rel)
    }

    /// 目录合并枚举；`initializing` 状态返回空（让 Git 通过"目录必须为空"检查），
    /// 只读内存标志 + 内存 lower 索引 + 真实 upper 目录，零 DB、零标记 I/O。
    /// lower 子项逐名应用 redirect 映射与 whiteout/opaque 标记（对应标记目录
    /// 的子项过滤），不做全树扫描。
    pub fn list(&self, dir_rel: &str) -> Result<Vec<OverlayDirEntry>> {
        let span = Span::start();
        let out = self.list_inner(dir_rel);
        span.done_with_path(Metric::OvList, || dir_rel.to_string());
        out
    }

    fn list_inner(&self, dir_rel: &str) -> Result<Vec<OverlayDirEntry>> {
        self.validate_rel_or_root(dir_rel)?;
        if self.is_initializing()? {
            return Ok(Vec::new());
        }
        let ctx = self.meta_ctx();
        let mut names: BTreeMap<String, EntryKind> = BTreeMap::new();

        // lower 侧：内存索引按目录取直接子项，逐名应用 redirect + 删除标记。
        match map_to_lower_with(ctx.redirects(), dir_rel) {
            LowerLookup::MovedAway => {}
            LowerLookup::Same(m) | LowerLookup::Mapped(m) => {
                if !whiteout_blocks(&m, &ctx.guard.whites) {
                    if let Some(entries) = self.lower.as_ref().and_then(|idx| idx.children_of(&m)) {
                        for (name, kind) in entries {
                            // 按子项的"视图路径"应用 redirect 映射（目录改名后
                            // 旧路径整棵 MovedAway，不得出现在父目录枚举里；
                            // 目标路径改写到 lower 命名空间），再查删除标记。
                            let view_child = join_rel(dir_rel, name);
                            match map_to_lower_with(ctx.redirects(), &view_child) {
                                LowerLookup::MovedAway => continue,
                                LowerLookup::Same(n) | LowerLookup::Mapped(n) => {
                                    if whiteout_blocks(&n, &ctx.guard.whites) {
                                        continue;
                                    }
                                    names.insert(name.clone(), *kind);
                                }
                            }
                        }
                    }
                }
            }
        }

        // upper 侧：真实目录，覆盖/补充 lower；临时文件不可见。
        let upper_dir = self.upper_abs(dir_rel);
        let read_dir = {
            let span = Span::start();
            let rd = std::fs::read_dir(&upper_dir);
            span.done_with_path(Metric::NtReadDir, || dir_rel.to_string());
            rd
        };
        match read_dir {
            Ok(read_dir) => {
                for entry in read_dir.flatten() {
                    let os_name = entry.file_name();
                    let Some(name) = os_name.to_str() else {
                        tracing::warn!(name = ?os_name, "skip non-UTF-8 upper name");
                        continue;
                    };
                    if is_temp_name(name) {
                        // 写入临时文件对视图不可见。
                        continue;
                    }
                    let kind = if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        EntryKind::Directory
                    } else {
                        EntryKind::File
                    };
                    names.insert(name.to_string(), kind);
                }
            }
            Err(_) => {}
        }

        Ok(names
            .into_iter()
            .map(|(name, kind)| OverlayDirEntry {
                rel: join_rel(dir_rel, &name),
                name,
                kind,
            })
            .collect())
    }

    /// 目录合并枚举 + 逐项 stat（M13/B130100 读路径）：父目录解析一次，
    /// 子项 stat 由模板清单/枚举元数据直接推导——不逐子项 [`Overlay::stat`]
    /// 全量重解析（此前每子项 2 次 NTFS 探测 × 每目录全部子项，status 的
    /// 头号开销）。子项语义与逐项 stat 完全一致：whiteout 只隐藏 lower
    /// （upper 子项照常可见）、lower 文件固定 stat、upper 文件/目录真实
    /// mtime、ino = 视图路径稳定哈希；initializing 返回空。
    /// 返回按名字排序的 (name, stat)（挂载根场景不经此路径）。
    pub fn list_stat(&self, dir_rel: &str) -> Result<Vec<(String, Stat)>> {
        let span = Span::start();
        let out = self.list_stat_inner(dir_rel);
        span.done_with_path(Metric::OvListStat, || dir_rel.to_string());
        out
    }

    fn list_stat_inner(&self, dir_rel: &str) -> Result<Vec<(String, Stat)>> {
        self.validate_rel_or_root(dir_rel)?;
        if self.is_initializing()? {
            return Ok(Vec::new());
        }
        let ctx = self.meta_ctx();
        let vs = u64::from(self.config.volume_serial);
        let epoch = self.config.fixed_stat_epoch_ns;
        // BTreeMap 保持与 list 相同的名字序；upper 覆盖 lower。
        let mut stats: BTreeMap<String, Stat> = BTreeMap::new();

        // lower 侧：内存索引按目录取直接子项，逐名应用 redirect + 删除标记
        // （过滤逻辑与 [`Overlay::list`] 完全一致）；模板命中 → 固定 lower
        // stat，lower 目录 → 固定 epoch 目录 stat。
        match map_to_lower_with(ctx.redirects(), dir_rel) {
            LowerLookup::MovedAway => {}
            LowerLookup::Same(m) | LowerLookup::Mapped(m) => {
                if !whiteout_blocks(&m, &ctx.guard.whites) {
                    if let Some(entries) = self.lower.as_ref().and_then(|idx| idx.children_of(&m)) {
                        for (name, kind) in entries {
                            let view_child = join_rel(dir_rel, name);
                            match map_to_lower_with(ctx.redirects(), &view_child) {
                                LowerLookup::MovedAway => continue,
                                LowerLookup::Same(n) | LowerLookup::Mapped(n) => {
                                    if whiteout_blocks(&n, &ctx.guard.whites) {
                                        continue;
                                    }
                                    let template = self.lower.as_ref().and_then(|idx| idx.file(&n));
                                    let st = match kind {
                                        EntryKind::File => {
                                            let Some(t) = template else {
                                                // children_of 由模板文件行构建，
                                                // File 必有模板；防御分支与逐项
                                                // stat 的 NotFound（跳过）一致。
                                                continue;
                                            };
                                            Stat {
                                                dev: vs,
                                                ino: file_id_for(&view_child),
                                                mode: t.mode,
                                                size: t.size,
                                                mtime_ns: epoch,
                                                ctime_ns: epoch,
                                            }
                                        }
                                        // lower 目录：模板目录无文件行，固定
                                        // epoch（与逐项 stat 的 Directory 分支
                                        // 一致）。
                                        EntryKind::Directory => Stat {
                                            dev: vs,
                                            ino: file_id_for(&view_child),
                                            mode: 0o040755,
                                            size: 0,
                                            mtime_ns: epoch,
                                            ctime_ns: epoch,
                                        },
                                    };
                                    stats.insert(name.clone(), st);
                                }
                            }
                        }
                    }
                }
            }
        }

        // upper 侧：一次真实 readdir（file_type 来自枚举，零额外探测），
        // 仅对 upper 条目补一次 DirEntry::metadata；临时文件不可见。
        // upper 目录不存在（lower-only 目录，干净检出的常态）与打开失败
        // 都只跳过 upper 侧——与 [`Overlay::list`] 一致，不得整个失败。
        let upper_dir = self.upper_abs(dir_rel);
        let Ok(read_dir) = ({
            let span = Span::start();
            let rd = std::fs::read_dir(&upper_dir);
            span.done_with_path(Metric::NtReadDir, || dir_rel.to_string());
            rd
        }) else {
            return Ok(stats.into_iter().collect());
        };
        for entry in read_dir {
            // 与 list 一致：单条目枚举失败跳过（不拖垮整个 readdir）。
            let Ok(entry) = entry else { continue };
            let os_name = entry.file_name();
            let Some(name) = os_name.to_str() else {
                tracing::warn!(name = ?os_name, "skip non-UTF-8 upper name");
                continue;
            };
            if is_temp_name(name) {
                continue;
            }
            let view_child = join_rel(dir_rel, name);
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            // 条目元数据失败：NotFound = 条目在 readdir 与 metadata 之间被
            // 并发删除，跳过该条目（与 [`Overlay::list`] 的单条目容错语义
            // 对齐）；其余错误照旧传播（与旧逐项 stat 的 fs::metadata 一致）。
            let md = {
                let span = Span::start();
                let md = entry.metadata();
                span.done_with_path(Metric::NtDirEntryMeta, || view_child.clone());
                match md {
                    Ok(md) => md,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(Error::Io(e)),
                }
            };
            let st = if is_dir {
                let mtime = metadata_mtime_ns(&md);
                Stat {
                    dev: vs,
                    ino: file_id_for(&view_child),
                    mode: 0o040755,
                    size: 0,
                    mtime_ns: mtime,
                    ctime_ns: mtime,
                }
            } else {
                // 与逐项 stat 的 upper 臂一致：保留模板可执行位。
                let mapped = self.mapped_or_same(&ctx, &view_child)?;
                let exec = self
                    .lower
                    .as_ref()
                    .and_then(|idx| idx.file(&mapped))
                    .is_some_and(|t| t.mode & 0o111 != 0);
                let mtime = metadata_mtime_ns(&md);
                Stat {
                    dev: vs,
                    ino: file_id_for(&view_child),
                    mode: if exec { 0o100755 } else { 0o100644 },
                    size: md.len(),
                    mtime_ns: mtime,
                    ctime_ns: mtime,
                }
            };
            stats.insert(name.to_string(), st);
        }
        Ok(stats.into_iter().collect())
    }

    // ---- 读 ----

    /// 上层来源的物理路径（VFS 流式读用）；whiteout/not-found → None。
    pub fn source_path(&self, rel: &str) -> Result<Option<PathBuf>> {
        match self.resolve(rel)? {
            Resolution::Upper { path } | Resolution::Lower { path, .. } => Ok(Some(path)),
            _ => Ok(None),
        }
    }

    pub fn read(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        match self.resolve(rel)? {
            Resolution::Upper { path } | Resolution::Lower { path, .. } => Ok(Some(std::fs::read(path)?)),
            Resolution::Directory { .. } => Err(Error::Overlay(format!("{rel:?} is a directory"))),
            _ => Ok(None),
        }
    }

    // ---- 写 ----

    /// 全量内容写入（M0 写路径：git checkout 逐文件写）。
    pub fn write(&self, rel: &str, data: &[u8]) -> Result<(DedupeState, u64)> {
        self.write_from(rel, &mut std::io::Cursor::new(data))
    }

    /// 流式写入：边写临时文件边哈希，与模板一致则丢弃（回落 lower），
    /// 否则原子改名落 upper。返回 (决策, 实际字节数)。
    /// 删除标记即时持久（M12：镜像 + 标记文件，零事务），两阶段一致。
    pub fn write_from(&self, rel: &str, reader: &mut impl Read) -> Result<(DedupeState, u64)> {
        self.validate_rel(rel)?;
        if is_temp_name(basename(rel)) {
            return Err(Error::Overlay(format!(
                "path {rel:?} uses reserved temp prefix {TEMP_PREFIX:?}"
            )));
        }
        let final_path = self.upper_abs(rel);
        let parent = final_path
            .parent()
            .ok_or_else(|| Error::Overlay(format!("bad upper path for {rel:?}")))?;
        std::fs::create_dir_all(parent)?;
        // P2-2：create_dir_all 之后的所有出口（含 staged/rename 的错误提前
        // return）都已物理建过 upper 祖先目录——此处精确失效该路径及其祖先
        // 一次覆盖全部出口（成功出口稍后的失效双清无害）。此时镜像锁尚未
        // 持有，用锁外入口；不清空整表，保留无关负条目。
        self.touch_upper_path_unlocked(rel);
        let tmp = parent.join(format!(
            "{TEMP_PREFIX}-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));

        let staged = (|| -> std::io::Result<(FileHash, u64)> {
            let mut file = std::fs::File::create(&tmp)?;
            let mut hasher = blake3::Hasher::new();
            let mut buf = vec![0u8; 64 * 1024];
            let mut size = 0u64;
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                file.write_all(&buf[..n])?;
                size += n as u64;
            }
            file.sync_all()?;
            self.io.record_fsync();
            Ok((FileHash(*hasher.finalize().as_bytes()), size))
        })();
        let (hash, size) = match staged {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e.into());
            }
        };

        let mut ctx = self.meta_ctx();
        let mapped = self.mapped_or_same(&ctx, rel)?;
        let template_entry = self.lookup_lower(&mapped);
        if self.config.dedupe_enabled {
            if let Some(t) = &template_entry {
                if t.hash == hash {
                    if !ancestor_whiteout_blocks(&mapped, &ctx.guard.whites) {
                        // 与模板一致且 lower 视图可见（路径自身的 whiteout 会被
                        // remove_whiteout 撤销）：丢弃副本回落 lower，copy-up
                        // 后改回模板内容同样回收。崩溃安全顺序：先撤销
                        // whiteout 再删 upper——任意中间崩溃态下文件都可见且
                        // 内容正确（upper 幸存时内容与模板一致，Upper 优先级
                        // 照常显示）。
                        let _ = std::fs::remove_file(&tmp);
                        ctx.remove_whiteout(&mapped)?;
                        if final_path.symlink_metadata().is_ok() {
                            std::fs::remove_file(&final_path)?;
                            ctx.touch_upper_path(rel);
                        }
                        return Ok((DedupeState::Lower, size));
                    }
                    // 祖先目录被 whiteout：回落会让刚写入的文件不可见——
                    // 保留内容继续走 Upper 路径（仅错过一次 dedupe 机会）。
                }
            }
        }
        // 落 upper（模板缺失 → 全量 copy 兜底，一样正确）；mtime = 真实文件
        // mtime（rename 保留写入时刻），无需发放/落库。
        rename_tmp_into_place(&tmp, &final_path)?;
        ctx.touch_upper_path(rel);
        self.io.record_upper_write();
        let state = if template_entry.is_some() {
            DedupeState::Upper
        } else {
            DedupeState::New
        };
        ctx.remove_whiteout(&mapped)?;
        Ok((state, size))
    }

    /// M9/B090100：暂存写终裁（git checkout 流的 cleanup/flush 路径）。
    ///
    /// VFS 暂存期已流式算好 blake3（`hash`）与字节数（`size`）；本方法直接
    /// 据此终裁，不再把内容重写进临时副本：
    ///
    /// * `hash` 与模板一致且无祖先目录 whiteout → 丢弃内容、记
    ///   [`DedupeState::Lower`]、删除溢写文件：**零 upper 文件、零临时副本**
    ///   （copy-up 后改回模板内容的回收语义与 `write_from` 一致，既有 upper
    ///   一并删除）。
    /// * 否则物化 upper：[`StagedContent::Spill`] 在 upper 目录内同卷改名到
    ///   最终 upper 路径，[`StagedContent::Memory`] 写 upper 内 TEMP_PREFIX
    ///   隐藏临时文件后原子改名（P2-1：两条路径的最终 upper 路径都零半截
    ///   文件），随后**恰好一次 fsync**（数据先于可见性落盘，崩溃不留半截
    ///   可见文件）。记 `Upper`/`New` 决策、撤销 whiteout（M12：镜像 + 标记
    ///   文件即时持久，零事务）；mtime = 真实文件 mtime。
    ///
    /// 溢写的 `sync_all` 在获取元数据锁之前完成（大文件 fsync 可达毫秒级，
    /// 不阻塞同 worktree 的其他元数据操作，与 `write_from` 的"先落盘后裁决"
    /// 形状一致——随后 dedupe 回落时该次 fsync 仍计入 [`OverlayIoStats`]）。
    /// Windows 的 FlushFileBuffers 要求写访问句柄，只读打开必报
    /// ERROR_ACCESS_DENIED，因此以读+写重开。dedupe 回落的崩溃安全顺序：
    /// 先撤销 whiteout 再删 upper/spill，任意中间崩溃态下文件都可见且内容
    /// 正确。Spill 的句柄必须已由调用方关闭。返回 (决策, 字节数)；失败时
    /// 溢写文件保留（调用方 best-effort 清理），upper 既有内容不受影响。
    pub fn finish_staged(
        &self,
        rel: &str,
        hash: FileHash,
        size: u64,
        content: StagedContent<'_>,
    ) -> Result<(DedupeState, u64)> {
        self.validate_rel(rel)?;
        if is_temp_name(basename(rel)) {
            return Err(Error::Overlay(format!(
                "path {rel:?} uses reserved temp prefix {TEMP_PREFIX:?}"
            )));
        }
        let final_path = self.upper_abs(rel);
        // 锁前预 fsync：数据先于可见性落盘的前提，且缩小元数据锁临界区。
        if let StagedContent::Spill(spill) = &content {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(spill)?;
            f.sync_all()?;
            drop(f);
            self.io.record_fsync();
        }
        let mut ctx = self.meta_ctx();
        let mapped = self.mapped_or_same(&ctx, rel)?;
        let template_entry = self.lookup_lower(&mapped);
        if self.config.dedupe_enabled && template_entry.as_ref().is_some_and(|t| t.hash == hash) {
            if !ancestor_whiteout_blocks(&mapped, &ctx.guard.whites) {
                // 与模板一致且 lower 视图可见（路径自身的 whiteout 会被
                // remove_whiteout 撤销）：丢弃暂存内容回落 lower；先撤销
                // whiteout 再删 upper/spill（崩溃安全，见方法文档）。
                ctx.remove_whiteout(&mapped)?;
                if let StagedContent::Spill(spill) = &content {
                    std::fs::remove_file(spill)?;
                }
                if final_path.symlink_metadata().is_ok() {
                    std::fs::remove_file(&final_path)?;
                    ctx.touch_upper_path(rel);
                }
                return Ok((DedupeState::Lower, size));
            }
            // 祖先目录被 whiteout：回落会让刚写入的文件不可见——保留内容
            // 继续走 Upper 路径（仅错过一次 dedupe 机会）。
        }
        let parent = final_path
            .parent()
            .ok_or_else(|| Error::Overlay(format!("bad upper path for {rel:?}")))?;
        std::fs::create_dir_all(parent)?;
        // P2-2：同 write_from——此后任何错误出口（Memory 臂 rename 失败等）
        // 祖先目录已存在，精确失效覆盖全部出口。
        ctx.touch_upper_path(rel);
        match content {
            StagedContent::Spill(spill) => {
                // 同卷 rename（fsync 已在锁前完成）。
                std::fs::rename(&spill, &final_path)?;
                ctx.touch_upper_path(rel);
            }
            StagedContent::Memory(data) => {
                debug_assert_eq!(data.len() as u64, size, "memory staged size mismatch");
                // P2-1：内存物化同样经 TEMP_PREFIX 隐藏临时文件 → fsync →
                // 原子 rename——最终 upper 路径零半截文件（与 write_from 同
                // 语义，代价同为恰好一次 fsync，只多一次 rename）；任何中途
                // 失败只残留对视图隐藏的临时文件（gc 回收）。
                let tmp = parent.join(format!(
                    "{TEMP_PREFIX}-{}-{}",
                    std::process::id(),
                    TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
                ));
                let staged_io = (|| -> std::io::Result<()> {
                    let mut file = std::fs::File::create(&tmp)?;
                    file.write_all(data)?;
                    file.sync_all()?;
                    Ok(())
                })();
                if let Err(e) = staged_io {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(e.into());
                }
                self.io.record_fsync();
                rename_tmp_into_place(&tmp, &final_path)?;
                ctx.touch_upper_path(rel);
            }
        }
        self.io.record_upper_write();
        let state = if template_entry.is_some() {
            DedupeState::Upper
        } else {
            DedupeState::New
        };
        ctx.remove_whiteout(&mapped)?;
        Ok((state, size))
    }

    /// B100100：文件 `create` 回调返回后路径必须立即可解析——WinFSP 在
    /// create 之后会对该路径做按名查询，查不到则整个 create 被判不存在，
    /// 零字节文件（写 0 字节、无 staged 终裁）"刚写入即消失"，git 报
    /// "unable to stat just-written file"。
    ///
    /// * whiteout（git force 检出的前置 unlink）：撤销之。模板命中且
    ///   size == 0（空 blob）时经 [`Overlay::finish_staged`] 零拷贝终裁——
    ///   回落 lower，零 upper 物化、零 fsync（干净检出的 0-upper/0-fsync
    ///   性质不受影响）；模板命中且非空仅撤销（真实内容随后续写入的
    ///   staged 终裁落地），不物化空 upper。
    /// * NotFound（无模板覆盖，含全量 copy 兜底）：物化空 upper 占位文件
    ///   （plain create，无 fsync；持久性由后续写入的 staged 终裁或
    ///   cleanup 的零写入终裁保证）。
    /// * 其余（Upper/Lower/Directory）：已可解析，no-op。
    pub fn prepare_created_file(&self, rel: &str) -> Result<()> {
        self.validate_rel(rel)?;
        let mut ctx = self.meta_ctx();
        match self.resolve_with(&ctx, rel)? {
            Resolution::Whiteout => {
                let mapped = self.mapped_or_same(&ctx, rel)?;
                if self.lookup_lower(&mapped).is_some_and(|t| t.size == 0) {
                    drop(ctx);
                    self.finish_staged(
                        rel,
                        crate::dedupe::hash_bytes(&[]),
                        0,
                        StagedContent::Memory(&[]),
                    )?;
                } else {
                    ctx.remove_whiteout(&mapped)?;
                }
                Ok(())
            }
            Resolution::NotFound => {
                let path = self.upper_abs(rel);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                // P2-2：create_dir_all 可能已建祖先，先精确失效再建文件。
                ctx.touch_upper_path(rel);
                std::fs::File::create(&path)?;
                ctx.touch_upper_path(rel);
                self.io.record_upper_write();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// lower 源 → upper 同目录临时文件的拷贝（`sync_all` 落盘，尚未可见）；
    /// 失败清理临时文件。调用方随后经 [`rename_tmp_into_place`] 原子替换
    /// （copy_up / rename 的 lower 源共用）。
    fn stage_copy_to_temp(&self, src: &Path, parent: &Path) -> Result<PathBuf> {
        let tmp = parent.join(copy_temp_name());
        let staged = (|| -> std::io::Result<()> {
            let mut src_file = std::fs::File::open(src)?;
            let mut dst = std::fs::File::create(&tmp)?;
            std::io::copy(&mut src_file, &mut dst)?;
            dst.sync_all()?;
            Ok(())
        })();
        if let Err(e) = staged {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        self.io.record_fsync();
        Ok(tmp)
    }

    /// copy-up：lower 内容复制到 upper 以便就地修改；已在 upper 则返回其路径。
    /// 拷贝经同目录 `.wtfs-tmp-c-*` 临时文件 + `sync_all` + 原子 rename——
    /// 中途失败只残留对视图隐藏的临时文件（gc 回收），绝不在 upper 留下半截
    /// 可见文件。刚复制的副本与模板内容一致，mtime 归一到 per-worktree epoch
    /// （best-effort）——stat 在 copy-up 前后保持 lower 固定值，git index
    /// 对齐不被 copy-up 打破；真实修改会自然刷新真实 mtime。
    pub fn copy_up(&self, rel: &str) -> Result<Option<PathBuf>> {
        self.validate_rel(rel)?;
        let final_path = self.upper_abs(rel);
        let mut ctx = self.meta_ctx();
        match self.resolve_with(&ctx, rel)? {
            Resolution::Lower { path, .. } => {
                let parent = final_path
                    .parent()
                    .ok_or_else(|| Error::Overlay(format!("bad upper path for {rel:?}")))?;
                std::fs::create_dir_all(parent)?;
                // P2-2：create_dir_all 可能已建祖先，先精确失效再拷贝。
                ctx.touch_upper_path(rel);
                let tmp = self.stage_copy_to_temp(&path, parent)?;
                rename_tmp_into_place(&tmp, &final_path)?;
                ctx.touch_upper_path(rel);
                self.io.record_upper_write();
                let mapped = self.mapped_or_same(&ctx, rel)?;
                ctx.remove_whiteout(&mapped)?;
                normalize_template_identical_mtime(&final_path, self.config.fixed_stat_epoch_ns);
                Ok(Some(final_path))
            }
            Resolution::Upper { path } => Ok(Some(path)),
            _ => Ok(None),
        }
    }

    /// 删除：upper 删真实文件；lower 有内容则记 whiteout 标记（文件与目录
    /// 同一种标记——阻塞语义同构：隐藏该路径及其 lower 子树；目录若在 upper
    /// 重建则只显示 upper 内容）。M12：每个标记只付一次 O(1) 文件操作，
    /// 零 SQLite 事务。
    pub fn remove(&self, rel: &str) -> Result<bool> {
        self.validate_rel(rel)?;
        let mut ctx = self.meta_ctx();
        let upper_path = self.upper_abs(rel);
        match self.resolve_with(&ctx, rel)? {
            Resolution::Upper { .. } => {
                std::fs::remove_file(&upper_path)?;
                // 单文件删除：精确失效（删除不产生新的正存在）。
                ctx.touch_upper_path(rel);
                let mapped = self.mapped_or_same(&ctx, rel)?;
                if self.lower_has_file_or_dir(&mapped) {
                    ctx.add_whiteout(&mapped)?;
                }
                Ok(true)
            }
            Resolution::Directory { has_lower, has_upper } => {
                if has_upper {
                    std::fs::remove_dir_all(&upper_path)?;
                    // 目录级整树删除：整表失效。
                    ctx.touch_upper();
                }
                let mapped = self.mapped_or_same(&ctx, rel)?;
                if has_lower || self.lower_has_file_or_dir(&mapped) {
                    ctx.add_whiteout(&mapped)?;
                }
                // redirect 标记保留（只读迁移产物；目标路径此后由标记经映射
                // 继续隐藏，与 v3 rename map 语义一致）。
                Ok(true)
            }
            Resolution::Lower { .. } => {
                let mapped = self.mapped_or_same(&ctx, rel)?;
                ctx.add_whiteout(&mapped)?;
                Ok(true)
            }
            Resolution::Whiteout | Resolution::NotFound => Ok(false),
        }
    }

    /// 重命名：文件级 = whiteout 源 + upper 搬移/copy-up。lower 源先经同目录
    /// `.wtfs-tmp-c-*` 临时文件拷贝（`sync_all`）再原子替换目标，成功后才写
    /// 源路径 whiteout——拷贝失败时旧目标与源路径完全不动，任意中途失败绝不
    /// 在 upper 留下半截可见文件。目录级（M12/B120100）
    /// 默认返回 [`Error::CrossDevice`]（OverlayFS 未开 redirect_dir 的默认
    /// 行为，VFS 映射为 NTSTATUS `STATUS_NOT_SAME_DEVICE`；调用方按跨设备
    /// 语义退化为递归复制+删除）——仅 upper-only 目录（lower 无内容）可以
    /// 纯物理 rename，不产生任何标记。目标若是目录报错；目标是文件则覆盖
    /// （POSIX rename 语义）。
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.validate_rel(from)?;
        self.validate_rel(to)?;
        if from == to {
            return Ok(());
        }
        if from.starts_with(&format!("{to}/")) || to.starts_with(&format!("{from}/")) {
            return Err(Error::Overlay(format!(
                "rename {from:?} -> {to:?}: cannot rename into own subtree"
            )));
        }
        let mut ctx = self.meta_ctx();
        let source = self.resolve_with(&ctx, from)?;
        if matches!(source, Resolution::NotFound | Resolution::Whiteout) {
            return Err(Error::NotFound(from.to_string()));
        }
        let target = self.resolve_with(&ctx, to)?;
        match (&source, &target) {
            (_, Resolution::Directory { .. }) => {
                return Err(Error::Overlay(format!(
                    "rename target {to:?} is an existing directory"
                )));
            }
            (Resolution::Directory { .. }, Resolution::Upper { .. } | Resolution::Lower { .. }) => {
                return Err(Error::Overlay(format!(
                    "rename source {from:?} is a directory but target {to:?} is a file"
                )));
            }
            _ => {}
        }
        let mapped_from = self.mapped_or_same(&ctx, from)?;
        let mapped_to = self.mapped_or_same(&ctx, to)?;
        let is_upper_src = matches!(source, Resolution::Upper { .. });

        match source {
            Resolution::Upper { path } | Resolution::Lower { path, .. } => {
                let to_upper = self.upper_abs(to);
                let to_parent = to_upper
                    .parent()
                    .ok_or_else(|| Error::Overlay(format!("bad upper path for {to:?}")))?;
                std::fs::create_dir_all(to_parent)?;
                // P2-2：create_dir_all 可能已建祖先；先精确失效目标路径及其
                // 祖先，覆盖后续所有错误出口。
                ctx.touch_upper_path(to);
                // lower 源：先完成临时文件拷贝（fsync 落盘），成功后才原子
                // 替换目标——拷贝失败时旧目标与源路径完全不动，upper 零半截
                // 可见文件。
                let staged_tmp = if is_upper_src {
                    None
                } else {
                    Some(self.stage_copy_to_temp(&path, to_parent)?)
                };
                if to_upper.symlink_metadata().is_ok() {
                    std::fs::remove_file(&to_upper)?;
                    ctx.touch_upper_path(to);
                }
                match staged_tmp {
                    Some(tmp) => {
                        rename_tmp_into_place(&tmp, &to_upper)?;
                        // lower 经 rename 落 upper：内容与模板一致，mtime 归一
                        // 到 epoch（best-effort），index 对齐不因改名破坏。
                        normalize_template_identical_mtime(
                            &to_upper,
                            self.config.fixed_stat_epoch_ns,
                        );
                    }
                    None => {
                        std::fs::rename(&path, &to_upper)?;
                    }
                }
                ctx.touch_upper_path(to);
                if self.lower_has_file_or_dir(&mapped_from) {
                    ctx.add_whiteout(&mapped_from)?;
                }
                ctx.remove_whiteout(&mapped_to)?;
            }
            Resolution::Directory { has_lower, has_upper } => {
                // lower 有内容 → 目录级改名默认 EXDEV（不复制子树、不新增
                // redirect 标记）；redirect 标记仅由 v3→v4 迁移产生。
                if has_lower || self.lower_has_file_or_dir(&mapped_from) {
                    return Err(Error::CrossDevice(format!(
                        "directory rename {from:?} -> {to:?} spans overlay layers (EXDEV)"
                    )));
                }
                // upper-only 目录：纯物理改名（整树搬迁），零标记；整表失效
                // 负缓存（子树内任意路径都可能因此变为正存在）。
                if has_upper {
                    let to_upper = self.upper_abs(to);
                    if let Some(parent) = to_upper.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    ctx.touch_upper();
                    std::fs::rename(self.upper_abs(from), &to_upper)?;
                    ctx.touch_upper();
                }
                ctx.remove_whiteout(&mapped_to)?;
            }
            Resolution::Whiteout | Resolution::NotFound => unreachable!("checked above"),
        }
        Ok(())
    }

    // ---- stat（暴露给 VFS 的稳定值） ----

    /// 推导 stat（M11/B110100）：lower 固定（dev/ino/mtime/ctime 恒定，
    /// size/mode 来自模板，mtime = per-worktree epoch）；upper 用真实文件
    /// mtime；ino = 路径稳定哈希（根目录固定值）；目录 `0o040755`。
    /// whiteout/not-found → None。纯读：零 DB、零写副作用、零内存发放。
    pub fn stat(&self, rel: &str) -> Result<Option<Stat>> {
        let span = Span::start();
        let out = self.stat_inner(rel);
        span.done_with_path(Metric::OvStat, || rel.to_string());
        out
    }

    fn stat_inner(&self, rel: &str) -> Result<Option<Stat>> {
        self.validate_rel_or_root(rel)?;
        if !rel.is_empty() && is_temp_name(basename(rel)) {
            return Ok(None);
        }
        let vs = u64::from(self.config.volume_serial);
        let epoch = self.config.fixed_stat_epoch_ns;
        let ctx = self.meta_ctx();
        let (resolution, upper_md) = self.resolve_with_md(&ctx, rel)?;
        let out = match resolution {
            Resolution::Whiteout | Resolution::NotFound => return Ok(None),
            Resolution::Upper { path } => {
                // resolve 已 stat（M13/B130100）：直接复用，零第二次 metadata。
                let md = match upper_md {
                    Some(md) => md,
                    None => {
                        let span = Span::start();
                        let md = std::fs::metadata(&path)?;
                        span.done_with_path(Metric::NtMetadata, || rel.to_string());
                        md
                    }
                };
                let mode = if self.lower_mode_is_exec(&ctx, rel)? {
                    0o100755
                } else {
                    0o100644
                };
                let mtime = metadata_mtime_ns(&md);
                Stat {
                    dev: vs,
                    ino: file_id_for(rel),
                    mode,
                    size: md.len(),
                    mtime_ns: mtime,
                    ctime_ns: mtime,
                }
            }
            Resolution::Lower { file, .. } => Stat {
                dev: vs,
                ino: file_id_for(rel),
                mode: file.mode,
                size: file.size,
                mtime_ns: epoch,
                ctime_ns: epoch,
            },
            Resolution::Directory { has_upper, .. } => {
                let mtime = if has_upper {
                    let md = match upper_md {
                        Some(md) => md,
                        // 防御：upper 目录元数据缺失（根目录被旁路移除等罕见
                        // 场景）退回真实探测，保持既有错误语义。
                        None => {
                            let span = Span::start();
                            let md = std::fs::metadata(self.upper_abs(rel))?;
                            span.done_with_path(Metric::NtMetadata, || rel.to_string());
                            md
                        }
                    };
                    metadata_mtime_ns(&md)
                } else {
                    epoch
                };
                Stat {
                    dev: vs,
                    ino: file_id_for(rel),
                    mode: 0o040755,
                    size: 0,
                    mtime_ns: mtime,
                    ctime_ns: mtime,
                }
            }
        };
        Ok(Some(out))
    }

    /// 稳定 file id（Windows FILE_ID 与 index ino 用）：blake3(小写路径)
    /// 直接派生，路径不变则不变，跨进程/跨重开天然一致；无持久映射、无
    /// 冲突探测（62 位哈希，冲突概率对仓库规模可忽略）。空路径非法。
    pub fn file_id(&self, rel: &str) -> Result<u64> {
        validate_relative_path(rel)?;
        Ok(file_id_for(rel))
    }

    fn lower_mode_is_exec(&self, ctx: &MetaCtx<'_>, rel: &str) -> Result<bool> {
        let mapped = self.mapped_or_same(ctx, rel)?;
        Ok(self
            .lower
            .as_ref()
            .and_then(|m| m.file(&mapped))
            .map(|f| f.mode & 0o111 != 0)
            .unwrap_or(false))
    }
}

/// 路径 → 稳定 ino；根目录（`""`）用固定值（[`ROOT_FILE_ID`]）。
fn file_id_for(rel: &str) -> u64 {
    if rel.is_empty() {
        ROOT_FILE_ID
    } else {
        let span = Span::start();
        let v = derive_ino(rel) as u64;
        span.done(Metric::OvDeriveIno);
        v
    }
}

/// 文件系统真实 mtime → Unix 纳秒（早于 Unix 纪元截为 0）。
fn metadata_mtime_ns(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i64)
}

/// 把与模板内容一致的 upper 副本 mtime 归一到 per-worktree epoch
/// （best-effort：失败只影响 git 一次额外 rehash，正确性不受影响）。
fn normalize_template_identical_mtime(path: &Path, epoch_ns: i64) {
    let _ = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| {
            f.set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_nanos(epoch_ns.max(0) as u64),
            )
        });
}

/// [`Stat`] → Win32 文件属性位（VFS 回填 `get_file_info` 用）。
pub fn attributes_for(stat: &Stat) -> FileAttributes {
    if stat.mode & 0o170000 == 0o040000 {
        FileAttributes::DIRECTORY
    } else {
        FileAttributes::ARCHIVE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Db, OverlayStore, TemplateId, WorktreeId};
    use std::collections::HashMap;
    use tempfile::TempDir;

    const ONE: &[u8] = b"one\n";
    const TWO: &[u8] = b"two\n";
    const BEE: &[u8] = b"bee\n";
    const RUN: &[u8] = b"run\n";

    fn lower_fixture(dir: &std::path::Path) -> FileHashMap {
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::write(dir.join("a/1.txt"), ONE).unwrap();
        std::fs::write(dir.join("a/2.txt"), TWO).unwrap();
        std::fs::write(dir.join("b.txt"), BEE).unwrap();
        std::fs::write(dir.join("exec.sh"), RUN).unwrap();
        let mut map = HashMap::new();
        for (path, content, mode) in [
            ("a/1.txt", ONE, 0o100644),
            ("a/2.txt", TWO, 0o100644),
            ("b.txt", BEE, 0o100644),
            ("exec.sh", RUN, 0o100755),
        ] {
            map.insert(
                path.to_string(),
                TemplateFile {
                    path: path.to_string(),
                    hash: crate::dedupe::hash_bytes(content),
                    size: content.len() as u64,
                    mode,
                },
            );
        }
        map
    }

    struct Fixture {
        _dir: TempDir,
        lower_dir: PathBuf,
        upper_dir: PathBuf,
        store: Arc<SqliteOverlayStore>,
    }

    fn fixture(lower: bool) -> Fixture {
        let dir = TempDir::new().unwrap();
        let lower_dir = dir.path().join("lower");
        let upper_dir = dir.path().join("upper");
        std::fs::create_dir_all(&lower_dir).unwrap();
        std::fs::create_dir_all(&upper_dir).unwrap();
        let db = Db::open_in_memory().unwrap();
        let store = Arc::new(SqliteOverlayStore::new(db));
        if lower {
            lower_fixture(&lower_dir);
            seed_template(&store);
        }
        Fixture { _dir: dir, lower_dir, upper_dir, store }
    }

    /// `worktrees.template_id` 带 FK：种一行模板让注册合法。
    fn seed_template(store: &SqliteOverlayStore) {
        use crate::db::db_err;
        store
            .db()
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO repos(id, root, common_git_dir, created_at) VALUES (1, 'r', '', 0)",
                    rusqlite::params![],
                )
                .map_err(db_err)?;
                tx.execute(
                    "INSERT INTO templates(id, repo_id, base_commit, tree_path, index_path, state, created_at)
                     VALUES (1, 1, 'c0ffee', 't', 'i', 'ready', 0)",
                    rusqlite::params![],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .unwrap();
    }

    fn make(fx: &Fixture, dedupe: bool) -> Overlay {
        let mut cfg = OverlayConfig::new(WorktreeId(1), &fx.upper_dir);
        cfg.lower_root = Some(fx.lower_dir.clone());
        cfg.template_id = Some(TemplateId(1));
        cfg.dedupe_enabled = dedupe;
        Overlay::new(cfg, Some(lower_fixture(&fx.lower_dir)), fx.store.clone()).unwrap()
    }

    /// list/枚举类测试用：跳过 initializing（视图已就绪）。
    fn make_ready(fx: &Fixture) -> Overlay {
        let of = make(fx, true);
        of.mark_ready().unwrap();
        of
    }

    fn names(of: &Overlay, dir: &str) -> Vec<String> {
        of.list(dir)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect()
    }

    /// 该 fixture 的标记存储（标记日志在 `meta/markers.log`）。断言日志语义用。
    fn markers(fx: &Fixture) -> MarkerStore {
        MarkerStore::new(fx.upper_dir.clone())
    }

    #[test]
    fn resolution_precedence_upper_over_whiteout_over_lower() {
        let fx = fixture(true);
        let of = make(&fx, true);
        assert_eq!(of.worktree_id(), WorktreeId(1));

        // lower 命中
        match of.resolve("b.txt").unwrap() {
            Resolution::Lower { file, path } => {
                assert_eq!(file.hash, crate::dedupe::hash_bytes(BEE));
                assert!(path.ends_with("b.txt"));
            }
            other => panic!("expected Lower, got {other:?}"),
        }
        assert_eq!(of.read("b.txt").unwrap().as_deref(), Some(BEE));

        // upper 覆盖 lower
        let (state, size) = of.write("b.txt", b"changed").unwrap();
        assert_eq!(state, DedupeState::Upper);
        assert_eq!(size, 7);
        assert!(matches!(of.resolve("b.txt").unwrap(), Resolution::Upper { .. }));
        assert_eq!(of.read("b.txt").unwrap().as_deref(), Some(b"changed".as_slice()));

        // 改回模板内容 → 回收 upper，视图回落 lower
        let (state, _) = of.write("b.txt", BEE).unwrap();
        assert_eq!(state, DedupeState::Lower);
        assert!(!fx.upper_dir.join("b.txt").exists());
        assert_eq!(of.read("b.txt").unwrap().as_deref(), Some(BEE));

        // 删除 → whiteout（lower 有；initializing 期缓冲在内存）
        assert!(of.remove("b.txt").unwrap());
        assert_eq!(of.resolve("b.txt").unwrap(), Resolution::Whiteout);
        assert_eq!(of.read("b.txt").unwrap(), None);
        assert!(
            markers(&fx).load().unwrap().whites.is_empty(),
            "initializing 期标记只缓冲：视图正确且日志尚无记录"
        );
        // mark_ready：存活的删除标记一次性写成快照
        of.mark_ready().unwrap();
        assert!(
            markers(&fx).load().unwrap().whites.contains("b.txt"),
            "mark_ready 必须把存活的 whiteout 写入标记日志"
        );

        // 重写一致内容 → whiteout 撤销（追加 remove 记录），重新可见
        let (state, _) = of.write("b.txt", BEE).unwrap();
        assert_eq!(state, DedupeState::Lower);
        assert_eq!(of.read("b.txt").unwrap().as_deref(), Some(BEE));
        assert!(
            !markers(&fx).load().unwrap().whites.contains("b.txt"),
            "重建后 whiteout 必须从日志撤销"
        );

        // 新文件 → New
        let (state, _) = of.write("new.txt", b"fresh").unwrap();
        assert_eq!(state, DedupeState::New);
        assert!(matches!(of.resolve("new.txt").unwrap(), Resolution::Upper { .. }));

        // 目录与 not-found
        assert!(matches!(
            of.resolve("a").unwrap(),
            Resolution::Directory { has_lower: true, has_upper: false }
        ));
        assert_eq!(of.resolve("nope").unwrap(), Resolution::NotFound);
        assert!(matches!(
            of.resolve("").unwrap(),
            Resolution::Directory { has_lower: true, has_upper: true }
        ));
        assert!(of.read("a").is_err(), "read on directory errors");
    }

    #[test]
    fn directory_merge_and_dir_whiteout() {
        let fx = fixture(true);
        let of = make_ready(&fx);
        let mut root = names(&of, "");
        root.sort();
        assert_eq!(root, vec!["a", "b.txt", "exec.sh"]);
        assert_eq!(names(&of, "a"), vec!["1.txt", "2.txt"]);

        // upper 新文件并入
        of.write("a/3.txt", b"three").unwrap();
        assert_eq!(names(&of, "a"), vec!["1.txt", "2.txt", "3.txt"]);

        // 删 lower-only 目录 → opaque 标记隐藏整棵子树（物理标记可查）
        assert!(of.remove("a").unwrap());
        assert!(!names(&of, "").contains(&"a".to_string()));
        assert_eq!(of.resolve("a/1.txt").unwrap(), Resolution::Whiteout);
        assert!(
            markers(&fx).load().unwrap().whites.contains("a"),
            "lower 目录删除必须落删除标记（目录与文件共用一种标记）"
        );

        // upper 重建目录 → 只显示 upper 内容，lower 子树仍隐藏
        of.write("a/9.txt", b"nine").unwrap();
        assert!(matches!(
            of.resolve("a").unwrap(),
            Resolution::Directory { has_lower: false, has_upper: true }
        ));
        assert_eq!(names(&of, "a"), vec!["9.txt"]);
        assert!(names(&of, "").contains(&"a".to_string()));
    }

    #[test]
    fn write_template_identical_under_dir_whiteout_stays_visible() {
        // P1-1 回归：目录级 whiteout 下写模板一致内容，不得回落 lower
        // （祖先 whiteout 会继续隐藏子树 → "写入成功但文件不可见"）。
        let fx = fixture(true);
        let of = make(&fx, true);
        of.mark_ready().unwrap();

        assert!(of.remove("a").unwrap());
        assert_eq!(of.resolve("a").unwrap(), Resolution::Whiteout);
        // 目录 whiteout 下 copy_up 不可见即不可复制（返回 None，不产生副本）
        assert_eq!(of.copy_up("a/1.txt").unwrap(), None);

        // 与模板完全一致的重写：保留为 upper，文件可解析、可见、内容正确
        let (state, _) = of.write("a/1.txt", ONE).unwrap();
        assert_eq!(state, DedupeState::Upper);
        assert!(matches!(of.resolve("a/1.txt").unwrap(), Resolution::Upper { .. }));
        assert_eq!(of.read("a/1.txt").unwrap().as_deref(), Some(ONE));
        assert!(names(&of, "a").contains(&"1.txt".to_string()));
        assert!(matches!(
            of.resolve("a").unwrap(),
            Resolution::Directory { has_lower: false, has_upper: true }
        ));

        // 对照组：文件级 whiteout 的旧行为不变——精确路径一致重写回落 lower 且可见
        assert!(of.remove("b.txt").unwrap());
        let (state, _) = of.write("b.txt", BEE).unwrap();
        assert_eq!(state, DedupeState::Lower);
        assert_eq!(of.read("b.txt").unwrap().as_deref(), Some(BEE));
        assert!(names(&of, "").contains(&"b.txt".to_string()));
    }

    #[test]
    fn write_rejects_reserved_temp_prefix_and_hides_temp_files() {
        let fx = fixture(true);
        let of = make(&fx, true);
        assert!(of.write(".wtfs-tmp-1-1", b"x").is_err());
        std::fs::write(fx.upper_dir.join(".wtfs-tmp-9-9"), b"leftover").unwrap();
        assert!(!names(&of, "").contains(&".wtfs-tmp-9-9".to_string()));
        assert_eq!(of.resolve(".wtfs-tmp-9-9").unwrap(), Resolution::NotFound);
        assert_eq!(of.stat(".wtfs-tmp-9-9").unwrap(), None);
    }

    #[test]
    fn initializing_hides_listing_only() {
        let fx = fixture(true);
        let of = make(&fx, true);
        assert!(of.is_initializing().unwrap());
        assert_eq!(of.list("").unwrap().len(), 0, "readdir empty during checkout");
        // 非枚举操作照常（checkout 期间的写入/stat 依赖它）
        assert!(matches!(of.resolve("b.txt").unwrap(), Resolution::Lower { .. }));
        of.mark_ready().unwrap();
        assert!(!of.is_initializing().unwrap());
        assert!(!of.list("").unwrap().is_empty());
        of.mark_failed().unwrap();
        assert!(!of.is_initializing().unwrap());
    }

    /// M12/B120100：lower 有内容的目录 rename → EXDEV（[`Error::CrossDevice`]，
    /// 不复制子树、不新增 redirect 标记）；upper-only 目录仍纯物理 rename。
    #[test]
    fn dir_rename_exdev_with_lower_content_but_plain_for_upper_only() {
        let fx = fixture(true);
        let of = make_ready(&fx);
        of.write("a/3.txt", b"three").unwrap();

        // lower 有内容 → EXDEV，视图与标记树完全不变。
        let err = of.rename("a", "z").unwrap_err();
        assert!(matches!(err, Error::CrossDevice(_)), "got {err:?}");
        assert!(matches!(
            of.resolve("a").unwrap(),
            Resolution::Directory { has_lower: true, has_upper: true }
        ));
        assert_eq!(of.resolve("z").unwrap(), Resolution::NotFound);
        let state = markers(&fx).load().unwrap();
        assert!(state.blockers().is_empty(), "EXDEV 不产生任何标记");
        assert!(state.redirects.is_empty(), "EXDEV 不新增 redirect");

        // upper-only 目录（lower 无内容）→ 纯物理 rename，零标记。
        of.write("u/f.txt", b"upper-only").unwrap();
        of.rename("u", "v").unwrap();
        assert_eq!(of.resolve("u").unwrap(), Resolution::NotFound);
        assert!(matches!(
            of.resolve("v").unwrap(),
            Resolution::Directory { has_lower: false, has_upper: true }
        ));
        assert_eq!(of.read("v/f.txt").unwrap().as_deref(), Some(b"upper-only".as_slice()));
        assert!(fx.upper_dir.join("v").join("f.txt").is_file(), "物理随迁");

        // 错误分支：目标为目录 / 源不存在 / 自子树
        assert!(of.rename("v/f.txt", "v").is_err());
        assert!(of.rename("ghost", "z2").is_err());
        assert!(of.rename("v", "v/inner").is_err());
    }

    /// M12 回归：v3→v4 迁移产生的 redirect 标记（目录 rename map 的持久
    /// 形态）——改名后子树 readdir/stat/read 正确；目标内文件级 rename 正确；
    /// 一致内容 dedupe 回落 lower；删除目标目录后整树不可见且 redirect 清理。
    #[test]
    fn migrated_redirect_marker_subtree_readable_and_removable() {
        let fx = fixture(true);
        // v3 时代的行为重放：upper/a 物理搬迁到 upper/z + renames 行（现
        // 由迁移转成 redirect 标记）。
        let of = make_ready(&fx);
        of.write("a/3.txt", b"three").unwrap();
        std::fs::rename(fx.upper_dir.join("a"), fx.upper_dir.join("z")).unwrap();
        markers(&fx).create_redirect("z", "a").unwrap();

        // 新进程重开：redirect 标记装载进内存镜像。
        let mut cfg = OverlayConfig::new(WorktreeId(1), &fx.upper_dir);
        cfg.lower_root = Some(fx.lower_dir.clone());
        cfg.template_id = Some(TemplateId(1));
        let of = Overlay::reopen(cfg, Some(lower_fixture(&fx.lower_dir)), fx.store.clone()).unwrap();
        of.mark_ready().unwrap();

        // 目标目录：lower(redirect 改写) + upper 合并正确。
        assert!(matches!(
            of.resolve("z").unwrap(),
            Resolution::Directory { has_lower: true, has_upper: true }
        ));
        assert_eq!(names(&of, "z"), vec!["1.txt", "2.txt", "3.txt"]);
        assert_eq!(of.read("z/1.txt").unwrap().as_deref(), Some(ONE));
        match of.resolve("z/1.txt").unwrap() {
            Resolution::Lower { file, .. } => assert_eq!(file.mode, 0o100644),
            other => panic!("expected Lower, got {other:?}"),
        }
        // 旧路径不可见；根目录枚举不再显示旧名（M11 会在 readdir 里残留幽灵条目）。
        assert_eq!(of.resolve("a").unwrap(), Resolution::NotFound);
        assert_eq!(of.resolve("a/1.txt").unwrap(), Resolution::NotFound);
        let root = names(&of, "");
        assert!(!root.contains(&"a".to_string()));
        assert!(root.contains(&"z".to_string()));

        // 目标内一致内容 → dedupe 回落 lower（redirect 改写后命中模板）且可见。
        let (state, _) = of.write("z/2.txt", TWO).unwrap();
        assert_eq!(state, DedupeState::Lower);
        assert_eq!(of.read("z/2.txt").unwrap().as_deref(), Some(TWO));

        // 目标内文件级 rename：3.txt 是 upper-only（无模板条目）→ 源路径
        // 自然消失、无需墓碑；upper 内容随迁 top.txt。
        of.rename("z/3.txt", "top.txt").unwrap();
        assert_eq!(of.resolve("z/3.txt").unwrap(), Resolution::NotFound);
        assert!(matches!(of.resolve("top.txt").unwrap(), Resolution::Upper { .. }));
        assert_eq!(names(&of, "z"), vec!["1.txt", "2.txt"]);

        // 删除目标目录：删除标记落在映射路径（a）；redirect 标记保留（只读
        // 迁移产物，与 v3 rename map 语义一致）——z 经映射由标记隐藏，
        // a 侧 MovedAway，新旧路径（含子树）全部不可见。
        assert!(of.remove("z").unwrap());
        let markers_state = markers(&fx).load().unwrap();
        assert!(markers_state.blockers().contains("a"));
        assert_eq!(
            markers_state.redirects,
            vec![("a".to_string(), "z".to_string())]
        );
        assert_eq!(of.resolve("z").unwrap(), Resolution::Whiteout);
        assert_eq!(of.resolve("a").unwrap(), Resolution::NotFound);
        assert_eq!(of.resolve("a/1.txt").unwrap(), Resolution::NotFound);
        assert_eq!(of.resolve("z/1.txt").unwrap(), Resolution::Whiteout);
    }

    #[test]
    fn rename_lower_file_copies_up_and_whiteouts_source() {
        let fx = fixture(true);
        let of = make(&fx, true);
        of.rename("b.txt", "c.txt").unwrap();
        // 源路径：lower 有文件 → whiteout（VFS 语义 = 不存在）
        assert_eq!(of.resolve("b.txt").unwrap(), Resolution::Whiteout);
        assert!(matches!(of.resolve("c.txt").unwrap(), Resolution::Upper { .. }));
        assert_eq!(of.read("c.txt").unwrap().as_deref(), Some(BEE));
        // c.txt 内容与模板一致（rename 即 copy-up）：mtime 归一到 per-worktree
        // epoch，stat 在改名前后保持 lower 固定值（index 对齐不破坏）。
        let st = of.stat("c.txt").unwrap().unwrap();
        assert_eq!(st.mtime_ns, crate::FIXED_STAT_EPOCH_UNIX_NS);
        assert_eq!(st.mode, 0o100644);
    }

    #[test]
    fn stat_fixed_lower_real_upper_mtime_and_stable_across_stats() {
        let fx = fixture(true);
        let of = make(&fx, true);
        let epoch = crate::FIXED_STAT_EPOCH_UNIX_NS;
        let vs = u64::from(crate::DEFAULT_VOLUME_SERIAL);

        // lower：固定 stat
        let st = of.stat("exec.sh").unwrap().unwrap();
        assert_eq!(st, Stat {
            dev: vs,
            ino: of.file_id("exec.sh").unwrap(),
            mode: 0o100755,
            size: RUN.len() as u64,
            mtime_ns: epoch,
            ctime_ns: epoch,
        });
        // 目录（lower-only → epoch；有 upper → 真实 mtime）
        let dir_st = of.stat("a").unwrap().unwrap();
        assert_eq!(dir_st.mode, 0o040755);
        assert_eq!(dir_st.size, 0);
        assert_eq!(dir_st.mtime_ns, epoch, "lower-only 目录用 epoch");
        assert_eq!(attributes_for(&dir_st), FileAttributes::DIRECTORY);
        assert_eq!(attributes_for(&st), FileAttributes::ARCHIVE);

        // upper：真实文件 mtime，保留模板可执行位
        of.write("exec.sh", b"modified").unwrap();
        let st1 = of.stat("exec.sh").unwrap().unwrap();
        assert_eq!(st1.mode, 0o100755, "exec bit survives copy-up");
        assert!(st1.mtime_ns > epoch);
        assert_eq!(st1.size, 8);
        assert_eq!(st1.ino, of.file_id("exec.sh").unwrap());
        // mtime = upper 物理文件的真实 mtime
        let real = std::fs::metadata(fx.upper_dir.join("exec.sh"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        assert_eq!(st1.mtime_ns, real);
        // 同一路径重复 stat 稳定（真实 mtime，无发放时钟）
        assert_eq!(of.stat("exec.sh").unwrap().unwrap().mtime_ns, st1.mtime_ns);

        // upper 目录的真实 mtime
        std::fs::create_dir_all(fx.upper_dir.join("u")).unwrap();
        let upper_dir_st = of.stat("u").unwrap().unwrap();
        assert!(upper_dir_st.mtime_ns > epoch, "有 upper 的目录报真实 mtime");

        // 模板一致重写回落 lower → stat 回到固定 epoch
        let (state, _) = of.write("a/1.txt", ONE).unwrap();
        assert_eq!(state, DedupeState::Lower, "模板一致内容回落 lower");
        assert_eq!(of.stat("a/1.txt").unwrap().unwrap().mtime_ns, epoch);
        assert!(of.stat("gone").unwrap().is_none());
    }

    /// M13/B130100 回归：`list_stat` 与逐项 `stat` 语义一致（名字集与
    /// `list` 相同；每项 stat 值与逐项 stat 相等——lower 固定 / upper 真实
    /// mtime / upper 覆盖 lower / whiteout 隐藏 / initializing 空）。
    #[test]
    fn list_stat_matches_per_item_stat() {
        let fx = fixture(true);
        let of = make_ready(&fx);
        // upper 覆盖 + 新文件 + upper 目录 + whiteout 隐藏 lower 子项。
        of.write("a/2.txt", b"changed").unwrap();
        of.write("root-new.txt", b"new").unwrap();
        std::fs::create_dir_all(fx.upper_dir.join("u")).unwrap();
        std::fs::write(fx.upper_dir.join("u").join("f.txt"), b"uf").unwrap();
        of.remove("b.txt").unwrap();

        for dir in ["", "a", "u"] {
            let got = of.list_stat(dir).unwrap();
            let listed = of.list(dir).unwrap();
            assert_eq!(
                got.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
                listed.iter().map(|e| e.name.clone()).collect::<Vec<_>>(),
                "list_stat 名字集必须与 list 一致（dir={dir:?}）"
            );
            for (name, st) in &got {
                let rel = if dir.is_empty() {
                    name.clone()
                } else {
                    format!("{dir}/{name}")
                };
                let expect = of.stat(&rel).unwrap().expect("listed entry must stat");
                if st.mode & 0o170000 == 0o040000 {
                    // 目录：两路探测都是真实 upper mtime，但 NTFS 对目录
                    // last-write 的更新是惰性落账的，先后两次探测可跨过一次
                    // 落账（毫秒级步进）——mtime 允许不同，其余字段必须一致。
                    let mut a = *st;
                    let mut b = expect;
                    a.mtime_ns = 0;
                    a.ctime_ns = 0;
                    b.mtime_ns = 0;
                    b.ctime_ns = 0;
                    assert_eq!(a, b, "stat mismatch (dir, mtime excluded) for {rel}");
                    assert!(
                        st.mtime_ns > crate::FIXED_STAT_EPOCH_UNIX_NS,
                        "upper 目录必须报真实 mtime（> epoch）for {rel}"
                    );
                } else {
                    assert_eq!(st, &expect, "stat mismatch for {rel}");
                }
            }
        }

        // whiteout 子项不可见；upper 覆盖项可见且为真实 mtime。
        let root = of.list_stat("").unwrap();
        assert!(root.iter().all(|(n, _)| n != "b.txt"));
        assert!(root.iter().any(|(n, _)| n == "root-new.txt"));

        // initializing 期列表为空（与 list 语义一致）。
        let fx2 = fixture(true);
        let of2 = make(&fx2, true);
        assert!(of2.list_stat("").unwrap().is_empty());
        of2.mark_ready().unwrap();
        assert!(!of2.list_stat("").unwrap().is_empty());
    }

    #[test]
    fn copy_up_then_read_modify_write() {
        let fx = fixture(true);
        let of = make(&fx, true);
        let p = of.copy_up("a/2.txt").unwrap().unwrap();
        assert!(p.is_file());
        // copy-up 后走 upper
        assert!(matches!(of.resolve("a/2.txt").unwrap(), Resolution::Upper { .. }));
        std::fs::write(&p, b"TWO!").unwrap();
        assert_eq!(of.read("a/2.txt").unwrap().as_deref(), Some(b"TWO!".as_slice()));
        // 不存在的路径
        assert_eq!(of.copy_up("nope").unwrap(), None);
    }

    #[test]
    fn dedupe_disabled_writes_full_copy() {
        let fx = fixture(true);
        let of = make(&fx, false);
        let (state, _) = of.write("b.txt", BEE).unwrap();
        assert_eq!(state, DedupeState::Upper, "dedupe off → 内容留在 upper");
        assert!(fx.upper_dir.join("b.txt").is_file());
        assert_eq!(of.read("b.txt").unwrap().as_deref(), Some(BEE));
    }

    #[test]
    fn no_template_falls_back_to_full_upper_copy() {
        let dir = TempDir::new().unwrap();
        let upper_dir = dir.path().join("upper");
        std::fs::create_dir_all(&upper_dir).unwrap();
        let store = Arc::new(SqliteOverlayStore::new(Db::open_in_memory().unwrap()));
        let cfg = OverlayConfig::new(WorktreeId(1), &upper_dir); // 无模板（兜底模式）
        let of = Overlay::new(cfg, None, store).unwrap();
        of.mark_ready().unwrap();
        assert!(of.lower().is_none());

        let (state, _) = of.write("x.txt", b"whatever").unwrap();
        assert_eq!(state, DedupeState::New, "无模板 → 全部 New/upper");
        assert!(matches!(of.resolve("x.txt").unwrap(), Resolution::Upper { .. }));
        assert_eq!(of.read("x.txt").unwrap().as_deref(), Some(b"whatever".as_slice()));
        assert_eq!(names(&of, ""), vec!["x.txt"]);
        // 删除无 lower → 无 whiteout，直接消失
        assert!(of.remove("x.txt").unwrap());
        assert_eq!(of.resolve("x.txt").unwrap(), Resolution::NotFound);
        // 无 lower 内容 → 无任何标记残留。
        assert!(
            MarkerStore::new(upper_dir.clone())
                .load()
                .unwrap()
                .blockers()
                .is_empty()
        );
    }

    #[test]
    fn metadata_persists_across_reopen() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("meta.db");
        let lower_dir = dir.path().join("lower");
        let upper_dir = dir.path().join("upper");
        let db = Db::open(&db_path).unwrap();
        let store = Arc::new(SqliteOverlayStore::new(db));
        let mut cfg = OverlayConfig::new(WorktreeId(3), &upper_dir);
        cfg.lower_root = Some(lower_dir.clone());
        cfg.volume_serial = 0x00BE_EF00;
        let (of, ino, mtime) = {
            let mut cfg = cfg.clone();
            cfg.dedupe_enabled = true;
            let of = Overlay::new(cfg, Some(lower_fixture(&lower_dir)), store.clone()).unwrap();
            of.write("a/1.txt", b"ONE!").unwrap();
            of.remove("b.txt").unwrap();
            // M12：删除标记即时持久（镜像 + 标记文件，零事务）；mark_ready
            // 后重开，验证持久化往返（标记跨重开完整，无缓冲可丢）。
            of.mark_ready().unwrap();
            let ino = of.file_id("a/1.txt").unwrap();
            let mtime = of.stat("a/1.txt").unwrap().unwrap().mtime_ns;
            (of, ino, mtime)
        };
        drop(of);

        // 用文件库重开（模拟崩溃恢复）
        let db2 = Db::open(&db_path).unwrap();
        let store2 = Arc::new(SqliteOverlayStore::new(db2));
        let of2 = Overlay::reopen(cfg.clone(), Some(lower_fixture(&lower_dir)), store2.clone()).unwrap();
        // config 往返
        assert_eq!(of2.config().volume_serial, 0x00BE_EF00);
        assert!(of2.config().dedupe_enabled);
        // whiteout 持久
        assert_eq!(of2.resolve("b.txt").unwrap(), Resolution::Whiteout);
        // file id（路径哈希）与真实 mtime 持久（不重发放）
        assert_eq!(of2.file_id("a/1.txt").unwrap(), ino);
        assert_eq!(of2.stat("a/1.txt").unwrap().unwrap().mtime_ns, mtime);
        // 状态机持久
        of2.mark_ready().unwrap();
        assert_eq!(
            of2.store().state(WorktreeId(3)).unwrap(),
            Some(crate::WorktreeState::Ready)
        );
        // 重开到未注册 id 报 NotFound
        let mut cfg4 = cfg.clone();
        cfg4.worktree_id = WorktreeId(4);
        let err = match Overlay::reopen(cfg4, None, store2) {
            Err(e) => e,
            Ok(_) => panic!("reopen of unregistered worktree must fail"),
        };
        assert!(matches!(err, Error::NotFound(_)));
    }

    // ---- M9/B090100：暂存写零拷贝终裁 ----

    /// 递归统计目录下的文件数（零残留断言用）。
    fn count_files(dir: &std::path::Path) -> usize {
        let mut files = 0;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = std::fs::read_dir(&d) {
                for entry in rd.flatten() {
                    if entry.path().is_dir() {
                        stack.push(entry.path());
                    } else {
                        files += 1;
                    }
                }
            }
        }
        files
    }

    /// 干净 N 文件 checkout：finish_staged 全部与模板一致 → 零 upper 文件、
    /// 零 fsync、零临时副本；无删除标记（干净 checkout 的目标路径）。
    #[test]
    fn finish_staged_clean_checkout_zero_upper_zero_fsync() {
        let fx = fixture(true);
        let of = make(&fx, true);
        for (path, content) in
            [("a/1.txt", ONE), ("a/2.txt", TWO), ("b.txt", BEE), ("exec.sh", RUN)]
        {
            let (state, size) = of
                .finish_staged(
                    path,
                    crate::dedupe::hash_bytes(content),
                    content.len() as u64,
                    StagedContent::Memory(content),
                )
                .unwrap();
            assert_eq!(state, DedupeState::Lower);
            assert_eq!(size, content.len() as u64);
        }
        assert_eq!(of.io_stats().fsyncs(), 0, "干净 checkout 零 fsync");
        assert_eq!(of.io_stats().upper_writes(), 0, "干净 checkout 零 upper 物化");
        assert_eq!(count_files(&fx.upper_dir), 0, "upper 整棵零文件（零临时副本）");
        // 视图回落 lower；决策不再落库（M11：dedupe 表已删除），upper 空 +
        // 视图可见即语义。
        assert_eq!(of.read("b.txt").unwrap().as_deref(), Some(BEE));
        of.mark_ready().unwrap();
        assert_eq!(fx.store.state(WorktreeId(1)).unwrap(), Some(crate::WorktreeState::Ready));
        for p in ["a/1.txt", "a/2.txt", "b.txt", "exec.sh"] {
            assert!(
                matches!(of.resolve(p).unwrap(), Resolution::Lower { .. }),
                "{p} must resolve to lower after clean checkout"
            );
        }
        assert!(markers(&fx).load().unwrap().blockers().is_empty(), "lower 无删除标记");
    }

    /// 改动文件恰好一次物化 + 一次 fsync；再写回模板内容回收 upper
    /// （dedupe-revert 零额外 fsync/物化）。
    #[test]
    fn finish_staged_materializes_upper_with_single_fsync_and_reverts() {
        let fx = fixture(true);
        let of = make(&fx, true);
        let (state, _) = of
            .finish_staged("b.txt", crate::dedupe::hash_bytes(b"changed"), 7, StagedContent::Memory(b"changed"))
            .unwrap();
        assert_eq!(state, DedupeState::Upper);
        assert_eq!(of.io_stats().fsyncs(), 1);
        assert_eq!(of.io_stats().upper_writes(), 1);
        assert!(fx.upper_dir.join("b.txt").is_file());
        assert_eq!(of.read("b.txt").unwrap().as_deref(), Some(b"changed".as_slice()));

        // dedupe-revert：写回模板一致内容 → 回收既有 upper 回落 lower
        let (state, _) = of
            .finish_staged("b.txt", crate::dedupe::hash_bytes(BEE), BEE.len() as u64, StagedContent::Memory(BEE))
            .unwrap();
        assert_eq!(state, DedupeState::Lower);
        assert!(!fx.upper_dir.join("b.txt").exists());
        assert_eq!(of.io_stats().fsyncs(), 1, "dedupe 不新增 fsync");
        assert_eq!(of.io_stats().upper_writes(), 1, "dedupe 不新增物化");
        assert_eq!(of.read("b.txt").unwrap().as_deref(), Some(BEE));
    }

    /// 新文件（模板缺路径）→ New，同样一次物化 + 一次 fsync。
    #[test]
    fn finish_staged_new_file_counts_as_new_with_one_fsync() {
        let fx = fixture(true);
        let of = make(&fx, true);
        let (state, size) = of
            .finish_staged("new.txt", crate::dedupe::hash_bytes(b"fresh"), 5, StagedContent::Memory(b"fresh"))
            .unwrap();
        assert_eq!(state, DedupeState::New);
        assert_eq!(size, 5);
        assert_eq!(of.io_stats().fsyncs(), 1);
        assert_eq!(of.io_stats().upper_writes(), 1);
        assert!(matches!(of.resolve("new.txt").unwrap(), Resolution::Upper { .. }));
    }

    /// 溢写路径物化：同卷 rename 消费溢写文件，恰好一次 fsync；
    /// 溢写 + 模板一致 → 删除溢写、零物化（锁前预 fsync 仍计数）。
    #[test]
    fn finish_staged_spill_renames_to_upper_and_discards_on_dedupe() {
        let fx = fixture(true);
        let of = make(&fx, true);

        // 一致内容：溢写删除、零物化（预 fsync 在元数据锁外完成并计数）
        let spill = fx.upper_dir.join(".wtfs-tmp-w-test-0");
        std::fs::write(&spill, BEE).unwrap();
        let (state, _) = of
            .finish_staged("b.txt", crate::dedupe::hash_bytes(BEE), BEE.len() as u64, StagedContent::Spill(&spill))
            .unwrap();
        assert_eq!(state, DedupeState::Lower);
        assert!(!spill.exists(), "一致的溢写文件必须删除");
        assert!(!fx.upper_dir.join("b.txt").exists());
        assert_eq!(of.io_stats().fsyncs(), 1, "溢写预 fsync 在锁外计数");
        assert_eq!(of.io_stats().upper_writes(), 0);

        // 不同内容：rename 到最终路径，锁前预 fsync 恰好一次
        let spill = fx.upper_dir.join(".wtfs-tmp-w-test-1");
        std::fs::write(&spill, b"spilled payload").unwrap();
        let (state, size) = of
            .finish_staged("new.txt", crate::dedupe::hash_bytes(b"spilled payload"), 15, StagedContent::Spill(&spill))
            .unwrap();
        assert_eq!(state, DedupeState::New);
        assert_eq!(size, 15);
        assert!(!spill.exists(), "溢写文件经 rename 消费");
        assert!(fx.upper_dir.join("new.txt").is_file());
        assert_eq!(of.read("new.txt").unwrap().as_deref(), Some(b"spilled payload".as_slice()));
        assert_eq!(of.io_stats().fsyncs(), 2, "预 fsync + 物化 fsync");
        assert_eq!(of.io_stats().upper_writes(), 1);
    }

    /// 祖先目录 whiteout 守护（P1-1 在 finish_staged 同样生效）：一致内容
    /// 不回落；精确 whiteout 的文件写一致内容仍回落。
    #[test]
    fn finish_staged_under_ancestor_whiteout_stays_upper() {
        let fx = fixture(true);
        let of = make(&fx, true);
        assert!(of.remove("a").unwrap());
        let (state, _) = of
            .finish_staged("a/1.txt", crate::dedupe::hash_bytes(ONE), ONE.len() as u64, StagedContent::Memory(ONE))
            .unwrap();
        assert_eq!(state, DedupeState::Upper, "祖先目录 whiteout 不得回落");
        assert!(fx.upper_dir.join("a/1.txt").is_file());
        assert_eq!(of.io_stats().fsyncs(), 1);

        // 对照：文件级 whiteout 的精确路径一致重写回落 lower（零 fsync）
        assert!(of.remove("b.txt").unwrap());
        let (state, _) = of
            .finish_staged("b.txt", crate::dedupe::hash_bytes(BEE), BEE.len() as u64, StagedContent::Memory(BEE))
            .unwrap();
        assert_eq!(state, DedupeState::Lower);
        assert_eq!(of.io_stats().fsyncs(), 1, "回落路径不 fsync");
    }

    /// B100100（core 语义）：prepare_created_file——whiteout 撤销（空 blob
    /// 零拷贝终裁回落 lower / 非空仅撤销不物化）；NotFound 物化空 upper
    /// 占位（路径立即可解析）。
    #[test]
    fn prepare_created_file_restores_resolvability() {
        let fx = fixture(true);

        // 非空模板条目：仅撤销 whiteout。
        let of = make(&fx, true);
        assert!(of.remove("b.txt").unwrap());
        assert_eq!(of.resolve("b.txt").unwrap(), Resolution::Whiteout);
        of.prepare_created_file("b.txt").unwrap();
        assert!(matches!(of.resolve("b.txt").unwrap(), Resolution::Lower { .. }));
        assert!(!fx.upper_dir.join("b.txt").exists(), "不得物化空 upper");
        assert_eq!(of.io_stats().fsyncs(), 0);
        assert_eq!(of.io_stats().upper_writes(), 0);
        of.mark_ready().unwrap();

        // 空 blob 模板条目（B100100 主场景）：零拷贝终裁撤销 whiteout、
        // 回落 lower，零物化零 fsync；决策随 mark_ready 落库。
        let mut cfg = OverlayConfig::new(WorktreeId(2), &fx.upper_dir);
        cfg.lower_root = Some(fx.lower_dir.clone());
        cfg.template_id = Some(TemplateId(1));
        let mut map = lower_fixture(&fx.lower_dir);
        map.insert(
            "empty.txt".to_string(),
            TemplateFile {
                path: "empty.txt".to_string(),
                hash: crate::dedupe::hash_bytes(&[]),
                size: 0,
                mode: 0o100644,
            },
        );
        let of2 = Overlay::new(cfg, Some(map), fx.store.clone()).unwrap();
        assert!(of2.remove("empty.txt").unwrap());
        assert_eq!(of2.resolve("empty.txt").unwrap(), Resolution::Whiteout);
        of2.prepare_created_file("empty.txt").unwrap();
        assert!(matches!(of2.resolve("empty.txt").unwrap(), Resolution::Lower { .. }));
        assert!(!fx.upper_dir.join("empty.txt").exists());
        assert_eq!(of2.io_stats().fsyncs(), 0);
        assert_eq!(of2.io_stats().upper_writes(), 0);
        of2.mark_ready().unwrap();
        // 撤销后的标记已删除（回落 lower 视图）。
        assert!(markers(&fx).load().unwrap().blockers().is_empty());
        assert!(matches!(of2.resolve("empty.txt").unwrap(), Resolution::Lower { .. }));
    }

    /// B100100：NotFound（无模板覆盖）上 prepare_created_file 物化空 upper
    /// 占位——create 返回后路径立即可解析（全量 copy 兜底模式同此路径）。
    #[test]
    fn prepare_created_file_materializes_placeholder_for_uncovered_paths() {
        let fx = fixture(true);
        let of = make(&fx, true);

        of.prepare_created_file("brand-new.txt").unwrap();
        assert!(matches!(
            of.resolve("brand-new.txt").unwrap(),
            Resolution::Upper { .. }
        ));
        let st = of.stat("brand-new.txt").unwrap().unwrap();
        assert_eq!(st.size, 0);
        assert_eq!(
            fx.upper_dir.join("brand-new.txt").metadata().unwrap().len(),
            0,
            "占位文件 EOF 精确为 0"
        );
        assert_eq!(of.io_stats().fsyncs(), 0, "占位不 fsync（持久性由终裁保证）");
        assert_eq!(of.io_stats().upper_writes(), 1);

        // 已可解析的路径 no-op（幂等）。
        of.prepare_created_file("brand-new.txt").unwrap();
        assert_eq!(of.io_stats().upper_writes(), 1);
        of.mark_ready().unwrap();
        // 占位 upper 是数据真相（无 dedupe 行落库，M11）。
        assert!(matches!(
            of.resolve("brand-new.txt").unwrap(),
            Resolution::Upper { .. }
        ));
    }

    /// 崩溃于 mark_ready 前：finish_staged 物化的 upper 文件完整保留
    /// （数据真相），一致内容无残留；重开保持 initializing、可继续累积。
    #[test]
    fn finish_staged_crash_before_ready_keeps_upper_intact() {
        let fx = fixture(true);
        let of = make(&fx, true);
        of.finish_staged("a/1.txt", crate::dedupe::hash_bytes(b"changed!"), 8, StagedContent::Memory(b"changed!"))
            .unwrap();
        of.finish_staged("b.txt", crate::dedupe::hash_bytes(BEE), BEE.len() as u64, StagedContent::Memory(BEE))
            .unwrap();
        of.finish_staged("new.txt", crate::dedupe::hash_bytes(b"fresh"), 5, StagedContent::Memory(b"fresh"))
            .unwrap();
        drop(of); // 模拟崩溃：缓冲不 flush

        assert_eq!(
            fx.store.state(WorktreeId(1)).unwrap(),
            Some(crate::WorktreeState::Initializing)
        );
        assert!(fx.upper_dir.join("a/1.txt").is_file());
        assert!(fx.upper_dir.join("new.txt").is_file(), "upper 文件是数据真相");
        assert!(!fx.upper_dir.join("b.txt").exists(), "一致内容零残留");

        let mut cfg = OverlayConfig::new(WorktreeId(1), &fx.upper_dir);
        cfg.lower_root = Some(fx.lower_dir.clone());
        cfg.template_id = Some(TemplateId(1));
        let of2 = Overlay::reopen(cfg, Some(lower_fixture(&fx.lower_dir)), fx.store.clone()).unwrap();
        assert!(of2.is_initializing().unwrap());
        assert_eq!(of2.list("").unwrap().len(), 0, "readdir 仍为空");
        assert_eq!(of2.read("new.txt").unwrap().as_deref(), Some(b"fresh".as_slice()));
        let (state, _) = of2.write("late.txt", b"late").unwrap();
        assert_eq!(state, DedupeState::New, "重开后继续 checkout");
        of2.mark_ready().unwrap();
        assert_eq!(
            fx.store.state(WorktreeId(1)).unwrap(),
            Some(crate::WorktreeState::Ready)
        );
        // M8 语义：崩溃丢缓冲——b.txt 的回收决策不落库（无 upper 文件，
        // 视图天然回落 lower）；late.txt 的 upper 是数据真相，重开即见。
        assert!(fx.upper_dir.join("late.txt").is_file(), "late.txt 物化已保留");
        assert_eq!(of2.read("b.txt").unwrap().as_deref(), Some(BEE), "一致内容零残留 → 回落 lower");
    }

    /// 终裁拒绝保留前缀名；写_from 与 finish_staged 互不干扰（计数器分段）。
    #[test]
    fn finish_staged_rejects_reserved_temp_prefix() {
        let fx = fixture(true);
        let of = make(&fx, true);
        let err = of
            .finish_staged(".wtfs-tmp-1-1", crate::dedupe::hash_bytes(b"x"), 1, StagedContent::Memory(b"x"))
            .unwrap_err();
        assert!(matches!(err, crate::Error::Overlay(_)));
        assert_eq!(of.io_stats().fsyncs(), 0);
    }

    /// P2-1 回归：内存物化经 TEMP_PREFIX 临时文件原子改名——成功后零临时
    /// 残留、最终内容/长度精确；rename 失败（目标被目录占用）时最终路径
    /// 不被部分覆写、临时文件被清理。最终路径只经原子 rename 替换。
    #[test]
    fn finish_staged_memory_materializes_via_temp_rename_without_residue() {
        let fx = fixture(true);
        let of = make(&fx, true);
        let (state, size) = of
            .finish_staged("new.txt", crate::dedupe::hash_bytes(b"payload!"), 8, StagedContent::Memory(b"payload!"))
            .unwrap();
        assert_eq!(state, DedupeState::New);
        assert_eq!(size, 8);
        let temp_residue = || -> Vec<String> {
            std::fs::read_dir(&fx.upper_dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with(TEMP_PREFIX))
                .collect()
        };
        assert!(temp_residue().is_empty(), "临时文件必须经 rename 消费");
        let md = std::fs::metadata(fx.upper_dir.join("new.txt")).unwrap();
        assert_eq!(md.len(), 8);
        assert_eq!(of.read("new.txt").unwrap().as_deref(), Some(b"payload!".as_slice()));
        assert_eq!(of.io_stats().fsyncs(), 1);
        assert_eq!(of.io_stats().upper_writes(), 1);

        // rename 失败（目标为目录）：终裁报错，目录不被替换，无临时残留；
        // 失败发生在 fsync 之后（物化恰好一次 fsync 已计数）。
        std::fs::create_dir(fx.upper_dir.join("dir.txt")).unwrap();
        let err = of
            .finish_staged("dir.txt", crate::dedupe::hash_bytes(b"x"), 1, StagedContent::Memory(b"x"))
            .unwrap_err();
        assert!(matches!(err, crate::Error::Io(_)));
        assert!(fx.upper_dir.join("dir.txt").is_dir(), "目录不被部分覆写");
        assert!(temp_residue().is_empty(), "失败路径清理临时文件");
        assert_eq!(of.io_stats().fsyncs(), 2);
        assert_eq!(of.io_stats().upper_writes(), 1, "失败的 rename 不计物化");
    }

    // ---- M8/B080100：批量元数据与 O(1) 事务 ----

    const N_FILES: usize = 48;

    /// N 文件 checkout → 写事务 O(1)：register + mark_ready 状态切换共
    /// 2 个事务（M12 起 per-file 删除连事务都没有——只写 O(1) 标记文件）。
    #[test]
    fn batched_checkout_uses_constant_transactions_and_flushes_rows() {
        let fx = fixture(true);
        let base = fx.store.db().tx_stats();
        let of = make(&fx, true); // register：+1 事务

        for i in 0..N_FILES {
            let (path, content, expect_state): (String, &[u8], DedupeState) = match i % 3 {
                0 => ("a/1.txt".to_string(), ONE, DedupeState::Lower),
                1 => ("a/2.txt".to_string(), b"changed!", DedupeState::Upper),
                _ => (format!("new/f{i}.txt"), b"fresh", DedupeState::New),
            };
            let (state, _) = of.write(&path, content).unwrap();
            assert_eq!(state, expect_state);
            // checkout 的 stat：file_id（路径哈希）/ mtime（真实值）纯推导。
            of.stat(&path).unwrap();
        }
        // checkout 窗口内：仅 register 的 1 个事务。
        let during = fx.store.db().tx_stats();
        assert_eq!(during.committed - base.committed, 1, "仅 register");
        assert_eq!(during.rolled_back - base.rolled_back, 0);

        of.mark_ready().unwrap();
        let after = fx.store.db().tx_stats();
        let total = (after.committed - base.committed) + (after.rolled_back - base.rolled_back);
        assert_eq!(total, 2, "O(1)：register + 状态切换");

        // 状态落库；本批无删除 → 无删除标记；ino = 路径哈希纯推导。
        assert_eq!(
            fx.store.state(WorktreeId(1)).unwrap(),
            Some(crate::WorktreeState::Ready)
        );
        assert!(markers(&fx).load().unwrap().blockers().is_empty());
        assert_eq!(
            of.file_id("a/1.txt").unwrap(),
            crate::overlay_store::derive_ino("a/1.txt") as u64,
            "ino 由路径稳定哈希派生"
        );
    }

    /// 崩溃于 mark_ready 前：worktree 保持 initializing、upper 文件完整
    /// （spec §6.3.6）；M12 起标记即时持久，重开后视图（含删除标记）完整。
    #[test]
    fn crash_before_ready_keeps_initializing_and_upper_files() {
        let fx = fixture(true);
        let of = make(&fx, true);
        of.write("a/1.txt", b"changed!").unwrap(); // upper（改动）
        of.write("b.txt", BEE).unwrap(); // 与模板一致 → 无副本
        of.write("new.txt", b"fresh").unwrap(); // upper（新文件）
        drop(of); // 模拟崩溃：缓冲不 flush

        assert_eq!(
            fx.store.state(WorktreeId(1)).unwrap(),
            Some(crate::WorktreeState::Initializing)
        );
        assert!(markers(&fx).load().unwrap().blockers().is_empty());
        assert!(fx.upper_dir.join("new.txt").is_file(), "upper 文件是数据真相");
        assert!(fx.upper_dir.join("a/1.txt").is_file());

        let mut cfg = OverlayConfig::new(WorktreeId(1), &fx.upper_dir);
        cfg.lower_root = Some(fx.lower_dir.clone());
        cfg.template_id = Some(TemplateId(1));
        let of2 = Overlay::reopen(cfg, Some(lower_fixture(&fx.lower_dir)), fx.store.clone()).unwrap();
        assert!(of2.is_initializing().unwrap(), "崩溃后保持 initializing");
        assert_eq!(of2.list("").unwrap().len(), 0, "readdir 仍为空");
        let (state, _) = of2.write("late.txt", b"late").unwrap();
        assert_eq!(state, DedupeState::New, "重开后继续 checkout");
        of2.mark_ready().unwrap();
        assert_eq!(
            fx.store.state(WorktreeId(1)).unwrap(),
            Some(crate::WorktreeState::Ready)
        );
        assert!(fx.upper_dir.join("late.txt").is_file());
        assert_eq!(of2.read("new.txt").unwrap().as_deref(), Some(b"fresh".as_slice()));
    }

    /// upper mtime = 真实文件 mtime：同会话稳定、跨重开一致（M11 后无逻辑
    /// 时钟；mtime 随真实修改自然前进，lower 恒为 per-worktree epoch）。
    #[test]
    fn upper_mtime_is_real_file_mtime_stable_across_reopen() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("meta.db");
        let lower_dir = dir.path().join("lower");
        let upper_dir = dir.path().join("upper");
        std::fs::create_dir_all(&lower_dir).unwrap();
        let store = Arc::new(SqliteOverlayStore::new(Db::open(&db_path).unwrap()));
        let mut cfg = OverlayConfig::new(WorktreeId(5), &upper_dir);
        cfg.lower_root = Some(lower_dir.clone());
        cfg.dedupe_enabled = true;
        let seen: Vec<i64> = {
            let of = Overlay::new(cfg.clone(), Some(lower_fixture(&lower_dir)), store.clone()).unwrap();
            let mut seen = Vec::new();
            for i in 0..8 {
                let path = format!("n{i}.txt");
                of.write(&path, b"x").unwrap();
                let st = of.stat(&path).unwrap().unwrap();
                let real = std::fs::metadata(upper_dir.join(&path))
                    .unwrap()
                    .modified()
                    .unwrap()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos() as i64;
                assert_eq!(st.mtime_ns, real, "{path} 的 stat mtime 必须等于真实文件 mtime");
                assert!(st.mtime_ns > crate::FIXED_STAT_EPOCH_UNIX_NS);
                seen.push(st.mtime_ns);
            }
            of.mark_ready().unwrap();
            seen
        };
        let of2 = Overlay::reopen(cfg, Some(lower_fixture(&lower_dir)), store.clone()).unwrap();
        for (i, t) in seen.iter().enumerate() {
            let path = format!("n{i}.txt");
            assert_eq!(
                of2.stat(&path).unwrap().unwrap().mtime_ns,
                *t,
                "{path} 重开后 mtime 一致（真实文件 mtime，无重发放）"
            );
        }
        // 同一路径真实修改后 mtime 前进（由文件系统保证，无需时钟）。
        std::thread::sleep(std::time::Duration::from_millis(50));
        of2.write("n0.txt", b"xx").unwrap();
        assert!(
            of2.stat("n0.txt").unwrap().unwrap().mtime_ns > seen[0],
            "真实修改后 mtime 前进"
        );
    }

    /// 并发 VFS 回调线程安全：多线程同写 initializing 缓冲，flush 后视图完整。
    #[test]
    fn concurrent_init_writes_are_thread_safe_and_fully_flushed() {
        let fx = fixture(true);
        let of = Arc::new(make(&fx, true));
        let threads = 4u64;
        let per_thread = 16u64;
        let mut handles = Vec::new();
        for t in 0..threads {
            let of = of.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..per_thread {
                    let p = format!("t{t}/f{i}.txt");
                    let (state, _) = of.write(&p, b"payload").unwrap();
                    assert_eq!(state, DedupeState::New);
                    of.stat(&p).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        of.mark_ready().unwrap();
        let id = WorktreeId(1);
        assert_eq!(fx.store.state(id).unwrap(), Some(crate::WorktreeState::Ready));
        assert!(markers(&fx).load().unwrap().blockers().is_empty());
        // flush 后全部路径可解析 upper、内容正确；ino 纯推导一致。
        for t in 0..threads {
            for i in 0..per_thread {
                let p = format!("t{t}/f{i}.txt");
                assert!(matches!(of.resolve(&p).unwrap(), Resolution::Upper { .. }));
                assert_eq!(of.read(&p).unwrap().as_deref(), Some(b"payload".as_slice()));
                assert_eq!(of.file_id(&p).unwrap(), crate::overlay_store::derive_ino(&p) as u64);
            }
        }
    }

    /// 幂等 mark_ready：重复 mark_ready 只切状态，绝不触碰既有标记
    /// （daemon watcher 的 already-ready 路径）。
    #[test]
    fn mark_ready_is_idempotent_and_never_touches_markers() {
        let fx = fixture(true);
        let of = make(&fx, true);
        of.write("a/2.txt", b"changed!").unwrap();
        assert!(of.remove("b.txt").unwrap(), "制造一条 whiteout 标记");
        of.mark_ready().unwrap();
        let state = markers(&fx).load().unwrap();
        assert_eq!(state.whites.len(), 1);
        // 模拟 watcher 二次 mark_ready
        of.mark_ready().unwrap();
        assert_eq!(
            fx.store.state(WorktreeId(1)).unwrap(),
            Some(crate::WorktreeState::Ready)
        );
        assert_eq!(markers(&fx).load().unwrap(), state, "标记树不被触碰");
    }

    // ---- M11/B110100 回归：派生元数据（哈希 ino / 内存索引 / 真实 mtime）----

    /// 同一路径重开 Overlay 后 file_id 稳定（路径哈希派生，无持久映射依赖）、
    /// list 内存合并正确（lower 索引 ∪ upper − whiteout）、whiteout 删除的
    /// 文件重开后不可见。
    #[test]
    fn derived_metadata_survives_reopen_file_id_list_whiteout() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("meta.db");
        let lower_dir = dir.path().join("lower");
        let upper_dir = dir.path().join("upper");
        let db = Db::open(&db_path).unwrap();
        let store = Arc::new(SqliteOverlayStore::new(db));
        let mut cfg = OverlayConfig::new(WorktreeId(6), &upper_dir);
        cfg.lower_root = Some(lower_dir.clone());
        cfg.dedupe_enabled = true;

        let ino_map: std::collections::HashMap<String, u64> = {
            let of = Overlay::new(cfg.clone(), Some(lower_fixture(&lower_dir)), store.clone()).unwrap();
            of.write("a/1.txt", b"ONE!").unwrap(); // upper 覆盖
            of.write("fresh.txt", b"fresh").unwrap(); // upper 新增
            of.remove("b.txt").unwrap(); // whiteout
            of.remove("a").unwrap(); // 目录 whiteout
            of.write("a/9.txt", b"nine").unwrap(); // whiteout 目录内重建 upper
            of.mark_ready().unwrap();
            ["a/1.txt", "a/9.txt", "fresh.txt", "b.txt", "exec.sh", ""]
                .into_iter()
                .map(|p| (p.to_string(), of.file_id(p).unwrap_or(ROOT_FILE_ID)))
                .collect()
        };

        // 重开（新实例 + 新 lower 索引 + 从 DB 装载 whiteouts）。
        let of2 = Overlay::reopen(cfg, Some(lower_fixture(&lower_dir)), store.clone()).unwrap();
        assert!(!of2.is_initializing().unwrap());

        // 1) file_id 稳定：路径哈希派生与实例/映射表无关。
        for (p, ino) in &ino_map {
            assert_eq!(
                of2.file_id(p).unwrap_or(ROOT_FILE_ID),
                *ino,
                "file_id must be stable across reopen for {p:?}"
            );
            if p.is_empty() {
                assert_eq!(*ino, ROOT_FILE_ID, "根目录固定 ino");
            } else {
                assert_eq!(*ino, crate::overlay_store::derive_ino(p) as u64);
            }
        }

        // 2) whiteout 删除后不可见（含目录子树）；重建的 upper 例外可见。
        assert_eq!(of2.resolve("b.txt").unwrap(), Resolution::Whiteout);
        assert!(!names(&of2, "").contains(&"b.txt".to_string()));
        assert!(matches!(of2.resolve("a").unwrap(), Resolution::Directory { has_lower: false, has_upper: true }));
        assert_eq!(names(&of2, "a"), vec!["9.txt"], "whiteout 子树隐藏，upper 重建可见");

        // 3) list 合并正确：lower（内存索引）∪ upper − whiteout，kind 正确。
        let root = of2.list("").unwrap();
        let get = |name: &str| root.iter().find(|e| e.name == name).map(|e| e.kind);
        assert_eq!(get("a"), Some(EntryKind::Directory));
        assert_eq!(get("exec.sh"), Some(EntryKind::File));
        assert_eq!(get("fresh.txt"), Some(EntryKind::File));
        assert_eq!(get("b.txt"), None, "whiteout 必须从合并视图剔除");
        let sub = of2.list("a").unwrap();
        assert_eq!(
            sub.iter().map(|e| (e.name.as_str(), e.kind)).collect::<Vec<_>>(),
            vec![("9.txt", EntryKind::File)]
        );

        // mark_ready 幂等：whiteout 标记不被清空。
        of2.mark_ready().unwrap();
        assert!(
            MarkerStore::new(upper_dir.clone())
                .load()
                .unwrap()
                .whites
                .contains("b.txt"),
            "幂等 mark_ready 不得清空 whiteout 标记"
        );
        assert_eq!(of2.resolve("b.txt").unwrap(), Resolution::Whiteout);
    }

    /// M12 回归：删除 lower 文件 → 不可见；重建 → 可见；注销 worktree 整树
    /// 删除标记（无残留）；同 id 重新注册从干净状态开始。
    #[test]
    fn delete_rebuild_unregister_leaves_no_marker_residue() {
        let dir = TempDir::new().unwrap();
        let lower_dir = dir.path().join("lower");
        let upper_dir = dir.path().join("upper");
        let db = Db::open_in_memory().unwrap();
        let store = Arc::new(SqliteOverlayStore::new(db));
        lower_fixture(&lower_dir);
        seed_template(&store);
        let mut cfg = OverlayConfig::new(WorktreeId(1), &upper_dir);
        cfg.lower_root = Some(lower_dir.clone());
        cfg.template_id = Some(TemplateId(1));

        let of = Overlay::new(cfg.clone(), Some(lower_fixture(&lower_dir)), store.clone()).unwrap();
        of.mark_ready().unwrap();

        // 删除 lower 文件与 lower 目录 → 各自标记（日志记录），视图不可见。
        assert!(of.remove("b.txt").unwrap());
        assert!(of.remove("a").unwrap());
        assert_eq!(of.resolve("b.txt").unwrap(), Resolution::Whiteout);
        assert_eq!(of.resolve("a").unwrap(), Resolution::Whiteout);
        let mstate = MarkerStore::new(upper_dir.clone()).load().unwrap();
        assert!(mstate.whites.contains("b.txt") && mstate.whites.contains("a"));

        // 重建文件 → whiteout 撤销、可见；重建目录 → upper-only（lower 子树
        // 仍被 opaque 隐藏）。
        of.write("b.txt", b"rebuilt").unwrap();
        assert_eq!(of.read("b.txt").unwrap().as_deref(), Some(b"rebuilt".as_slice()));
        assert!(matches!(of.resolve("b.txt").unwrap(), Resolution::Upper { .. }));
        std::fs::create_dir_all(upper_dir.join("a")).unwrap();
        of.write("a/new.txt", b"fresh").unwrap();
        assert!(matches!(
            of.resolve("a").unwrap(),
            Resolution::Directory { has_lower: false, has_upper: true }
        ));
        assert_eq!(names(&of, "a"), vec!["new.txt"]);

        // 注销：删行（幂等）；标记日志随 meta/ 留给 gc；同 id 重新注册时
        // 清扫残留标记（旧墓碑不复活）。
        store.unregister(WorktreeId(1)).unwrap();
        assert!(
            MarkerStore::new(upper_dir.clone()).load().unwrap().whites.contains("a"),
            "标记随 meta/ 保留给 gc（b.txt 的标记已在重建时撤销）"
        );
        assert_eq!(store.state(WorktreeId(1)).unwrap(), None);

        // 同 id 重新注册：旧墓碑不会复活（标记被清扫，视图 = upper 遗留 +
        // lower；上一世的 b.txt upper 内容仍在——upper 是数据真相，交给 gc，
        // 但绝不会出现 Whiteout 幽灵）。
        let of2 = Overlay::new(cfg, Some(lower_fixture(&lower_dir)), store.clone()).unwrap();
        assert!(matches!(of2.resolve("b.txt").unwrap(), Resolution::Upper { .. }));
        assert!(matches!(
            of2.resolve("a").unwrap(),
            Resolution::Directory { has_lower: true, has_upper: true }
        ));
        assert_eq!(of2.read("a/1.txt").unwrap().as_deref(), Some(ONE));
        of2.mark_ready().unwrap();
        assert!(matches!(
            of2.resolve("b.txt").unwrap(),
            Resolution::Upper { .. }
        ));
    }

    /// M12 回归：initializing 期删除标记缓冲在内存（M8 模式）——mark_ready
    /// 时把存活集合同步为 `.wh.` 文件并跨重开持久；ready 后文件级重建撤销
    /// 标记、目录级删除持续隐藏 lower 子树。崩溃于 mark_ready 前丢缓冲 =
    /// 被删 lower 内容重现（spec §8.3 允许，M11 同语义）。
    #[test]
    fn delete_markers_buffered_until_ready_then_persist() {
        let dir = TempDir::new().unwrap();
        let lower_dir = dir.path().join("lower");
        let upper_dir = dir.path().join("upper");
        let db_path = dir.path().join("meta.db");
        let db = Db::open(&db_path).unwrap();
        let store = Arc::new(SqliteOverlayStore::new(db));
        lower_fixture(&lower_dir);
        seed_template(&store);
        let mut cfg = OverlayConfig::new(WorktreeId(3), &upper_dir);
        cfg.lower_root = Some(lower_dir.clone());
        cfg.template_id = Some(TemplateId(1));

        let of = Overlay::new(cfg.clone(), Some(lower_fixture(&lower_dir)), store.clone()).unwrap();
        assert!(of.remove("b.txt").unwrap());
        assert!(of.remove("a").unwrap());
        // 缓冲期：视图正确（内存镜像），日志尚无记录。
        assert_eq!(of.resolve("b.txt").unwrap(), Resolution::Whiteout);
        assert!(!MarkerStore::new(upper_dir.clone()).load().unwrap().whites.contains("b.txt"));

        // mark_ready：存活集合写成快照。
        of.mark_ready().unwrap();
        {
            let mstate = MarkerStore::new(upper_dir.clone()).load().unwrap();
            assert!(mstate.whites.contains("b.txt") && mstate.whites.contains("a"));
        }
        drop(of);

        // 重开：标记从树装载，语义持久。
        let of2 = Overlay::reopen(cfg, Some(lower_fixture(&lower_dir)), store.clone()).unwrap();
        assert_eq!(of2.resolve("b.txt").unwrap(), Resolution::Whiteout);
        assert_eq!(of2.resolve("a").unwrap(), Resolution::Whiteout);
        assert_eq!(of2.read("b.txt").unwrap(), None);
        // 文件级重建撤销标记；目录级删除持续（重建后 upper-only）。
        let (_, _) = of2.write("b.txt", b"back").unwrap();
        assert!(matches!(of2.resolve("b.txt").unwrap(), Resolution::Upper { .. }));
        std::fs::create_dir_all(upper_dir.join("a")).unwrap();
        let (_, _) = of2.write("a/x.txt", b"x").unwrap();
        assert!(matches!(
            of2.resolve("a").unwrap(),
            Resolution::Directory { has_lower: false, has_upper: true }
        ));
        assert_eq!(names(&of2, "a"), vec!["x.txt"]);
        // 重建撤销的标记从日志删除；目录标记持续。
        {
            let mstate = MarkerStore::new(upper_dir.clone()).load().unwrap();
            assert!(!mstate.whites.contains("b.txt"));
            assert!(mstate.whites.contains("a"));
        }
    }

    // ---- M14 评审 R1 直测（upper 负存在缓存） ----

    /// P2 评审附注 1：写后立即可解析——先让目标路径进负缓存，写成功失效
    /// 后 stat 必须立刻真解析（无陈旧负条目）。
    #[test]
    fn negative_upper_cache_cleared_by_write_then_stat_resolves() {
        let fx = fixture(true);
        let of = make_ready(&fx);
        assert!(of.stat("n.txt").unwrap().is_none());
        of.write("n.txt", b"hello").unwrap();
        assert!(
            of.stat("n.txt").unwrap().is_some(),
            "stale negative entry must not hide a just-written upper file"
        );
    }

    /// P2-3：probe_upper 只把"确实不存在"（raw_os_error 2/3）登记为负；
    /// 其他错误（如非法 NT 名的 ERROR_INVALID_NAME）回收登记不缓存；
    /// 正结果同样不缓存。
    #[test]
    fn probe_upper_registers_only_not_found_errors() {
        let fx = fixture(true);
        let of = make_ready(&fx);
        // 不存在 → os error 2 → 登记负缓存。
        assert!(of.stat("missing.txt").unwrap().is_none());
        assert!(of.upper_neg.lock().contains("missing.txt"));
        // 非法 NT 名 → ERROR_INVALID_NAME（123，非 2/3）→ 登记被回收。
        let bad = fx.upper_dir.join("bad<name");
        assert!(of.probe_upper("bad<name", &bad).is_none());
        assert!(!of.upper_neg.lock().contains("bad<name"));
        // 已存在 → 正结果不登记。
        std::fs::write(fx.upper_dir.join("exists.txt"), b"x").unwrap();
        of.note_upper_mutation();
        assert!(
            of.probe_upper("exists.txt", &fx.upper_dir.join("exists.txt"))
                .is_some()
        );
        assert!(!of.upper_neg.lock().contains("exists.txt"));
    }

    struct FailingReader;

    impl std::io::Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("reader boom"))
        }
    }

    /// P2-2：写路径错误出口（staged reader 失败）前 create_dir_all 已物理
    /// 创建 upper 父目录——失效后父目录必须立即可见（stat 与物理状态一致）。
    #[test]
    fn write_error_keeps_upper_parent_visible() {
        let fx = fixture(true);
        let of = make_ready(&fx);
        // "d" 先进负缓存。
        assert!(of.stat("d").unwrap().is_none());
        let mut r = FailingReader;
        assert!(of.write_from("d/x.txt", &mut r).is_err());
        // 错误出口已失效：upper/d 已被 create_dir_all 创建，必须真探测可见。
        let st = of.stat("d").unwrap();
        assert!(st.is_some(), "upper parent dir must be visible after failed write");
        assert_eq!(st.unwrap().mode & 0o170000, 0o040000);
    }

    // ---- 原子 copy-up / 有界负缓存回归 ----

    /// copy_up 经同目录临时文件原子替换：内容正确、可解析为 Upper，整棵
    /// upper 零 `.wtfs-tmp*` 残留（成功路径临时文件必须经 rename 消费）。
    #[test]
    fn copy_up_materializes_atomically_without_temp_residue() {
        let fx = fixture(true);
        let of = make_ready(&fx);
        let p = of.copy_up("a/2.txt").unwrap().unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), TWO);
        assert!(fx.upper_dir.join("a/2.txt").is_file());
        assert!(matches!(of.resolve("a/2.txt").unwrap(), Resolution::Upper { .. }));

        let mut temp_names = Vec::new();
        let mut stack = vec![fx.upper_dir.clone()];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).unwrap().flatten() {
                if entry.path().is_dir() {
                    stack.push(entry.path());
                } else if entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX) {
                    temp_names.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
        assert!(temp_names.is_empty(), "copy_up 成功后零临时残留");
    }

    /// 负存在缓存有界：写入超过容量的条目后长度恒等于容量，最久未用条目
    /// 先被逐出。
    #[test]
    fn upper_neg_cache_is_bounded() {
        let fx = fixture(true);
        let of = make_ready(&fx);
        let mut neg = of.upper_neg.lock();
        for i in 0..(UPPER_NEG_CACHE_CAP + 1_000) {
            let _ = neg.put(format!("churn{i}.txt"), ());
        }
        assert_eq!(neg.len(), UPPER_NEG_CACHE_CAP, "超容必须逐出最久未用条目");
        assert!(!neg.contains("churn0.txt"), "最久未用条目先逐出");
        assert!(neg.contains(&format!("churn{}.txt", UPPER_NEG_CACHE_CAP + 999)));
    }

    /// 失效粒度：单文件写入/删除精确失效该路径及其祖先目录键（无关负条目
    /// 保留）；目录级删除整表清空。
    #[test]
    fn upper_neg_precise_invalidation_for_file_ops_blanket_for_dir_removal() {
        let fx = fixture(true);
        let of = make_ready(&fx);
        // 预热负缓存：d、d/x.txt、e.txt 均确证不存在。
        assert!(of.stat("d").unwrap().is_none());
        assert!(of.stat("d/x.txt").unwrap().is_none());
        assert!(of.stat("e.txt").unwrap().is_none());
        assert!(of.upper_neg.lock().contains("d"));
        assert!(of.upper_neg.lock().contains("d/x.txt"));

        // 单文件写入：精确失效 rel + 祖先，无关条目保留。
        of.write("d/x.txt", b"payload").unwrap();
        {
            let neg = of.upper_neg.lock();
            assert!(!neg.contains("d/x.txt"));
            assert!(!neg.contains("d"), "新建文件的父目录已真实存在");
            assert!(neg.contains("e.txt"), "无关负条目必须保留");
        }
        assert_eq!(of.read("d/x.txt").unwrap().as_deref(), Some(b"payload".as_slice()));

        // 单文件删除：无关条目继续保留。
        assert!(of.remove("d/x.txt").unwrap());
        assert!(of.upper_neg.lock().contains("e.txt"));

        // 目录级删除：整表清空。
        of.write("d/y.txt", b"payload").unwrap();
        assert!(of.remove("d").unwrap());
        assert_eq!(of.upper_neg.lock().len(), 0, "目录级删除整表失效");
    }
}
