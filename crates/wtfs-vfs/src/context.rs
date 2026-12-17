//! WinFSP [`FileSystemContext`] 实现：M0 dedupe-only 的目录挂载
//! `<repo>/.tower/worktrees`（spec §4.1/§6.3/§6.5）。
//!
//! 路由：`\` = 挂载根（枚举已注册 worktree）；`\wt-N\...` = 对应
//! [`Overlay`] 内的 repo 相对路径。未注册首组件只有在"创建目录"
//! （`git worktree add` 先 `mkdir`）时经 [`VfsRegistry::auto_register`]
//! 接入，其余一律不存在。
//!
//! initializing 门控（spec §6.3）：worktree 处于 `Initializing` 时，
//! **除 worktree 根目录外的所有按名查找**（security/open/get_file_info/
//! read）都报不存在——`git worktree add` 的"目录必须为空"检查因此通过；
//! 写入/创建路径不受影响，照常进 overlay。
//!
//! 写路径（spec §6.3/§16.2 折衷）：
//!
//! * `Initializing`（checkout 流）：内容先暂存（内存，>32MiB 溢写
//!   `.wtfs-tmp-w-*` 隐藏文件），暂存期流式算好 blake3。Git 在 close 前
//!   `fstat`，[`FileContext`] 投影最终 stat——内容与模板一致时报固定 stat
//!   （与 ready 后 lower 一致，index 对齐），否则报当下时间（M11：终裁后
//!   upper 以真实 mtime 呈现）。cleanup/flush
//!   时经 [`wtfs_core::Overlay::finish_staged`] 直接终裁（M9/B090100 零拷贝：
//!   一致 → 丢弃暂存回落 lower，零 upper 文件、零 fsync、零临时副本；不同 →
//!   溢写同卷改名 / 内存经临时文件原子改名 upper，恰好一次 fsync）。判定
//!   逻辑全部复用 M2 合并实现（含祖先 whiteout 守护）。暂存句柄 flush
//!   终裁后继续写：句柄记忆 `flushed_once`，后续写状态走就地打开（在
//!   已终裁内容上追加/覆写），不重建空暂存把前段内容截没。
//! * `Ready`（worker 编辑流）：首次写 copy-up 后直接对 upper 物理 pwrite
//!   （POSIX 可见性）；cleanup 时同样 post-hoc 经 `write_from` 比对回收。
//! * 覆写打开语义（B060100）：`CREATE_ALWAYS`/`TRUNCATE_EXISTING` 有两条
//!   真实路径，都保证最终 EOF 恒等于新内容：
//!   ① 真覆写 disposition（`FILE_OVERWRITE_IF`/`FILE_OVERWRITE`/
//!   `FILE_SUPERSEDE`，git 等）：WinFSP 用户态命中已有文件时只调
//!   [`FileSystemContext::open`]（`CreateOptions` 高 8 位携带 disposition），
//!   [`FileSystemContext::overwrite`] 由内核 best-effort 补发、可能不达，
//!   因此 `open` 打 `truncate_open` 标记：首次写状态建立时 `set_len(0)`
//!   （Lower 目标跳过 copy-up），零写入句柄在 cleanup 兜底清空。
//!   ② Rust std ≥1.7x 对 `CREATE_ALWAYS` 的模拟（rust-lang/rust#115745：
//!   `OPEN_ALWAYS`（=`FILE_OPEN_IF`）+ `FileAllocationInfo(0)` 手动清空）：
//!   [`FileSystemContext::set_file_size`] 对分配大小收缩按 NT 语义截断
//!   EOF（增长/持平仍是预占提示，不改变 EOF）。
//! * 新建零写入关闭（B100100）：`create`（CREATE_NEW，git checkout 的
//!   O_CREAT|O_EXCL 零字节 blob）在回调内经
//!   [`wtfs_core::Overlay::prepare_created_file`] 当场保证路径可解析
//!   （whiteout 撤销 / 空 upper 占位）——WinFSP 在 create 后对路径按名
//!   查询，不解析则零字节文件"刚写入即消失"，git 报
//!   "unable to stat just-written file"；零写入 close 再经
//!   [`wtfs_core::Overlay::finish_staged`] 补终裁（NT 语义 = 文件存在
//!   EOF 0；一致空 blob 回落 lower，零 upper/零 fsync）。
//! * mmap 等旁路写入：cleanup 携带 `FspCleanupSetLastWriteTime` 且非
//!   delete 时，upper 物理文件存在则刷新真实 mtime（stat 推导口径保持
//!   与真实修改一致）。
//! * 任何一步失败保留 upper 已写内容（正确性优先，spec §6.3.6）；暂存
//!   终裁失败时溢写内容原样保留到 upper，保底不丢用户数据。
//!
//! 并发：回调以 `&self` 并发进入（FineGuard 多线程）；文件级状态在
//! [`FileContext`] 内用 `parking_lot::Mutex` 串行化（无毒锁——错误路径
//! 不会让 cleanup/Drop 丢数据或泄漏溢写文件）；overlay 元数据由 core 的
//! SQLite/锁保护。同一路径多句柄并发写不在 M0 保证范围（checkout 是
//! 顺序逐文件写）。

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::SystemTime;

use parking_lot::{Mutex, MutexGuard};
use wtfs_core::{FileAttributes, Stat, profiling::{Metric, Span}};
use winfsp::FspError;
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileSecurity, FileInfo, FileSystemContext, OpenFileInfo,
    VolumeInfo, WideNameInfo,
};
use winfsp::U16CStr;

use crate::backend::{ViewBackend, ViewResolution, ViewStaged};
use crate::notify::NotifyHub;
use crate::registry::{VfsRegistry, worktree_ino};
use crate::security::{fixed_security_descriptor, fixed_security_descriptor_len};
use crate::win::{
    FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME,
    FILE_ACTION_RENAMED_OLD_NAME, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE,
    allocation_size, err_access_denied, err_collision, err_dir_not_empty,
    err_invalid_name, err_invalid_parameter, err_is_directory, err_no_more_files,
    err_not_a_directory, err_not_found, filetime_from_unix_ns, fsp_err, is_overwrite_disposition,
    mount_path, split_first_component,
};

/// 暂存溢写阈值：超过后暂存内容落到 upper 目录内的 `.wtfs-tmp-w-*`
/// 隐藏文件（core 对该前缀隐藏/拒绝写，视为临时文件）。
pub(crate) const STAGE_SPILL_BYTES: usize = 32 * 1024 * 1024;

/// 挂载根的稳定 ino。
const MOUNT_ROOT_INO: u64 = 1;

/// 暂存溢写文件序号（同进程唯一）。
static SPILL_SEQ: AtomicU64 = AtomicU64::new(0);

/// 路由结果。
enum Route {
    /// 挂载根 `\`。
    Root,
    /// 已注册 worktree + repo 相对路径（`""` = worktree 根）。
    Worktree {
        name: String,
        backend: ViewBackend,
        rel: String,
    },
    /// 未注册首组件。
    Unknown { name: String },
}

/// VFS 文件系统上下文（挂载一份）。
pub struct WtfsContext {
    registry: Arc<VfsRegistry>,
    notify: NotifyHub,
}

impl WtfsContext {
    pub fn new(registry: Arc<VfsRegistry>) -> Self {
        Self {
            registry,
            notify: NotifyHub::new(),
        }
    }

    pub fn registry(&self) -> &Arc<VfsRegistry> {
        &self.registry
    }

    pub fn notify_hub(&self) -> &NotifyHub {
        &self.notify
    }

    fn route(&self, file_name: &U16CStr) -> Result<Route, FspError> {
        let Some((name, rel)) = split_first_component(file_name) else {
            return Ok(Route::Root);
        };
        match self.registry.lookup_backend(&name) {
            Some((canonical, backend)) => {
                if !rel.is_empty() {
                    wtfs_core::validate_relative_path(&rel).map_err(|_| err_invalid_name())?;
                }
                Ok(Route::Worktree {
                    name: canonical,
                    backend,
                    rel,
                })
            }
            None => Ok(Route::Unknown { name }),
        }
    }

    /// 通知事件（挂载内绝对路径）；同时给父目录补一条内容变化。
    fn notify_change(&self, worktree: &str, rel: &str, action: u32) {
        self.notify.push(&mount_path(worktree, rel), action);
        if let Some((parent, _)) = rel.rsplit_once('/') {
            self.notify.push(&mount_path(worktree, parent), FILE_ACTION_MODIFIED);
        } else if !rel.is_empty() {
            self.notify.push(&mount_path(worktree, ""), FILE_ACTION_MODIFIED);
        }
    }

    /// 挂载根的 stat（固定目录值；dev = 配置的卷序列号）。
    fn mount_root_stat(&self) -> Stat {
        Stat {
            dev: u64::from(self.registry.config().volume_serial),
            ino: MOUNT_ROOT_INO,
            mode: 0o040755,
            size: 0,
            mtime_ns: wtfs_core::FIXED_STAT_EPOCH_UNIX_NS,
            ctime_ns: wtfs_core::FIXED_STAT_EPOCH_UNIX_NS,
        }
    }
}

/// 打开句柄的写状态。
enum WriteState {
    /// initializing 暂存写：内容在内存/溢写文件，cleanup/flush 终裁。
    Staged(StagedWrite),
    /// ready 就地写：copy-up 后直接对 upper 物理 pwrite。
    InPlace { file: File, size: u64 },
}

struct StagedWrite {
    mem: Vec<u8>,
    spill: Option<Spill>,
    size: u64,
    hasher: blake3::Hasher,
    /// `true` = 增量哈希有效（全程 append）；乱序写后需整段重算。
    hasher_valid: bool,
}

struct Spill {
    path: std::path::PathBuf,
    file: File,
}

/// 打开的文件/目录句柄（WinFSP FileContext）。
pub struct FileContext {
    /// 所属挂载的注册表（句柄计数/活跃跟踪；挂载根句柄同样入账）。
    registry: Option<Arc<VfsRegistry>>,
    /// worktree 名；`None` = 挂载根。
    route_name: Option<String>,
    backend: Option<ViewBackend>,
    /// 视图内相对路径（挂载根/worktree 根为 `""`）；持句柄 rename 成功后
    /// 同步更新到新路径，后续读写下落在新名上。
    rel: Mutex<String>,
    is_dir: bool,
    dir_buffer: DirBuffer,
    write: Mutex<Option<WriteState>>,
    delete_pending: AtomicBool,
    /// 覆写类 disposition 打开（CREATE_ALWAYS/TRUNCATE_EXISTING，B060100）：
    /// EOF 必须收缩到新内容——首次写状态建立时清空；零写入句柄 cleanup 兜底。
    truncate_open: AtomicBool,
    /// `create` 回调新建的文件句柄（B100100）：零写入关闭也必须物化空文件
    /// （NT 语义 CREATE_NEW + close = 文件存在 EOF 0；git checkout 的
    /// O_CREAT|O_EXCL 零字节 blob 路径依赖此兜底）；delete-on-close 时
    /// 撤销 create 当场留下的占位/whiteout 撤销（B100100 R2）。
    created_new: AtomicBool,
    /// flush 已终裁过暂存：同句柄续写走已终裁内容的就地打开
    /// （ensure_write_state 分支），不得重建 size = 0 的空暂存。
    flushed_once: AtomicBool,
    /// [`VfsRegistry::on_handle_open`] 已入账标志（Drop 幂等出账防双减）。
    handle_counted: AtomicBool,
}

impl Drop for FileContext {
    fn drop(&mut self) {
        // best-effort：句柄异常路径下清理溢写文件（正常流程 cleanup 已终裁）。
        // parking_lot 无毒锁：异常路径不会让这里静默丢数据。
        if let Some(mut slot) = self.write.try_lock() {
            if let Some(WriteState::Staged(staged)) = slot.take() {
                discard_staged(staged);
            }
        }
        // 句柄计数出账（幂等标志防双减）。
        if self.handle_counted.swap(false, Ordering::SeqCst) {
            if let Some(registry) = &self.registry {
                registry.on_handle_close();
            }
        }
    }
}

fn discard_staged(staged: StagedWrite) {
    if let Some(spill) = staged.spill {
        drop(spill.file);
        let _ = std::fs::remove_file(&spill.path);
    }
}

impl FileContext {
    fn dir(
        registry: Option<Arc<VfsRegistry>>,
        route_name: Option<String>,
        backend: Option<ViewBackend>,
        rel: String,
    ) -> Self {
        let ctx = Self {
            registry,
            route_name,
            backend,
            rel: Mutex::new(rel),
            is_dir: true,
            dir_buffer: DirBuffer::new(),
            write: Mutex::new(None),
            delete_pending: AtomicBool::new(false),
            truncate_open: AtomicBool::new(false),
            created_new: AtomicBool::new(false),
            flushed_once: AtomicBool::new(false),
            handle_counted: AtomicBool::new(false),
        };
        ctx.count_handle_open();
        ctx
    }

    fn file(
        registry: Option<Arc<VfsRegistry>>,
        route_name: Option<String>,
        backend: ViewBackend,
        rel: String,
    ) -> Self {
        let ctx = Self {
            registry,
            route_name,
            backend: Some(backend),
            rel: Mutex::new(rel),
            is_dir: false,
            dir_buffer: DirBuffer::new(),
            write: Mutex::new(None),
            delete_pending: AtomicBool::new(false),
            truncate_open: AtomicBool::new(false),
            created_new: AtomicBool::new(false),
            flushed_once: AtomicBool::new(false),
            handle_counted: AtomicBool::new(false),
        };
        ctx.count_handle_open();
        ctx
    }

    /// 句柄计数入账（创建路径统一入口；Drop 按幂等标志出账）。
    fn count_handle_open(&self) {
        if let Some(registry) = &self.registry {
            registry.on_handle_open();
            self.handle_counted.store(true, Ordering::SeqCst);
        }
    }

    /// 在 `upper_abs(rel)` 建立全新空 upper 文件的写状态（新建/whiteout 重建/
    /// 覆写跳过 copy-up 共用；P1-1 祖先 whiteout 时同样按新文件落 upper）。
    fn open_fresh_upper(
        backend: &ViewBackend,
        rel: &str,
    ) -> Result<WriteState, FspError> {
        let path = backend.upper_abs(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(FspError::from)?;
        }
        // P2-2：create_dir_all 之后任何出口（含 open_rw_create 失败）都已
        // 物理建过 upper 祖先目录——失效一次覆盖所有出口。
        backend.note_upper_mutation(rel);
        let file = open_rw_create(&path)?;
        backend.record_upper_write();
        Ok(WriteState::InPlace { file, size: 0 })
    }

    /// 句柄视角的当前 EOF：写状态优先；覆写类打开（尚未写入）按 0 报告
    /// （CREATE_ALWAYS 打开即清空，物理收缩随首次写/cleanup 落地）。
    fn current_eof(&self) -> Result<u64, FspError> {
        {
            let slot = self.write.lock();
            match slot.as_ref() {
                Some(WriteState::Staged(staged)) => return Ok(staged.size),
                Some(WriteState::InPlace { size, .. }) => return Ok(*size),
                None => {}
            }
        }
        if self.truncate_open.load(Ordering::SeqCst) {
            return Ok(0);
        }
        let backend = self.backend.as_ref().ok_or_else(err_access_denied)?;
        Ok(backend
            .stat(&self.rel.lock())
            .map_err(fsp_err)?
            .map(|st| st.size)
            .unwrap_or(0))
    }

    /// 首次写操作时建立写状态（spec §6.5 copy-up / §16.2 暂存策略）。
    ///
    /// flush 已终裁过暂存的句柄（`flushed_once`）不再重建空暂存：在已终裁
    /// 内容上以就地写打开（upper 命中直开；一致内容被回收回 lower 时
    /// copy-up 物化等价内容），前段内容得以保留。
    fn ensure_write_state(&self) -> Result<MutexGuard<'_, Option<WriteState>>, FspError> {
        let backend = self.backend.as_ref().ok_or_else(err_access_denied)?;
        let mut slot = self.write.lock();
        if slot.is_none() {
            let rel = self.rel.lock().clone();
            let flushed = self.flushed_once.load(Ordering::SeqCst);
            let initializing = !flushed && backend.is_initializing().map_err(fsp_err)?;
            *slot = Some(if initializing {
                // 暂存写从空内容开始：覆写打开语义天然成立（终裁整段替换）。
                WriteState::Staged(StagedWrite {
                    mem: Vec::new(),
                    spill: None,
                    size: 0,
                    hasher: blake3::Hasher::new(),
                    hasher_valid: true,
                })
            } else {
                // 就地打开（flush 后续写 / ready 编辑流共用）：upper 优先；
                // 覆写类 disposition（CREATE_ALWAYS 等，B060100）EOF 收缩到
                // 新内容——upper 直接清空；lower 跳过 copy-up（内容将被整体
                // 替换），终裁 write_from 的 dedupe 比对语义不变。
                let truncate = self.truncate_open.load(Ordering::SeqCst);
                match backend.resolve(&rel).map_err(fsp_err)? {
                    ViewResolution::Upper { path } => {
                        let mut size = std::fs::metadata(&path).map_err(FspError::from)?.len();
                        let mut file = open_rw(&path)?;
                        if truncate {
                            file.set_len(0).map_err(FspError::from)?;
                            file.seek(SeekFrom::Start(0)).map_err(FspError::from)?;
                            size = 0;
                        }
                        WriteState::InPlace { file, size }
                    }
                    ViewResolution::Lower if truncate => {
                        Self::open_fresh_upper(backend, &rel)?
                    }
                    ViewResolution::Lower => {
                        // copy-up（B1：模板复制 / C：manifest hydrate）；被
                        // 祖先 whiteout 挡住（P1-1）时按新文件落 upper。
                        let copied = backend.copy_up(&rel).map_err(fsp_err)?;
                        let path = copied.unwrap_or_else(|| backend.upper_abs(&rel));
                        let size = std::fs::metadata(&path)
                            .map(|m| m.len())
                            .unwrap_or(0);
                        let file = open_rw_create(&path)?;
                        // P2-1：copy_up 返回 None（copy_up 内二次 resolve 时并发
                        // remove 已记 whiteout，不再触碰缓存）时，本次
                        // open_rw_create 仍是 upper 物理创建——必须失效负缓存，
                        // 防并发竞态留下持久陈旧负条目。重复失效无害。
                        backend.note_upper_mutation(&rel);
                        WriteState::InPlace { file, size }
                    }
                    ViewResolution::Whiteout | ViewResolution::NotFound => {
                        Self::open_fresh_upper(backend, &rel)?
                    }
                    ViewResolution::Directory => return Err(err_is_directory()),
                }
            });
            // 覆写截断语义已在写状态建立时落地；清标记，防已写过且已终裁的
            // 句柄在 cleanup 零写入兜底中被空内容覆写。
            self.truncate_open.store(false, Ordering::SeqCst);
        }
        Ok(slot)
    }

    /// 暂存内容哈希（增量有效用增量；否则整段重算）。溢写读取失败返回 IO 错误
    /// （终裁路径据此报错，投影 stat 路径按 `.ok()` 降级为不匹配）。
    fn staged_hash(staged: &StagedWrite) -> std::io::Result<wtfs_core::FileHash> {
        if staged.hasher_valid {
            return Ok(wtfs_core::FileHash(
                *staged.hasher.clone().finalize().as_bytes(),
            ));
        }
        match &staged.spill {
            Some(spill) => match wtfs_core::hash_file(&spill.path) {
                Ok((h, _)) => Ok(h),
                Err(wtfs_core::Error::Io(e)) => Err(e),
                Err(other) => Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    other.to_string(),
                )),
            },
            None => Ok(wtfs_core::hash_bytes(&staged.mem)),
        }
    }

    /// 投影 stat（暂存句柄的 get_file_info，M11）：内容与 lower 一致 → 固定
    /// lower stat（index 对齐），否则报当下时间。逻辑在后端实现
    /// （B1 对模板 blake3；C 无暂存流，不可达）。
    fn projected_stat(&self, backend: &ViewBackend, staged: &StagedWrite) -> Result<Stat, FspError> {
        let hash = if staged.hasher_valid {
            Some(wtfs_core::FileHash(*staged.hasher.clone().finalize().as_bytes()))
        } else {
            // 乱序写后哈希失效：与 B1 的 `.ok()` 降级口径一致（投影按不匹配）。
            None
        };
        backend
            .projected_staged_stat(&self.rel.lock(), staged.size, hash)
            .map_err(fsp_err)
    }

    /// cleanup/flush 终裁：暂存内容经 [`ViewBackend::finish_staged`] 判定
    /// dedupe（M9/B090100 零拷贝：一致 → 丢弃暂存回落 lower，零 upper/零
    /// fsync；不同/新 → 溢写改名 / 内存直写 upper + 恰好一次 fsync）；
    /// 就地写（ready 编辑流）保持 [`ViewBackend::write_from`] post-hoc 比对。
    /// 失败时保留 upper 已写内容（全量 copy 兜底）。暂存被终裁后置
    /// `flushed_once`，同句柄续写不再重建空暂存。
    fn finalize_write(&self) -> Result<(), FspError> {
        let backend = self.backend.clone().ok_or_else(err_access_denied)?;
        let rel = self.rel.lock().clone();
        let mut slot = self.write.lock();
        let Some(state) = slot.take() else {
            return Ok(());
        };
        match state {
            WriteState::Staged(staged) => {
                self.flushed_once.store(true, Ordering::SeqCst);
                Self::finalize_staged(&backend, &rel, staged)
            }
            WriteState::InPlace { file, size: _ } => {
                // 关句柄再重开：Windows 上 rename 覆盖打开中的文件会失败。
                drop(file);
                let path = backend.upper_abs(&rel);
                match File::open(&path) {
                    // upper 已被旁路删除：视为无内容可终裁。
                    Err(_) => Ok(()),
                    Ok(mut f) => backend.write_from(&rel, &mut f).map(|_| ()).map_err(fsp_err),
                }
            }
        }
    }

    /// 暂存终裁（M9/B090100）：暂存期算好的哈希/长度直接交
    /// [`ViewBackend::finish_staged`]，不再把内容重写进临时副本。溢写句柄先关
    /// （Windows rename 前置条件）；成功时清理溢写文件；失败时先把溢写内容
    /// 原子移到（或复制到）upper 目标路径保底保留用户数据，再清理临时文件，
    /// upper 既有内容不受影响。
    fn finalize_staged(
        backend: &ViewBackend,
        rel: &str,
        staged: StagedWrite,
    ) -> Result<(), FspError> {
        let hash = Self::staged_hash(&staged).map_err(FspError::from)?;
        let size = staged.size;
        let StagedWrite { mem, spill, .. } = staged;
        let spill_path = spill.as_ref().map(|s| s.path.clone());
        drop(spill);
        let content = match spill_path.as_deref() {
            Some(path) => ViewStaged::Spill(path),
            None => ViewStaged::Memory(mem.as_slice()),
        };
        match backend
            .finish_staged(rel, hash, size, content)
            .map(|_| ())
            .map_err(fsp_err)
        {
            Ok(()) => {
                if let Some(path) = &spill_path {
                    let _ = std::fs::remove_file(path);
                }
                Ok(())
            }
            Err(e) => {
                if let Some(path) = &spill_path {
                    preserve_staged_spill(backend, rel, path);
                    // 改名成功时文件已不在原位；复制成功时移除源副本。
                    let _ = std::fs::remove_file(path);
                }
                Err(e)
            }
        }
    }

    /// 将内存暂存溢写到 upper 目录内的隐藏临时文件（`.wtfs-tmp-w-*`）。
    fn spill_memory_to_disk(
        backend: &ViewBackend,
        rel: &str,
        mem: Vec<u8>,
    ) -> Result<Spill, FspError> {
        let dir = backend.upper_abs(rel);
        let parent = dir
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| backend.upper_abs(""));
        std::fs::create_dir_all(&parent).map_err(FspError::from)?;
        let path = parent.join(format!(
            ".wtfs-tmp-w-{}-{}",
            std::process::id(),
            SPILL_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(FspError::from)?;
        file.write_all(&mem).map_err(FspError::from)?;
        Ok(Spill { path, file })
    }

    /// 读句柄当前内容（暂存 → 内存/溢写；就地/只读 → 后端解析的源文件）。
    fn read_into(&self, buffer: &mut [u8], offset: u64) -> Result<u32, FspError> {
        if self.is_dir {
            return Err(err_access_denied());
        }
        {
            let mut slot = self.write.lock();
            if let Some(WriteState::Staged(staged)) = slot.as_mut() {
                if offset >= staged.size {
                    return Ok(0);
                }
                let end = (offset + buffer.len() as u64).min(staged.size);
                let len = (end - offset) as usize;
                match &mut staged.spill {
                    Some(spill) => {
                        spill.file.seek(SeekFrom::Start(offset)).map_err(FspError::from)?;
                        spill.file.read_exact(&mut buffer[..len]).map_err(FspError::from)?;
                    }
                    None => {
                        buffer[..len].copy_from_slice(&staged.mem[offset as usize..end as usize]);
                    }
                }
                return Ok(len as u32);
            }
        }
        let backend = self.backend.as_ref().ok_or_else(err_access_denied)?;
        let Some(source) = backend.source_path(&self.rel.lock()).map_err(fsp_err)? else {
            return Err(err_not_found());
        };
        let md = std::fs::metadata(&source).map_err(FspError::from)?;
        if offset >= md.len() {
            return Ok(0);
        }
        let end = (offset + buffer.len() as u64).min(md.len());
        let len = (end - offset) as usize;
        let mut file = File::open(&source).map_err(FspError::from)?;
        file.seek(SeekFrom::Start(offset)).map_err(FspError::from)?;
        file.read_exact(&mut buffer[..len]).map_err(FspError::from)?;
        Ok(len as u32)
    }

    /// 句柄 stat：暂存 → 投影；其余 → 后端逻辑 stat。
    fn handle_stat(&self) -> Result<Stat, FspError> {
        let backend = self.backend.as_ref().ok_or_else(err_access_denied)?;
        {
            let slot = self.write.lock();
            if let Some(WriteState::Staged(staged)) = slot.as_ref() {
                return self.projected_stat(backend, staged);
            }
        }
        backend
            .stat(&self.rel.lock())
            .map_err(fsp_err)?
            .ok_or_else(err_not_found)
    }
}

/// 暂存终裁失败的兜底：把溢写文件原子移到（失败再复制到）`upper_abs(rel)`，
/// 保底保留用户数据；成功与否都只告警，不掩盖原终裁错误。
fn preserve_staged_spill(backend: &ViewBackend, rel: &str, spill_path: &std::path::Path) {
    let dest = backend.upper_abs(rel);
    if dest == spill_path {
        return;
    }
    if let Some(parent) = dest.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!(rel = %rel, error = %e, "spill preserve: create parent dir failed");
            return;
        }
    }
    let preserved = std::fs::rename(spill_path, &dest)
        .or_else(|_| std::fs::copy(spill_path, &dest).map(|_| ()));
    if let Err(e) = preserved {
        tracing::warn!(rel = %rel, error = %e, "failed to preserve staged spill content");
    }
}

fn open_rw(path: &std::path::Path) -> Result<File, FspError> {
    OpenOptions::new().read(true).write(true).open(path).map_err(FspError::from)
}

fn open_rw_create(path: &std::path::Path) -> Result<File, FspError> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(FspError::from)
}

/// [`Stat`] → WinFSP [`FileInfo`]（时间戳映射：mtime=写/访问，ctime=创建/变更）。
fn fill_file_info(info: &mut FileInfo, st: &Stat) {
    info.file_attributes = wtfs_core::attributes_for(st).bits();
    info.reparse_tag = 0;
    info.allocation_size = allocation_size(st.size);
    info.file_size = st.size;
    info.creation_time = filetime_from_unix_ns(st.ctime_ns);
    info.last_access_time = filetime_from_unix_ns(st.mtime_ns);
    info.last_write_time = filetime_from_unix_ns(st.mtime_ns);
    info.change_time = filetime_from_unix_ns(st.ctime_ns);
    info.index_number = st.ino;
    info.hard_links = 0;
    info.ea_size = 0;
}

/// 大小写不敏感的 `*`/`?` 通配符匹配（read_directory pattern 兜底；
/// WinFSP 默认不传 pattern）。
pub(crate) fn wildcard_match(pattern: &str, name: &str) -> bool {
    let (p, n) = (pattern.to_ascii_lowercase(), name.to_ascii_lowercase());
    fn inner(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => (0..=n.len()).any(|skip| inner(&p[1..], &n[skip..])),
            (Some(b'?'), Some(_)) => inner(&p[1..], &n[1..]),
            (Some(&c), Some(&d)) => c == d && inner(&p[1..], &n[1..]),
            _ => false,
        }
    }
    inner(p.as_bytes(), n.as_bytes())
}

/// FILETIME → Unix ns（set_basic_info 回写）。
fn unix_ns_from_filetime(ft: u64) -> i64 {
    (ft as i64 - crate::win::UNIX_TO_FILETIME_TICKS).saturating_mul(100)
}

fn fill_dir_stat(info: &mut FileInfo, base: &Stat) {
    info.file_attributes = FileAttributes::DIRECTORY.bits();
    info.reparse_tag = 0;
    info.file_size = 0;
    info.allocation_size = 0;
    let ft = filetime_from_unix_ns(base.mtime_ns);
    info.creation_time = ft;
    info.last_write_time = ft;
    info.change_time = ft;
    info.last_access_time = ft;
    info.index_number = base.ino;
    info.hard_links = 0;
    info.ea_size = 0;
}

impl FileSystemContext for WtfsContext {
    type FileContext = FileContext;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        let span = Span::start();
        let out = (|| {
            let sd = fixed_security_descriptor().ok_or_else(err_invalid_parameter)?;
            let sd_len = fixed_security_descriptor_len();
            let attributes = match self.route(file_name)? {
                Route::Root => FileAttributes::DIRECTORY,
                Route::Unknown { .. } => return Err(err_not_found()),
                Route::Worktree { backend, rel, .. } => {
                    match backend.stat(&rel).map_err(fsp_err)? {
                        Some(st) => wtfs_core::attributes_for(&st),
                        None => return Err(err_not_found()),
                    }
                }
            };
            if let Some(buf) = security_descriptor {
                copy_sd(sd, buf)?;
            }
            Ok(FileSecurity {
                reparse: false,
                sz_security_descriptor: sd_len,
                attributes: attributes.bits(),
            })
        })();
        span.done_with_path(Metric::CbGetSecurityByName, || {
            file_name.to_string().unwrap_or_default()
        });
        out
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext, FspError> {
        let span = Span::start();
        let out = self.open_inner(file_name, create_options, granted_access, file_info);
        span.done_with_path(Metric::CbOpen, || file_name.to_string().unwrap_or_default());
        out
    }

    fn close(&self, context: Self::FileContext) {
        let span = Span::start();
        // Drop 负责 best-effort 清理；正常流程 cleanup 已终裁。
        drop(context);
        span.done(Metric::CbClose);
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: u32,
        _file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext, FspError> {
        let span = Span::start();
        let out = self.create_inner(file_name, create_options, file_info);
        span.done_with_path(Metric::CbCreate, || file_name.to_string().unwrap_or_default());
        out
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        _file_attributes: u32,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> Result<(), FspError> {
        let span = Span::start();
        let out = self.overwrite_inner(context, file_info);
        span.done_with_path(Metric::CbOverwrite, || context.rel.lock().clone());
        out
    }

    fn cleanup(&self, context: &Self::FileContext, _file_name: Option<&U16CStr>, flags: u32) {
        let span = Span::start();
        self.cleanup_inner(context, flags);
        span.done_with_path(Metric::CbCleanup, || context.rel.lock().clone());
    }

    fn flush(
        &self,
        context: Option<&Self::FileContext>,
        file_info: &mut FileInfo,
    ) -> Result<(), FspError> {
        let span = Span::start();
        let out = self.flush_inner(context, file_info);
        span.done(Metric::CbFlush);
        out
    }

    fn get_file_info(
        &self,
        context: &Self::FileContext,
        file_info: &mut FileInfo,
    ) -> Result<(), FspError> {
        let span = Span::start();
        let out = (|| {
            let st = if context.backend.is_none() {
                self.mount_root_stat()
            } else {
                context.handle_stat()?
            };
            fill_file_info(file_info, &st);
            Ok(())
        })();
        span.done_with_path(Metric::CbGetFileInfo, || context.rel.lock().clone());
        out
    }

    fn get_security(
        &self,
        context: &Self::FileContext,
        security_descriptor: Option<&mut [c_void]>,
    ) -> Result<u64, FspError> {
        let span = Span::start();
        let out = (|| {
            let sd = fixed_security_descriptor().ok_or_else(err_invalid_parameter)?;
            if let Some(buf) = security_descriptor {
                copy_sd(sd, buf)?;
            }
            Ok(fixed_security_descriptor_len())
        })();
        span.done_with_path(Metric::CbGetSecurity, || context.rel.lock().clone());
        out
    }

    fn read(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> Result<u32, FspError> {
        let span = Span::start();
        let out = context.read_into(buffer, offset);
        span.done_with_path(Metric::CbRead, || context.rel.lock().clone());
        out
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> Result<u32, FspError> {
        let span = Span::start();
        let out = self.write_inner(context, buffer, offset, write_to_eof, constrained_io, file_info);
        span.done_with_path(Metric::CbWrite, || context.rel.lock().clone());
        out
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        pattern: Option<&U16CStr>,
        marker: DirMarker<'_>,
        buffer: &mut [u8],
    ) -> Result<u32, FspError> {
        let span = Span::start();
        let out = self.read_directory_inner(context, pattern, marker, buffer);
        span.done_with_path(Metric::CbReadDirectory, || context.rel.lock().clone());
        out
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> Result<(), FspError> {
        let span = Span::start();
        let out = self.rename_inner(context, new_file_name, replace_if_exists);
        span.done_with_path(Metric::CbRename, || context.rel.lock().clone());
        out
    }

    fn set_basic_info(
        &self,
        context: &Self::FileContext,
        file_attributes: u32,
        creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> Result<(), FspError> {
        let span = Span::start();
        let out = self.set_basic_info_inner(
            context,
            file_attributes,
            creation_time,
            last_access_time,
            last_write_time,
            last_change_time,
            file_info,
        );
        span.done_with_path(Metric::CbSetBasicInfo, || context.rel.lock().clone());
        out
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> Result<(), FspError> {
        let span = Span::start();
        let out = self.set_delete_inner(context, delete_file);
        span.done_with_path(Metric::CbSetDelete, || context.rel.lock().clone());
        out
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> Result<(), FspError> {
        let span = Span::start();
        let out = self.set_file_size_inner(context, new_size, set_allocation_size, file_info);
        span.done_with_path(Metric::CbSetFileSize, || context.rel.lock().clone());
        out
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> Result<(), FspError> {
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let root = crate::win::to_path(&self.registry.config().store_root);
        let (mut total, mut free) = (0u64, 0u64);
        // SAFETY: HSTRING 以 NUL 结尾；输出均为合法指针。
        let ok = unsafe { GetDiskFreeSpaceExW(&root, None, Some(&mut total), Some(&mut free)) };
        match ok {
            Ok(()) => {
                out_volume_info.total_size = total;
                out_volume_info.free_size = free;
            }
            Err(e) => return Err(FspError::HRESULT(e.code().0)),
        }
        out_volume_info.set_volume_label(&self.registry.config().volume_label);
        Ok(())
    }
}

fn copy_sd(sd: &[u8], buf: &mut [c_void]) -> Result<(), FspError> {
    let bytes: &mut [u8] = unsafe {
        std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), buf.len())
    };
    if bytes.len() < sd.len() {
        return Err(err_invalid_parameter());
    }
    bytes[..sd.len()].copy_from_slice(sd);
    Ok(())
}

impl WtfsContext {
    fn open_inner(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> Result<FileContext, FspError> {
        let _ = granted_access;
        let dir_requested = create_options & FILE_DIRECTORY_FILE != 0;
        let non_dir_requested = create_options & FILE_NON_DIRECTORY_FILE != 0;
        match self.route(file_name)? {
            Route::Root => {
                if non_dir_requested {
                    return Err(err_not_a_directory());
                }
                fill_file_info(file_info.as_mut(), &self.mount_root_stat());
                Ok(FileContext::dir(
                    Some(self.registry.clone()),
                    None,
                    None,
                    String::new(),
                ))
            }
            Route::Unknown { .. } => Err(err_not_found()),
            Route::Worktree { name, backend, rel } => {
                if rel.is_empty() {
                    // worktree 根：initializing 期间也可开目录句柄（git 查空目录）。
                    if non_dir_requested {
                        return Err(err_not_a_directory());
                    }
                    let st = backend.stat(&rel).map_err(fsp_err)?.unwrap_or_else(|| Stat {
                        dev: u64::from(backend.volume_serial()),
                        ino: worktree_ino(&name),
                        mode: 0o040755,
                        size: 0,
                        mtime_ns: wtfs_core::FIXED_STAT_EPOCH_UNIX_NS,
                        ctime_ns: wtfs_core::FIXED_STAT_EPOCH_UNIX_NS,
                    });
                    fill_file_info(file_info.as_mut(), &st);
                    return Ok(FileContext::dir(
                        Some(self.registry.clone()),
                        Some(name),
                        Some(backend),
                        rel,
                    ));
                }
                let st = backend.stat(&rel).map_err(fsp_err)?.ok_or_else(err_not_found)?;
                let is_dir = st.mode & 0o170000 == 0o040000;
                if dir_requested && !is_dir {
                    return Err(err_not_a_directory());
                }
                if non_dir_requested && is_dir {
                    return Err(err_is_directory());
                }
                fill_file_info(file_info.as_mut(), &st);
                if is_dir {
                    Ok(FileContext::dir(
                        Some(self.registry.clone()),
                        Some(name),
                        Some(backend),
                        rel,
                    ))
                } else {
                    let fctx = FileContext::file(Some(self.registry.clone()), Some(name), backend, rel);
                    // 覆写类 disposition（B060100）：WinFSP 用户态对覆写打开
                    // 只调 Open（Overwrite op 由内核 best-effort 补发、可能
                    // 不达），EOF 收缩语义由标记在首次写/cleanup 落地。
                    if is_overwrite_disposition(create_options) {
                        fctx.truncate_open.store(true, Ordering::SeqCst);
                    }
                    Ok(fctx)
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_inner(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        file_info: &mut OpenFileInfo,
    ) -> Result<FileContext, FspError> {
        let is_dir = create_options & FILE_DIRECTORY_FILE != 0;
        match self.route(file_name)? {
            Route::Root => return Err(err_access_denied()),
            Route::Unknown { name } => {
                // 挂载根只接受"创建 worktree 目录"（git worktree add 的 mkdir）。
                if !is_dir {
                    return Err(err_access_denied());
                }
                let overlay = self.registry.auto_register(&name).map_err(fsp_err)?;
                let st = overlay
                    .stat("")
                    .map_err(fsp_err)?
                    .unwrap_or_else(|| Stat {
                        dev: u64::from(overlay.config().volume_serial),
                        ino: worktree_ino(&name),
                        mode: 0o040755,
                        size: 0,
                        mtime_ns: wtfs_core::FIXED_STAT_EPOCH_UNIX_NS,
                        ctime_ns: wtfs_core::FIXED_STAT_EPOCH_UNIX_NS,
                    });
                fill_file_info(file_info.as_mut(), &st);
                self.notify.push(&mount_path(&name, ""), FILE_ACTION_ADDED);
                return Ok(FileContext::dir(
                    Some(self.registry.clone()),
                    Some(name),
                    Some(ViewBackend::Overlay(overlay)),
                    String::new(),
                ));
            }
            Route::Worktree { name, backend, rel } => {
                let initializing = backend.is_initializing().map_err(fsp_err)?;
                if rel.is_empty() {
                    return Err(err_access_denied());
                }
                if is_dir {
                    if !initializing
                        && matches!(
                            backend.resolve(&rel).map_err(fsp_err)?,
                            ViewResolution::Upper { .. }
                                | ViewResolution::Lower
                                | ViewResolution::Directory
                        )
                    {
                        return Err(err_collision());
                    }
                    std::fs::create_dir_all(backend.upper_abs(&rel)).map_err(FspError::from)?;
                    backend.note_upper_mutation(&rel);
                    let st = backend
                        .stat(&rel)
                        .map_err(fsp_err)?
                        .unwrap_or_else(|| Stat {
                            dev: u64::from(backend.volume_serial()),
                            ino: backend.file_id(&rel).map_err(fsp_err).unwrap_or(0),
                            mode: 0o040755,
                            size: 0,
                            mtime_ns: wtfs_core::FIXED_STAT_EPOCH_UNIX_NS,
                            ctime_ns: wtfs_core::FIXED_STAT_EPOCH_UNIX_NS,
                        });
                    fill_file_info(file_info.as_mut(), &st);
                    self.notify_change(&name, &rel, FILE_ACTION_ADDED);
                    return Ok(FileContext::dir(
                        Some(self.registry.clone()),
                        Some(name),
                        Some(backend),
                        rel,
                    ));
                }
                if !initializing
                    && matches!(
                        backend.resolve(&rel).map_err(fsp_err)?,
                        ViewResolution::Upper { .. }
                            | ViewResolution::Lower
                            | ViewResolution::Directory
                    )
                {
                    // whiteout 目标可重建（POSIX 语义）；真实存在才冲突。
                    return Err(err_collision());
                }
                // B100100：create 返回后路径必须立即可解析（WinFSP 紧接着对该
                // 路径按名查询）——whiteout 当场撤销（模板空 blob 走零拷贝
                // 终裁），NotFound 物化空 upper 占位；零字节 blob 没有写入、
                // 也就没有 staged 终裁可依赖。
                backend.prepare_created_file(&rel).map_err(fsp_err)?;
                let st = Stat {
                    dev: u64::from(backend.volume_serial()),
                    ino: backend.file_id(&rel).map_err(fsp_err)?,
                    mode: 0o100644,
                    size: 0,
                    mtime_ns: wtfs_core::FIXED_STAT_EPOCH_UNIX_NS,
                    ctime_ns: wtfs_core::FIXED_STAT_EPOCH_UNIX_NS,
                };
                fill_file_info(file_info.as_mut(), &st);
                let fctx = FileContext::file(
                    Some(self.registry.clone()),
                    Some(name.clone()),
                    backend.clone(),
                    rel.clone(),
                );
                // B100100：标记为"新建文件句柄"——零写入关闭也要在 cleanup
                // 物化空文件（NT 语义），否则 git checkout 的零字节 blob
                // （O_CREAT|O_EXCL 写 0 字节）在视图里不存在。
                fctx.created_new.store(true, Ordering::SeqCst);
                // NT 语义：create 得到的新文件 EOF = 0。whiteout 撤销会把
                // 路径回落 lower/manifest（旧内容），首次写若不截断就会叠在
                // 旧内容上——旧尾部留在新内容之后，git 检出更短的内容后
                // 文件对 index 变脏（rebase 报 "local changes would be
                // overwritten"；会话里 proto/lib.rs、noise.rs、Cargo.toml
                // 的"旧内容 + 新尾部"即此）。
                fctx.truncate_open.store(true, Ordering::SeqCst);
                self.notify_change(&name, &rel, FILE_ACTION_ADDED);
                return Ok(fctx);
            }
        }
    }

    fn overwrite_inner(
        &self,
        context: &FileContext,
        file_info: &mut FileInfo,
    ) -> Result<(), FspError> {
        if context.is_dir {
            return Err(err_is_directory());
        }
        let name = context.route_name.clone().unwrap_or_default();
        {
            let mut slot = context.ensure_write_state()?;
            match slot.as_mut().expect("ensure_write_state initializes") {
                WriteState::Staged(staged) => {
                    staged.mem.clear();
                    staged.size = 0;
                    staged.hasher = blake3::Hasher::new();
                    staged.hasher_valid = true;
                    if let Some(spill) = staged.spill.take() {
                        drop(spill.file);
                        let _ = std::fs::remove_file(&spill.path);
                    }
                }
                WriteState::InPlace { file, size } => {
                    file.set_len(0).map_err(FspError::from)?;
                    file.seek(SeekFrom::Start(0)).map_err(FspError::from)?;
                    *size = 0;
                }
            }
        }
        let st = context.handle_stat()?;
        fill_file_info(file_info, &st);
        self.notify_change(&name, &context.rel.lock(), FILE_ACTION_MODIFIED);
        Ok(())
    }

    fn cleanup_inner(&self, context: &FileContext, flags: u32) {
        let delete = winfsp::constants::FspCleanupFlags::FspCleanupDelete.is_flagged(flags)
            || context.delete_pending.load(Ordering::SeqCst);
        // 挂载根：删除由 daemon/gc 负责。
        let backend = match context.backend.clone() {
            Some(backend) => backend,
            None => return,
        };
        let name = context.route_name.clone().unwrap_or_default();
        if context.rel.lock().is_empty() {
            // worktree 根 delete-on-close（`git worktree remove` 的最后一步
            // rmdir，B060100）：与 daemon watcher 的元数据消失路径一致——
            // B1 删 DB 行（级联清子表；upper 目录随后变孤儿，由 `wtfs gc`
            // 回收，spec §6.6）；C 无元数据行（upper 即真实 worktree 目录，
            // 由 git worktree remove / gc 处置）。
            if delete {
                if let Err(e) = backend.root_delete_cleanup() {
                    tracing::warn!(worktree = %name, error = %e, "failed to unregister row");
                }
                self.registry.unregister(&name);
                self.notify.push(&mount_path(&name, ""), FILE_ACTION_REMOVED);
            }
            return;
        }
        let rel = context.rel.lock().clone();

        let mut slot = context.write.lock();
        let state = slot.take();
        drop(slot);
        match state {
            Some(WriteState::Staged(staged)) => {
                if delete {
                    // 从未可见：直接丢弃暂存。
                    discard_staged(staged);
                    // B100100 R2：create 当场留下的状态不得残留（delete-on-close
                    // 语义 = 路径最终不存在）——NotFound 占位连带 stat/dedupe 行
                    // 删除（否则幽灵空文件让后续 CREATE_NEW collision）；
                    // whiteout 已撤销的路径重新记上，lower 内容不得"复活"。
                    if context.created_new.load(Ordering::SeqCst) {
                        if let Err(e) = backend.remove(&rel) {
                            tracing::warn!(rel = %rel, error = %e, "delete after staged discard failed");
                        }
                    }
                    return;
                }
                match FileContext::finalize_staged(&backend, &rel, staged) {
                    Ok(()) => self.notify_change(&name, &rel, FILE_ACTION_MODIFIED),
                    Err(e) => tracing::warn!(
                        rel = %rel,
                        error = %e,
                        "staged finalize failed; upper content preserved"
                    ),
                }
            }
            Some(WriteState::InPlace { file, size: _ }) => {
                drop(file);
                if delete {
                    match backend.remove(&rel) {
                        Ok(_) => self.notify_change(&name, &rel, FILE_ACTION_REMOVED),
                        Err(e) => tracing::warn!(rel = %rel, error = %e, "delete failed"),
                    }
                    return;
                }
                // post-hoc dedupe：内容一致 → 回收 upper 回落 lower。
                let path = backend.upper_abs(&rel);
                let result = match File::open(&path) {
                    Err(_) => Ok(()), // upper 已被旁路删除
                    Ok(mut f) => backend.write_from(&rel, &mut f).map(|_| ()).map_err(fsp_err),
                };
                match result {
                    Ok(()) => self.notify_change(&name, &rel, FILE_ACTION_MODIFIED),
                    Err(e) => tracing::warn!(
                        rel = %rel,
                        error = %e,
                        "finalize failed; upper content preserved"
                    ),
                }
            }
            None => {
                if delete {
                    match backend.remove(&rel) {
                        Ok(_) => self.notify_change(&name, &rel, FILE_ACTION_REMOVED),
                        Err(e) => tracing::warn!(rel = %rel, error = %e, "delete failed"),
                    }
                } else {
                    if context.truncate_open.load(Ordering::SeqCst)
                        || context.created_new.load(Ordering::SeqCst)
                    {
                        // 零写入关闭兜底，两条路径同语义（与模板一致的空内容回落
                        // lower，否则落空 upper——git 空文件 blob 路径）：
                        // * B060100：覆写类打开（CREATE_ALWAYS/TRUNCATE_EXISTING）
                        //   打开即清空，EOF = 0；
                        // * B100100：新建打开（CREATE_NEW，git checkout 的
                        //   O_CREAT|O_EXCL 零字节 blob）NT 语义 = 文件已存在、
                        //   EOF = 0。create 当场已由 prepare_created_file 保证
                        //   路径可解析，此处补终裁（持久性 + 模板一致回收）。
                        // flush 已终裁过暂存的句柄（flushed_once）内容已持久，
                        // 不得被空内容终裁覆写。
                        if !context.flushed_once.load(Ordering::SeqCst) {
                            let result = backend
                                .finish_staged(
                                    &rel,
                                    wtfs_core::hash_bytes(&[]),
                                    0,
                                    ViewStaged::Memory(&[]),
                                )
                                .map(|_| ())
                                .map_err(fsp_err);
                            match result {
                                Ok(()) => {
                                    self.notify_change(&name, &rel, FILE_ACTION_MODIFIED)
                                }
                                Err(e) => tracing::warn!(
                                    rel = %rel,
                                    error = %e,
                                    "zero-write finalize failed; content preserved"
                                ),
                            }
                        }
                    }
                    // mmap 等旁路写入：内核以 cleanup 标志通知 mtime 变化——
                    // upper 物理文件存在则刷新真实 mtime（VFS 看不到映射写，
                    // stat 推导自真实 mtime，此处保证口径一致）。
                    if winfsp::constants::FspCleanupFlags::FspCleanupSetLastWriteTime
                        .is_flagged(flags)
                    {
                        let upper = backend.upper_abs(&rel);
                        if upper.symlink_metadata().map(|m| m.is_file()).unwrap_or(false) {
                            let _ = OpenOptions::new()
                                .write(true)
                                .open(&upper)
                                .and_then(|f| f.set_modified(SystemTime::now()));
                        }
                    }
                }
            }
        }
    }

    fn flush_inner(
        &self,
        context: Option<&FileContext>,
        file_info: &mut FileInfo,
    ) -> Result<(), FspError> {
        let Some(context) = context else {
            // 卷级 flush：M0 无全局脏状态（SQLite WAL 自管理）。
            return Ok(());
        };
        if context.backend.is_none() {
            fill_file_info(file_info, &self.mount_root_stat());
            return Ok(());
        }
        if !context.is_dir {
            context.finalize_write()?;
        }
        let st = context.handle_stat()?;
        fill_file_info(file_info, &st);
        Ok(())
    }

    fn write_inner(
        &self,
        context: &FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> Result<u32, FspError> {
        if context.is_dir {
            return Err(err_access_denied());
        }
        let name = context.route_name.clone().unwrap_or_default();
        if constrained_io {
            // 受限写：不得越过当前 EOF（cache manager 语义）。
            let size_now = context.current_eof()?;
            if offset >= size_now {
                return Ok(0);
            }
            let clip = size_now.saturating_sub(offset).min(buffer.len() as u64) as usize;
            return self.write_chunk(context, &name, &buffer[..clip], offset, file_info);
        }
        let offset = if write_to_eof {
            context.current_eof()?
        } else {
            offset
        };
        self.write_chunk(context, &name, buffer, offset, file_info)
    }

    fn read_directory_inner(
        &self,
        context: &FileContext,
        pattern: Option<&U16CStr>,
        marker: DirMarker<'_>,
        buffer: &mut [u8],
    ) -> Result<u32, FspError> {
        let pattern = pattern
            .and_then(|p| p.to_string().ok())
            .map(|s| s.trim_end_matches('\\').to_string());
        let reset = marker.is_none();
        let mut entries: Vec<(String, Stat)> = Vec::new();
        let self_stat;
        if context.backend.is_none() {
            // 挂载根：枚举已注册 worktree。
            self_stat = self.mount_root_stat();
            for name in self.registry.names() {
                entries.push((
                    name.clone(),
                    Stat {
                        dev: u64::from(self.registry.config().volume_serial),
                        ino: worktree_ino(&name),
                        mode: 0o040755,
                        size: 0,
                        mtime_ns: wtfs_core::FIXED_STAT_EPOCH_UNIX_NS,
                        ctime_ns: wtfs_core::FIXED_STAT_EPOCH_UNIX_NS,
                    },
                ));
            }
        } else {
            let backend = context.backend.as_ref().ok_or_else(err_access_denied)?;
            let rel = context.rel.lock().clone();
            self_stat = backend.stat(&rel).map_err(fsp_err)?.ok_or_else(err_not_found)?;
            // M13/B130100：父目录解析一次 + 枚举元数据直接推导子项 stat
            // （旧实现逐子项全量重解析，每子项 2 次 NTFS 探测，是 status 的
            // 头号开销）。
            for (name, st) in backend.list_stat(&rel).map_err(fsp_err)? {
                entries.push((name, st));
            }
        }
        if let Some(pattern) = &pattern {
            entries.retain(|(name, _)| wildcard_match(pattern, name));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        if reset {
            let estimate = entries.len() as u32 * 160 + 1024;
            let lock = context.dir_buffer.acquire(true, Some(estimate))?;
                for dot in [".", ".."] {
                    let mut di = DirInfo::<255>::new();
                    fill_dir_stat(di.file_info_mut(), &self_stat);
                    di.set_name(dot)?;
                    lock.write(&mut di)?;
                }
                for (name, st) in entries {
                    let mut di = DirInfo::<255>::new();
                    fill_file_info(di.file_info_mut(), &st);
                    di.set_name(&name)?;
                    lock.write(&mut di)?;
                }
            drop(lock);
        }
        let read = context.dir_buffer.read(marker, buffer);
        if read == 0 {
            return Err(err_no_more_files());
        }
        Ok(read)
    }

    fn rename_inner(
        &self,
        context: &FileContext,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> Result<(), FspError> {
        if context.backend.is_none() {
            return Err(err_access_denied());
        }
        let backend = context.backend.clone().expect("checked above");
        let rel = context.rel.lock().clone();
        let name = context.route_name.clone().ok_or_else(err_invalid_parameter)?;
        let Route::Worktree {
            name: new_name,
            backend: _target_backend,
            rel: new_rel,
        } = self.route(new_file_name)?
        else {
            return Err(err_access_denied());
        };
        if new_name != name {
            return Err(err_invalid_parameter());
        }
        if new_rel.is_empty() {
            return Err(err_access_denied());
        }
        if !replace_if_exists {
            let exists = !matches!(
                backend.resolve(&new_rel).map_err(fsp_err)?,
                ViewResolution::NotFound | ViewResolution::Whiteout
            );
            if exists {
                return Err(err_collision());
            }
        }
        // 源句柄可能有暂存内容：先终裁再重命名。
        context.finalize_write()?;
        backend.rename(&rel, &new_rel).map_err(fsp_err)?;
        // 持句柄 rename：句柄视角的路径同步到新名，后续读写下落在新路径。
        *context.rel.lock() = new_rel.clone();
        self.notify_change(&name, &rel, FILE_ACTION_RENAMED_OLD_NAME);
        self.notify_change(&name, &new_rel, FILE_ACTION_RENAMED_NEW_NAME);
        Ok(())
    }

    fn set_basic_info_inner(
        &self,
        context: &FileContext,
        file_attributes: u32,
        creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> Result<(), FspError> {
        let _ = (creation_time, last_access_time, last_change_time);
        let _ = file_attributes; // M0：READONLY 等属性位不落 overlay
        let backend = context.backend.as_ref().ok_or_else(err_access_denied)?;
        // 句柄级操作，不做 initializing 门控（git checkout 的 utime 走这里）。
        // upper 文件的真实 mtime 更新（git 回写 index mtime 走这里）：直接
        // 落到 upper 物理文件（M11：无 stat_cache；stat 推导自真实 mtime，
        // index 与后续 FS stat 天然一致）。lower/whiteout 路径不动——模板树
        // 跨 worktree 共享，绝不修改；固定 epoch 保持不变（git 不一致时
        // 重哈希自愈，正确性不受影响）。
        if last_write_time != 0 && !context.is_dir {
            let mtime_ns = unix_ns_from_filetime(last_write_time);
            let upper = backend.upper_abs(&context.rel.lock());
            if upper.symlink_metadata().map(|m| !m.is_dir()).unwrap_or(false) {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&upper)
                    .and_then(|f| {
                        f.set_modified(SystemTime::UNIX_EPOCH
                            + std::time::Duration::from_nanos(mtime_ns.max(0) as u64))
                    });
            }
        }
        let st = context.handle_stat()?;
        fill_file_info(file_info, &st);
        Ok(())
    }

    fn set_delete_inner(
        &self,
        context: &FileContext,
        delete_file: bool,
    ) -> Result<(), FspError> {
        let backend = context.backend.as_ref().ok_or_else(err_access_denied)?;
        if context.rel.lock().is_empty() {
            // worktree 根目录删除（B060100，`git worktree remove` 的收尾
            // rmdir）：initializing（checkout 进行中）拒绝；视图仍有可见条目
            // 拒绝（与普通目录一致）。挂载根已在上面（backend=None）拒绝。
            if delete_file {
                if backend.is_initializing().map_err(fsp_err)? {
                    return Err(err_access_denied());
                }
                let non_empty = !backend.list("").map_err(fsp_err)?.is_empty();
                if non_empty {
                    return Err(err_dir_not_empty());
                }
            }
            context.delete_pending.store(delete_file, Ordering::SeqCst);
            return Ok(());
        }
        // 非根路径：句柄级操作，不做 initializing 门控（暂存句柄可
        // delete-on-close）。
        if delete_file && context.is_dir {
            let non_empty =
                !backend.list(&context.rel.lock()).map_err(fsp_err)?.is_empty();
            if non_empty {
                return Err(err_dir_not_empty());
            }
        }
        context.delete_pending.store(delete_file, Ordering::SeqCst);
        Ok(())
    }

    fn set_file_size_inner(
        &self,
        context: &FileContext,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> Result<(), FspError> {
        if context.is_dir {
            return Err(err_is_directory());
        }
        let backend = context.backend.as_ref().ok_or_else(err_access_denied)?;
        let rel = context.rel.lock().clone();
        // B060100：分配大小收缩即截断 EOF（NT 语义：EOF 不得超过分配大小）。
        // Rust std 对 CREATE_ALWAYS 的模拟（rust-lang/rust#115745：OPEN_ALWAYS
        // + FileAllocationInfo(0)）依赖此收缩截断；增长/持平仍只是预占提示，
        // 不改变 EOF。
        let shrink = set_allocation_size && new_size < context.current_eof()?;
        if set_allocation_size && !shrink {
            let st = context.handle_stat()?;
            fill_file_info(file_info, &st);
            return Ok(());
        }
        {
            let mut slot = context.ensure_write_state()?;
            match slot.as_mut().expect("ensure_write_state initializes") {
                WriteState::Staged(staged) => {
                    match staged.spill.as_mut() {
                        // 溢写态（P2-2）：EOF 收缩/扩张直接作用于溢写文件，
                        // 保持 spill 长度与 staged.size 一致；mem 缓冲已清空，
                        // 不得按新长度重分配零缓冲（旧实现的发散源）。
                        // set_len 之后显式定位到新 EOF；收缩截断尾部、扩张
                        // 零填充，后续读写均按绝对偏移显式 seek，位置语义不变。
                        // 增量哈希失效：终裁经 staged_hash 从溢写文件整段重算。
                        Some(spill) => {
                            spill.file.set_len(new_size).map_err(FspError::from)?;
                            spill.file.seek(SeekFrom::Start(new_size)).map_err(FspError::from)?;
                        }
                        // 内存态超大 SetEndOfFile（恶意/超大分配）：先溢写转
                        // 磁盘 spill 再 set_len，防一次性 resize 把进程 OOM。
                        None if (new_size as usize) > STAGE_SPILL_BYTES => {
                            let mut spill = FileContext::spill_memory_to_disk(
                                backend,
                                &rel,
                                std::mem::take(&mut staged.mem),
                            )?;
                            spill.file.set_len(new_size).map_err(FspError::from)?;
                            spill.file.seek(SeekFrom::Start(new_size)).map_err(FspError::from)?;
                            staged.spill = Some(spill);
                        }
                        None => staged.mem.resize(new_size as usize, 0),
                    }
                    staged.size = new_size;
                    staged.hasher_valid = false;
                }
                WriteState::InPlace { file, size } => {
                    let cur = file.metadata().map_err(FspError::from)?.len();
                    file.set_len(new_size).map_err(FspError::from)?;
                    if new_size > cur {
                        file.seek(SeekFrom::Start(new_size)).map_err(FspError::from)?;
                    }
                    *size = new_size;
                }
            }
        }
        let st = context.handle_stat()?;
        fill_file_info(file_info, &st);
        Ok(())
    }

    /// 单个 chunk 的写入（暂存或就地），返回写入字节数并回填 file_info。
    fn write_chunk(
        &self,
        context: &FileContext,
        worktree: &str,
        buffer: &[u8],
        offset: u64,
        file_info: &mut FileInfo,
    ) -> Result<u32, FspError> {
        let backend = context.backend.as_ref().ok_or_else(err_access_denied)?;
        let rel = context.rel.lock().clone();
        {
            let mut slot = context.ensure_write_state()?;
            match slot.as_mut().expect("ensure_write_state initializes") {
                WriteState::Staged(staged) => {
                    let end = offset + buffer.len() as u64;
                    let append = offset == staged.size && staged.hasher_valid;
                    if append {
                        staged.hasher.update(buffer);
                    } else {
                        staged.hasher_valid = false;
                    }
                    if end > staged.size {
                        staged.size = end;
                    }
                    if staged.spill.is_some() {
                        let spill = staged.spill.as_mut().expect("checked above");
                        spill.file.seek(SeekFrom::Start(offset)).map_err(FspError::from)?;
                        spill.file.write_all(buffer).map_err(FspError::from)?;
                        spill.file.flush().map_err(FspError::from)?;
                    } else if append
                        && staged.mem.len() + buffer.len() > STAGE_SPILL_BYTES
                    {
                        // 溢写：把内存内容落到 upper 内隐藏临时文件，再续写。
                        let mut spill =
                            FileContext::spill_memory_to_disk(backend, &rel, std::mem::take(&mut staged.mem))?;
                        spill.file.write_all(buffer).map_err(FspError::from)?;
                        spill.file.flush().map_err(FspError::from)?;
                        staged.spill = Some(spill);
                    } else {
                        let off = offset as usize;
                        if staged.mem.len() < off + buffer.len() {
                            staged.mem.resize(off + buffer.len(), 0);
                        }
                        staged.mem[off..off + buffer.len()].copy_from_slice(buffer);
                    }
                }
                WriteState::InPlace { file, size } => {
                    file.seek(SeekFrom::Start(offset)).map_err(FspError::from)?;
                    file.write_all(buffer).map_err(FspError::from)?;
                    let end = offset + buffer.len() as u64;
                    if end > *size {
                        *size = end;
                    }
                }
            }
        }
        let st = context.handle_stat()?;
        fill_file_info(file_info, &st);
        let _ = worktree;
        Ok(buffer.len() as u32)
    }
}

#[cfg(test)]
pub(crate) fn blank_open_file_info_for_test() -> OpenFileInfo {
    // 测试用：零值 OpenFileInfo（normalized_name 为 null；本实现不调用
    // set_normalized_name，安全）。
    unsafe { std::mem::zeroed() }
}

#[cfg(test)]
/// 测试用：从裸引用构造 DirMarker（字段 pub(crate)，对外无法构造）。
/// DirMarker 是单字段（Option<&U16CStr>）新类型，布局一致。
pub(crate) unsafe fn marker_for_test<'a>(name: Option<&'a U16CStr>) -> DirMarker<'a> {
    unsafe { std::mem::transmute::<Option<&'a U16CStr>, DirMarker<'a>>(name) }
}
