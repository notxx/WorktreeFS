//! hydration 缓存：manifest blob 落盘的本地形态（`<store>/cas-cache`）。
//!
//! 布局：`<root>/<oid 前 2 位>/<oid>`（256 个分片目录，单目录条目数 =
//! 文件数/256，readdir/scandir 均摊 O(1)）；oid 统一按
//! `crate::gitx::normalize_oid` 小写化（大小写无关命中与分片）。
//!
//! * [`HydrationCache::ensure`]：分片文件已存在 → 命中（仅探测
//!   `symlink_metadata`，不读内容），且 mtime 距今超过 60s 时最佳努力
//!   touch（[`HydrationCache::gc`] 按 mtime 逐出——刷新后缓存成为真正的
//!   跨进程近似 LRU）；大小与 manifest 不符视为缓存损坏 → 删除重灌。
//!   未命中 → `git cat-file --batch` 经 [`CatFile::write_blob_to`] 按
//!   64 KiB 分块流式写 `.tmp-<pid>-<seq>-<oid>` → `sync_all` → 原子
//!   rename——可见路径零半截文件，大对象零双倍内存峰值；进程内同 oid
//!   single-flight（后到者等待首个灌入者的结果），跨进程并发与杀软只读
//!   句柄导致的 rename 失败按"目标已存在且大小一致"容忍。
//! * [`CachePin`]：进程内引用钉扎——持有期间 GC 跳过该 oid，Drop 递减。
//! * 统计（[`CacheStatsSnapshot`]）：命中/未命中/灌入文件数与字节/逐出
//!   ——"status 干净零 hydrate" 与缓存收益的断言依据。
//! * GC（[`HydrationCache::gc`]）：`.gc.lock` 跨进程非阻塞互斥（他进程
//!   持锁 → 本轮空报告跳过）；按 mtime 最旧优先逐出至预算内，跳过
//!   pinned oid；顺带清扫 `.tmp-*` 崩溃残留（Windows 未带
//!   `FILE_SHARE_DELETE` 的活跃写句柄天然免疫 `remove_file`）。
//!
//! 约定：缓存文件是 blob 的忠实拷贝（只读使用）；删缓存不丢数据（可重灌）。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use parking_lot::{Condvar, Mutex};

use crate::cat_file::CatFile;
use crate::{Error, Result};

/// 命中刷新 mtime 的节流阈值：距上次修改超过此值才 touch，热点文件不
/// 逐次支付 open + set_modified 的代价。
const LRU_TOUCH_MIN_AGE: Duration = Duration::from_secs(60);

/// single-flight 灌入结果（`Error` 以字符串跨线程转手，读端转 [`Error::Cas`]）。
type FlightOutcome = std::result::Result<(), String>;

/// 进程内同 oid 灌入的 single-flight 状态：首个灌入者把结果写进
/// `Mutex<Option<_>>` 并广播，后到者（follower）在 `Condvar` 上等待。
type Flight = (Mutex<Option<FlightOutcome>>, Condvar);

/// hydration 缓存（分片树 + 统计 + 引用钉扎 + single-flight）。
#[derive(Debug)]
pub struct HydrationCache {
    root: PathBuf,
    hits: AtomicU64,
    misses: AtomicU64,
    hydrated_files: AtomicU64,
    hydrated_bytes: AtomicU64,
    evicted_files: AtomicU64,
    evicted_bytes: AtomicU64,
    /// oid → 活跃 [`CachePin`] 计数；GC 跳过计数 > 0 的 oid。
    pins: Arc<Mutex<HashMap<String, usize>>>,
    /// 进行中的灌入（oid → flight），进程内并发去重。
    flights: Mutex<HashMap<String, Arc<Flight>>>,
}

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 统计瞬时快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheStatsSnapshot {
    pub hits: u64,
    pub misses: u64,
    pub hydrated_files: u64,
    pub hydrated_bytes: u64,
    pub evicted_files: u64,
    pub evicted_bytes: u64,
}

/// GC 结果（日志与测试断言用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GcReport {
    pub removed_files: u64,
    pub removed_bytes: u64,
    pub removed_tmp: u64,
}

/// 缓存文件的进程内引用钉扎：Drop 时递减计数、归零移除；持有期间本进程
/// 的 GC 跳过该 oid（跨进程由 `.gc.lock` 互斥 + mtime LRU 兜底）。刻意
/// 不可 `Clone`——计数与句柄数必须一一对应。
pub struct CachePin {
    oid: String,
    pins: Arc<Mutex<HashMap<String, usize>>>,
}

impl CachePin {
    fn acquire(pins: &Mutex<HashMap<String, usize>>, oid: &str) {
        let mut pins = pins.lock();
        *pins.entry(oid.to_string()).or_insert(0) += 1;
    }

    fn release(pins: &Mutex<HashMap<String, usize>>, oid: &str) {
        let mut pins = pins.lock();
        if let Some(count) = pins.get_mut(oid) {
            *count -= 1;
            if *count == 0 {
                pins.remove(oid);
            }
        }
    }
}

impl Drop for CachePin {
    fn drop(&mut self) {
        Self::release(&self.pins, &self.oid);
    }
}

impl std::fmt::Debug for CachePin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachePin").field("oid", &self.oid).finish()
    }
}

impl HydrationCache {
    /// 以存储根构造（缓存树 = `<store_root>/cas-cache`，懒建目录）。
    pub fn open(store_root: impl Into<PathBuf>) -> Self {
        Self::open_cache_dir(store_root.into().join("cas-cache"))
    }

    /// 直接指定缓存根目录构造——多项目默认布局跨仓库共享
    /// `%LOCALAPPDATA%\wtfs\cas-cache` 时使用。
    pub fn open_cache_dir(cache_root: impl Into<PathBuf>) -> Self {
        Self {
            root: cache_root.into(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            hydrated_files: AtomicU64::new(0),
            hydrated_bytes: AtomicU64::new(0),
            evicted_files: AtomicU64::new(0),
            evicted_bytes: AtomicU64::new(0),
            pins: Arc::new(Mutex::new(HashMap::new())),
            flights: Mutex::new(HashMap::new()),
        }
    }

    /// 缓存树根。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// oid → 缓存内最终路径（`<root>/<aa>/<oid>`，小写）；非法 oid（非
    /// 40 位 hex sha1）报 [`Error::NotFound`]、sha2-256 报 [`Error::Cas`]
    /// ——分片取 `oid[..2]` 前必须先校验，短/坏 oid 不 panic。
    pub fn blob_path(&self, oid: &str) -> Result<PathBuf> {
        let oid = crate::gitx::normalize_oid(oid)?;
        Ok(self.root.join(&oid[..2]).join(oid))
    }

    pub fn stats(&self) -> CacheStatsSnapshot {
        CacheStatsSnapshot {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            hydrated_files: self.hydrated_files.load(Ordering::Relaxed),
            hydrated_bytes: self.hydrated_bytes.load(Ordering::Relaxed),
            evicted_files: self.evicted_files.load(Ordering::Relaxed),
            evicted_bytes: self.evicted_bytes.load(Ordering::Relaxed),
        }
    }

    /// 返回 oid blob 的本地缓存路径，未命中则经 `cat` 灌入。
    /// `expected_size` 来自 manifest：命中文件大小不符 → 删除重灌（缓存
    /// 损坏自愈）；灌入后大小不符 → 报错并清理临时文件（对象库异常信号）。
    pub fn ensure(&self, cat: &CatFile, oid: &str, expected_size: u64) -> Result<PathBuf> {
        let oid = crate::gitx::normalize_oid(oid)?;
        let final_path = self.shard_path(&oid);
        if let Ok(md) = std::fs::symlink_metadata(&final_path) {
            if md.is_file() && md.len() == expected_size {
                self.hits.fetch_add(1, Ordering::Relaxed);
                touch_for_lru(&final_path, md.modified());
                return Ok(final_path);
            }
            // 大小不符 = 损坏（blob 不可变），删掉重灌。
            let _ = std::fs::remove_file(&final_path);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        self.hydrate_inner(cat, &oid, expected_size, &final_path)?;
        Ok(final_path)
    }

    /// 强制灌入（不管是否已缓存）；命中方不要调用（用 [`Self::ensure`]）。
    pub fn hydrate(&self, cat: &CatFile, oid: &str, expected_size: u64) -> Result<PathBuf> {
        let oid = crate::gitx::normalize_oid(oid)?;
        let final_path = self.shard_path(&oid);
        self.misses.fetch_add(1, Ordering::Relaxed);
        self.hydrate_inner(cat, &oid, expected_size, &final_path)?;
        Ok(final_path)
    }

    /// [`Self::ensure`] 的钉扎形态：先置引用计数再灌入/命中——并发 GC
    /// 不会在 hydrate 途中逐出目标文件；失败回滚计数。返回（缓存路径,
    /// [`CachePin`]）。
    pub fn ensure_pinned(
        &self,
        cat: &CatFile,
        oid: &str,
        expected_size: u64,
    ) -> Result<(PathBuf, CachePin)> {
        let oid = crate::gitx::normalize_oid(oid)?;
        CachePin::acquire(&self.pins, &oid);
        match self.ensure(cat, &oid, expected_size) {
            Ok(path) => Ok((
                path,
                CachePin {
                    oid,
                    pins: Arc::clone(&self.pins),
                },
            )),
            Err(e) => {
                CachePin::release(&self.pins, &oid);
                Err(e)
            }
        }
    }

    fn shard_path(&self, oid: &str) -> PathBuf {
        self.root.join(&oid[..2]).join(oid)
    }

    /// single-flight 编排：已有进行中的灌入则等待其结果；否则成为
    /// leader 执行 [`Self::hydrate_once`] 并把结果广播给等待者（成功/
    /// 失败均复用——等待者不必为同一根因各试一遍）。
    fn hydrate_inner(
        &self,
        cat: &CatFile,
        oid: &str,
        expected_size: u64,
        final_path: &Path,
    ) -> Result<()> {
        let flight = {
            let mut map = self.flights.lock();
            match map.get(oid) {
                Some(in_flight) => {
                    let flight = Arc::clone(in_flight);
                    drop(map);
                    return wait_for_flight(&flight);
                }
                None => {
                    let flight = Arc::new((Mutex::new(None), Condvar::new()));
                    map.insert(oid.to_string(), Arc::clone(&flight));
                    flight
                }
            }
        };
        let result = self.hydrate_once(cat, oid, expected_size, final_path);
        {
            let (slot, cvar) = (&flight.0, &flight.1);
            let mut guard = slot.lock();
            *guard = Some(result.as_ref().map(|_| ()).map_err(|e| e.to_string()));
            cvar.notify_all();
        }
        self.flights.lock().remove(oid);
        result
    }

    /// 单次灌入（仅 leader 执行）：流式写临时文件 + `sync_all` + 原子
    /// rename，返回灌入字节数供统计。
    fn hydrate_once(
        &self,
        cat: &CatFile,
        oid: &str,
        expected_size: u64,
        final_path: &Path,
    ) -> Result<()> {
        let shard = final_path
            .parent()
            .ok_or_else(|| Error::Cas(format!("bad cache path {final_path:?}")))?;
        std::fs::create_dir_all(shard)?;
        // 临时文件名携带 oid：GC 清扫时按 pins 跳过灌入中的条目。
        let tmp = shard.join(format!(
            ".tmp-{}-{}-{oid}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let written = (|| -> Result<u64> {
            let mut f = std::fs::File::create(&tmp)?;
            let written = cat.write_blob_to(oid, &mut f)?;
            f.sync_all()?;
            Ok(written)
        })();
        let written = match written {
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        if written != expected_size {
            let _ = std::fs::remove_file(&tmp);
            return Err(Error::Cas(format!(
                "object {oid}: blob size {written} != manifest size {expected_size}"
            )));
        }
        // 并发同 oid：双方 rename 到同一目标，内容一致（blob 不可变）。
        // Windows 上目标被他进程 readers/杀软以只读句柄占用时 rename 会
        // 失败——目标已存在且大小一致即视为成功，仅清理本地临时文件。
        if let Err(e) = std::fs::rename(&tmp, final_path) {
            let already_there = std::fs::metadata(final_path)
                .map(|m| m.is_file() && m.len() == expected_size)
                .unwrap_or(false);
            let _ = std::fs::remove_file(&tmp);
            if !already_there {
                return Err(e.into());
            }
        }
        self.hydrated_files.fetch_add(1, Ordering::Relaxed);
        self.hydrated_bytes.fetch_add(written, Ordering::Relaxed);
        Ok(())
    }

    /// 缓存树当前字节量（遍历分片求和；GC/基准报告用）。
    pub fn cached_bytes(&self) -> u64 {
        let (total, _) = scan(&self.root);
        total
    }

    /// 缓存树当前（字节数, 文件数）；GC 计划用。
    pub fn cached_usage(&self) -> (u64, usize) {
        scan(&self.root)
    }

    /// 逐出至 `max_bytes` 预算内：按 mtime 最旧优先删除正式缓存文件
    /// （跳过 [`CachePin`] 持有的 oid）；顺带清扫全部分片内的 `.tmp-*`
    /// 残留（灌入中且被钉扎的除外）。跨进程以 `.gc.lock` 非阻塞互斥——
    /// 他进程正在 GC 时本轮直接返回空报告。MVP 同步执行、无后台任务。
    pub fn gc(&self, max_bytes: u64) -> Result<GcReport> {
        std::fs::create_dir_all(&self.root)?;
        let _gc_lock = match wtfs_core::FileLock::try_acquire(&self.root.join(".gc.lock")) {
            Ok(Some(lock)) => lock,
            Ok(None) => return Ok(GcReport::default()),
            Err(e) => return Err(e.into()),
        };
        let pinned: HashSet<String> = self.pins.lock().keys().cloned().collect();
        let mut removed_tmp = 0u64;
        for shard in shard_dirs(&self.root) {
            for entry in std::fs::read_dir(&shard)?.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy().into_owned();
                if !name.starts_with(".tmp-") {
                    continue;
                }
                if entry_oid(&name).is_some_and(|oid| pinned.contains(oid)) {
                    continue;
                }
                let bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if std::fs::remove_file(entry.path()).is_ok() {
                    removed_tmp += 1;
                    self.evicted_files.fetch_add(1, Ordering::Relaxed);
                    self.evicted_bytes.fetch_add(bytes, Ordering::Relaxed);
                }
            }
        }
        let mut files = list_cache_files(&self.root)?;
        let mut total: u64 = files.iter().map(|f| f.size).sum();
        // mtime 升序（最旧优先）；mtime 并列时按路径序保证确定性。
        files.sort_by(|a, b| a.modified.cmp(&b.modified).then(a.path.cmp(&b.path)));
        let mut removed_files = 0u64;
        let mut removed_bytes = 0u64;
        for f in files {
            if total <= max_bytes {
                break;
            }
            if entry_oid(&f.name).is_some_and(|oid| pinned.contains(oid)) {
                continue;
            }
            if std::fs::remove_file(&f.path).is_ok() {
                total = total.saturating_sub(f.size);
                removed_files += 1;
                removed_bytes += f.size;
                self.evicted_files.fetch_add(1, Ordering::Relaxed);
                self.evicted_bytes.fetch_add(f.size, Ordering::Relaxed);
            }
        }
        Ok(GcReport {
            removed_files,
            removed_bytes,
            removed_tmp,
        })
    }

    /// 清空缓存树（测试/注销用；数据真相在对象库，删缓存不丢数据）。
    pub fn clear(&self) -> Result<()> {
        match std::fs::remove_dir_all(&self.root) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

/// follower：等待 leader 广播结果（成功复用；失败以 [`Error::Cas`] 复现
/// 同一根因）。
fn wait_for_flight(flight: &Flight) -> Result<()> {
    let (slot, cvar) = (&flight.0, &flight.1);
    let mut guard = slot.lock();
    cvar.wait_while(&mut guard, |outcome| outcome.is_none());
    match guard.as_ref() {
        Some(Ok(())) => Ok(()),
        Some(Err(msg)) => Err(Error::Cas(msg.clone())),
        None => Err(Error::Cas("single-flight result missing".into())),
    }
}

/// 命中时的近似 LRU 维护：mtime 距今超过 60s 才最佳努力 touch；失败静默
/// （缓存读路径不受时间戳维护影响）。
fn touch_for_lru(path: &Path, modified: std::io::Result<SystemTime>) {
    let Ok(mtime) = modified else {
        return;
    };
    let Ok(age) = mtime.elapsed() else {
        return;
    };
    if age <= LRU_TOUCH_MIN_AGE {
        return;
    }
    let _ = std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(SystemTime::now()));
}

/// 从缓存条目名提取 oid：正式文件名即 oid；`.tmp-<pid>-<seq>-<oid>` 取
/// 末段。其余命名（外部残片）返回 None。
fn entry_oid(file_name: &str) -> Option<&str> {
    let candidate = match file_name.rsplit_once('-') {
        Some((_, tail)) => tail,
        None => file_name,
    };
    let is_oid = candidate.len() == 40 && candidate.bytes().all(|b| b.is_ascii_hexdigit());
    is_oid.then_some(candidate)
}

struct CacheFile {
    path: PathBuf,
    name: String,
    size: u64,
    modified: SystemTime,
}

fn shard_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs
}

fn scan(root: &Path) -> (u64, usize) {
    let files = list_cache_files(root).unwrap_or_default();
    let bytes = files.iter().map(|f| f.size).sum();
    (bytes, files.len())
}

fn list_cache_files(root: &Path) -> Result<Vec<CacheFile>> {
    let mut out = Vec::new();
    for shard in shard_dirs(root) {
        for entry in std::fs::read_dir(&shard)?.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(".tmp-") {
                continue;
            }
            let md = entry.metadata()?;
            if md.is_file() {
                out.push(CacheFile {
                    path: entry.path(),
                    name: entry.file_name().to_string_lossy().into_owned(),
                    size: md.len(),
                    modified: md.modified().unwrap_or(std::time::UNIX_EPOCH),
                });
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cat_file::CatFile;

    fn oid(n: u8) -> String {
        format!("{n:02x}{}", "ab".repeat(19))
    }

    #[test]
    fn blob_path_shards_by_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let c = HydrationCache::open(dir.path());
        let p = c.blob_path(&oid(0xab)).unwrap();
        assert!(p.starts_with(dir.path().join("cas-cache").join("ab")));
        assert_eq!(p.file_name().unwrap().to_str().unwrap(), oid(0xab));
    }

    /// 短 oid / 非 hex oid：blob_path 与 ensure 都报错，不 panic
    /// （P2-2 回归：分片切片 `oid[..2]` 前必须先校验）。
    #[test]
    fn blob_path_rejects_invalid_oids_without_panic() {
        let dir = tempfile::tempdir().unwrap();
        let c = HydrationCache::open(dir.path());
        let cat = CatFile::new(dir.path());

        for bad in [
            "x",
            "ab",
            "",
            "0123456789abcdef0123456789abcdef0123456",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            assert!(c.blob_path(bad).is_err(), "blob_path({bad:?}) must err");
            assert!(c.ensure(&cat, bad, 0).is_err(), "ensure({bad:?}) must err");
            assert!(
                c.hydrate(&cat, bad, 0).is_err(),
                "hydrate({bad:?}) must err"
            );
        }
        // 合法 oid 正常返回分片路径
        assert!(c.blob_path(&oid(0xab)).is_ok());
    }

    #[test]
    fn stats_roundtrip_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let c = HydrationCache::open(dir.path());
        let f = c.blob_path(&oid(1)).unwrap();
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, [0u8; 10]).unwrap();
        assert_eq!(c.cached_bytes(), 10);
        assert_eq!(c.stats().hydrated_files, 0, "直接落盘不计入灌入统计");
        c.clear().unwrap();
        assert_eq!(c.cached_bytes(), 0);
        c.clear().unwrap(); // 幂等
    }

    #[test]
    fn entry_oid_parses_tmp_and_final_names() {
        assert_eq!(entry_oid(&oid(0xab)), Some(oid(0xab).as_str()));
        assert_eq!(
            entry_oid(&format!(".tmp-1234-7-{}", oid(0xcd))),
            Some(oid(0xcd).as_str())
        );
        assert_eq!(entry_oid(".tmp-1-1"), None);
        assert_eq!(entry_oid("garbage"), None);
    }

    #[test]
    fn cache_pin_counts_track_acquire_release() {
        let dir = tempfile::tempdir().unwrap();
        let c = HydrationCache::open(dir.path());
        CachePin::acquire(&c.pins, &oid(2));
        CachePin::acquire(&c.pins, &oid(2));
        assert_eq!(c.pins.lock().get(&oid(2)), Some(&2));

        let pin1 = CachePin {
            oid: oid(2),
            pins: Arc::clone(&c.pins),
        };
        let pin2 = CachePin {
            oid: oid(2),
            pins: Arc::clone(&c.pins),
        };
        drop(pin1);
        assert_eq!(c.pins.lock().get(&oid(2)), Some(&1));
        drop(pin2);
        assert_eq!(c.pins.lock().get(&oid(2)), None, "计数归零即移除");
    }
}
