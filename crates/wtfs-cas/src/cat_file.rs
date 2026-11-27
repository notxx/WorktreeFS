//! 常驻 `git cat-file --batch` 读取器：按 oid 取 blob 的 CAS 读路径。
//!
//! 设计（M17 定稿，多项目并发扩展）：
//!
//! * **进程池**：默认最多 2 个常驻 `git cat-file --batch` worker
//!   （[`CatFile::with_pool_size`] 可调），空闲管道列表 + 活跃数上限 +
//!   `Condvar` 等待归还——同仓库多并发 hydrate 复用空闲管道，不再在单
//!   管道 Mutex 上串行排队。归还超过空闲上限的管道直接弃置（Drop 回收）。
//! * **协议**：写一行 `<oid>\n` → 读一行头 `<oid> <type> <size>\n` →
//!   精确读 size 字节 + 尾随 `\n`。头行 `<oid> missing` →
//!   [`Error::NotFound`]（对象库里没有该 blob，例如 gitlink 160000 指向
//!   的 commit 不是 blob）。协议半途中断（EOF/短读/坏头）时丢弃该管道
//!   （[`Pipe`] 的 `Drop` 自动 kill + wait 子进程，不遗留孤儿进程），
//!   成功路径归还空闲列表复用。
//! * [`CatFile::write_blob_to`]：按 64 KiB 栈缓冲把 blob 流式写入调用方
//!   的 `Write`，大对象不再整块进内存（hydration 落盘路径）。
//! * 统计（[`CatFileStats`]）：请求数、blob 数、字节量、missing 数——
//!   hydration "零读对象" 的断言依据（索引种子测试用它证明 route A 不
//!   触发任何对象读取）。
//!
//! 局限：MVP 仅 sha1 仓库（40 位 hex oid）；type 非 `blob` 报
//! [`Error::Cas`]。

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::{Condvar, Mutex};

use crate::gitx::validate_oid;
use crate::{Error, Result};

/// 默认并发 worker 上限（单仓库 hydrate 的常规并发度）。
const DEFAULT_MAX_WORKERS: usize = 2;

/// cat-file I/O 计数（原子量，读路径旁路采样，不构成热路径成本）。
#[derive(Debug, Default)]
pub struct CatFileStats {
    requests: AtomicU64,
    blobs: AtomicU64,
    missing: AtomicU64,
    bytes: AtomicU64,
}

/// [`CatFileStats`] 的瞬时快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CatFileStatsSnapshot {
    pub requests: u64,
    pub blobs: u64,
    pub missing: u64,
    pub bytes: u64,
}

/// 常驻批处理管道；`Drop` 兜底回收子进程（协议弃管/池淘汰/进程退出共用）。
struct Pipe {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 空闲/活跃管道的共享池状态。
struct PoolState {
    idle: Vec<Pipe>,
    active: usize,
}

/// 按 oid 读取 blob 的常驻读取器（进程池）；`Clone` 产生独立池实例但复制
/// 当前计数（调用方通常只用一个实例；Clone 仅为 Arc 之外的便利）。
pub struct CatFile {
    repo: PathBuf,
    max_workers: usize,
    state: Mutex<PoolState>,
    idle_wake: Condvar,
    stats: CatFileStats,
}

/// 协议探测结果（exists 用）：对象存在（含类型与大小）或 missing。
pub enum Probe {
    Object { ty: String, size: u64 },
    Missing,
}

impl CatFile {
    /// 以仓库根（任意能访问对象库的目录，含裸仓库或 linked worktree）构造；
    /// 管道池默认最多 2 个 worker，首次使用时惰性拉起。
    pub fn new(repo: impl Into<PathBuf>) -> Self {
        Self::with_pool_size(repo, DEFAULT_MAX_WORKERS)
    }

    /// 指定并发 worker 上限构造（多项目 Hub 可按仓库数调大）。
    pub fn with_pool_size(repo: impl Into<PathBuf>, max_workers: usize) -> Self {
        Self {
            repo: repo.into(),
            max_workers: max_workers.max(1),
            state: Mutex::new(PoolState {
                idle: Vec::new(),
                active: 0,
            }),
            idle_wake: Condvar::new(),
            stats: CatFileStats::default(),
        }
    }

    pub fn stats(&self) -> CatFileStatsSnapshot {
        CatFileStatsSnapshot {
            requests: self.stats.requests.load(Ordering::Relaxed),
            blobs: self.stats.blobs.load(Ordering::Relaxed),
            missing: self.stats.missing.load(Ordering::Relaxed),
            bytes: self.stats.bytes.load(Ordering::Relaxed),
        }
    }

    /// 该 oid 的对象是否存在（头行探测 + 内容旁路丢弃；任何类型都算存在）。
    pub fn exists(&self, oid: &str) -> Result<bool> {
        validate_oid(oid)?;
        self.stats.requests.fetch_add(1, Ordering::Relaxed);
        let mut pipe = self.acquire()?;
        match probe_via(&mut pipe, oid) {
            Ok(Probe::Object { size, .. }) => {
                self.release(pipe);
                self.stats.blobs.fetch_add(1, Ordering::Relaxed);
                self.stats.bytes.fetch_add(size, Ordering::Relaxed);
                Ok(true)
            }
            Ok(Probe::Missing) => {
                self.release(pipe);
                self.stats.missing.fetch_add(1, Ordering::Relaxed);
                Ok(false)
            }
            Err(e) => {
                // 协议状态不明：不归还池（Drop kill 子进程）。
                drop(pipe);
                Err(e)
            }
        }
    }

    /// 按 oid 读取完整 blob 内容（CAS 读路径）。对象 missing 或类型非
    /// blob 报错；大对象请用 [`Self::write_blob_to`] 流式写出。
    pub fn read_blob(&self, oid: &str) -> Result<Vec<u8>> {
        validate_oid(oid)?;
        self.stats.requests.fetch_add(1, Ordering::Relaxed);
        let mut pipe = self.acquire()?;
        match read_blob_via(&mut pipe, oid) {
            Ok(bytes) => {
                let n = bytes.len() as u64;
                self.release(pipe);
                self.stats.blobs.fetch_add(1, Ordering::Relaxed);
                self.stats.bytes.fetch_add(n, Ordering::Relaxed);
                Ok(bytes)
            }
            Err(ReadBlobError::Missing) => {
                self.release(pipe);
                self.stats.missing.fetch_add(1, Ordering::Relaxed);
                Err(Error::NotFound(format!("object {oid} missing")))
            }
            Err(ReadBlobError::Protocol(e)) => {
                drop(pipe);
                Err(e)
            }
            Err(ReadBlobError::NotBlob { ty, size }) => {
                self.release(pipe);
                self.stats.blobs.fetch_add(1, Ordering::Relaxed);
                self.stats.bytes.fetch_add(size, Ordering::Relaxed);
                Err(Error::Cas(format!(
                    "object {oid} is {ty:?}, not a blob ({size} bytes)"
                )))
            }
        }
    }

    /// 按 oid 把 blob 流式写入 `out`，返回写入字节数（= 对象大小）。
    /// 64 KiB 分块拷贝，大对象不再整块进内存；长度与尾随记录分隔符校验
    /// 与 [`Self::read_blob`] 同口径。对象 missing 或类型非 blob 报错。
    pub fn write_blob_to(&self, oid: &str, out: &mut impl std::io::Write) -> Result<u64> {
        validate_oid(oid)?;
        self.stats.requests.fetch_add(1, Ordering::Relaxed);
        let mut pipe = self.acquire()?;
        match stream_blob_via(&mut pipe, oid, out) {
            Ok(len) => {
                self.release(pipe);
                self.stats.blobs.fetch_add(1, Ordering::Relaxed);
                self.stats.bytes.fetch_add(len, Ordering::Relaxed);
                Ok(len)
            }
            Err(ReadBlobError::Missing) => {
                self.release(pipe);
                self.stats.missing.fetch_add(1, Ordering::Relaxed);
                Err(Error::NotFound(format!("object {oid} missing")))
            }
            Err(ReadBlobError::Protocol(e)) => {
                drop(pipe);
                Err(e)
            }
            Err(ReadBlobError::NotBlob { ty, size }) => {
                self.release(pipe);
                self.stats.blobs.fetch_add(1, Ordering::Relaxed);
                self.stats.bytes.fetch_add(size, Ordering::Relaxed);
                Err(Error::Cas(format!(
                    "object {oid} is {ty:?}, not a blob ({size} bytes)"
                )))
            }
        }
    }

    /// 回收全部空闲管道（kill 其 `git cat-file` 子进程）；活跃请求不受
    /// 影响，归还时若空闲列表已满同样弃管。长期驻留进程空闲期调用。
    pub fn shutdown_idle(&self) {
        let mut state = self.state.lock();
        state.idle.clear();
        self.idle_wake.notify_all();
    }

    /// 取一条空闲管道，或并发额度未满时拉起新 worker；额度满则阻塞等待
    /// 归还。成功路径必须以 [`Self::release`] 归还或 drop 弃管。
    fn acquire(&self) -> Result<Pipe> {
        let mut state = self.state.lock();
        loop {
            if let Some(pipe) = state.idle.pop() {
                state.active += 1;
                return Ok(pipe);
            }
            if state.active < self.max_workers {
                state.active += 1;
                drop(state);
                return match spawn_pipe(&self.repo) {
                    Ok(pipe) => Ok(pipe),
                    Err(e) => {
                        self.retire_slot();
                        Err(e)
                    }
                };
            }
            self.idle_wake.wait(&mut state);
        }
    }

    /// 仅释放并发额度（spawn 失败、无管道可回收）。
    fn retire_slot(&self) {
        let mut state = self.state.lock();
        state.active -= 1;
        self.idle_wake.notify_one();
    }

    fn release(&self, pipe: Pipe) {
        let mut state = self.state.lock();
        state.active -= 1;
        if state.idle.len() < self.max_workers {
            state.idle.push(pipe);
        }
        // 超出空闲上限的管道直接丢弃（Drop kill 子进程），池不膨胀。
        self.idle_wake.notify_one();
    }
}

fn spawn_pipe(repo: &Path) -> Result<Pipe> {
    let mut child = wtfs_core::git_command()
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| Error::Git(format!("spawn git cat-file --batch failed: {e}")))?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let missing = if stdin.is_none() {
        Some("cat-file stdin unavailable")
    } else if stdout.is_none() {
        Some("cat-file stdout unavailable")
    } else {
        None
    };
    if let Some(msg) = missing {
        // 半成品进程不遗留：回收后报错（Pipe 的 Drop 只覆盖构造完成态）。
        let _ = child.kill();
        let _ = child.wait();
        return Err(Error::Git(msg.into()));
    }
    Ok(Pipe {
        child,
        stdin: stdin.unwrap(),
        stdout: BufReader::with_capacity(128 * 1024, stdout.unwrap()),
    })
}

#[derive(Debug)]
enum ReadBlobError {
    /// 对象库里没有该 oid（协议完整，管道可继续复用）。
    Missing,
    /// 对象存在但类型非 blob（内容已旁路丢弃，管道可继续复用）。
    NotBlob { ty: String, size: u64 },
    /// 协议/IO 层失败（管道状态不明，调用方必须弃管）。
    Protocol(Error),
}

impl From<std::io::Error> for ReadBlobError {
    fn from(e: std::io::Error) -> Self {
        ReadBlobError::Protocol(Error::Io(e))
    }
}

impl From<Error> for ReadBlobError {
    fn from(e: Error) -> Self {
        ReadBlobError::Protocol(e)
    }
}

/// 单次协议交互：发请求 → 头行 → 读体（blob 返回内容，其余按枚举）。
fn read_blob_via(pipe: &mut Pipe, oid: &str) -> std::result::Result<Vec<u8>, ReadBlobError> {
    let header = request_header(pipe, oid)?;
    let (ty, size) = match header {
        Header::Missing => return Err(ReadBlobError::Missing),
        Header::Object { ty, size } => (ty, size),
    };
    if ty != "blob" {
        drain(&mut pipe.stdout, size)?;
        return Err(ReadBlobError::NotBlob { ty, size });
    }
    let mut buf = Vec::with_capacity(size.min(64 * 1024 * 1024) as usize);
    (&mut pipe.stdout).take(size).read_to_end(&mut buf)?;
    if buf.len() as u64 != size {
        return Err(ReadBlobError::Protocol(Error::Cas(format!(
            "object {oid}: short read {}/{} bytes; pipe reset",
            buf.len(),
            size
        ))));
    }
    let mut lf = [0u8; 1];
    pipe.stdout.read_exact(&mut lf)?;
    if lf[0] != b'\n' {
        return Err(ReadBlobError::Protocol(Error::Cas(format!(
            "object {oid}: missing record terminator; pipe reset"
        ))));
    }
    Ok(buf)
}

/// 流式协议交互：发请求 → 头行 → 64 KiB 分块拷贝体到 `out` → 尾随
/// `\n`。`out` 写失败同样按协议失败处理（读端已消费部分字节，管道弃管）。
fn stream_blob_via(
    pipe: &mut Pipe,
    oid: &str,
    out: &mut impl std::io::Write,
) -> std::result::Result<u64, ReadBlobError> {
    let header = request_header(pipe, oid)?;
    let (ty, size) = match header {
        Header::Missing => return Err(ReadBlobError::Missing),
        Header::Object { ty, size } => (ty, size),
    };
    if ty != "blob" {
        drain(&mut pipe.stdout, size)?;
        return Err(ReadBlobError::NotBlob { ty, size });
    }
    let mut buf = [0u8; 64 * 1024];
    let mut remaining = size;
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        pipe.stdout.read_exact(&mut buf[..want])?;
        out.write_all(&buf[..want])?;
        remaining -= want as u64;
    }
    let mut lf = [0u8; 1];
    pipe.stdout.read_exact(&mut lf)?;
    if lf[0] != b'\n' {
        return Err(ReadBlobError::Protocol(Error::Cas(format!(
            "object {oid}: missing record terminator; pipe reset"
        ))));
    }
    Ok(size)
}

/// exists 用的探测：头行 + 内容旁路丢弃。
fn probe_via(pipe: &mut Pipe, oid: &str) -> Result<Probe> {
    let header = request_header(pipe, oid)?;
    match header {
        Header::Missing => Ok(Probe::Missing),
        Header::Object { ty, size } => {
            drain(&mut pipe.stdout, size)?;
            Ok(Probe::Object { ty, size })
        }
    }
}

/// 发请求读头行；协议层失败向上传播（调用方弃管）。
fn request_header(pipe: &mut Pipe, oid: &str) -> Result<Header> {
    pipe.stdin.write_all(oid.as_bytes())?;
    pipe.stdin.write_all(b"\n")?;
    pipe.stdin.flush()?;
    let mut line = Vec::new();
    pipe.stdout.read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(Error::Cas(format!(
            "cat-file: incomplete header for {oid} (child died?)"
        )));
    }
    line.pop();
    parse_header(&line).ok_or_else(|| {
        Error::Cas(format!(
            "cat-file: unparseable header {:?} for {oid}",
            String::from_utf8_lossy(&line)
        ))
    })
}

enum Header {
    /// `<oid> <type> <size>`；type 为 blob/tree/commit/tag 之一。
    Object { ty: String, size: u64 },
    /// `<oid> missing`。
    Missing,
}

fn parse_header(line: &[u8]) -> Option<Header> {
    let text = std::str::from_utf8(line).ok()?;
    let mut parts = text.split(' ');
    let oid = parts.next()?;
    if oid.len() != 40 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let second = parts.next()?;
    if second == "missing" {
        return Some(Header::Missing);
    }
    let size = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Header::Object {
        ty: second.to_string(),
        size: size.parse().ok()?,
    })
}

/// 旁路丢弃 `size` 字节 + 尾随记录分隔符（exists/非 blob 路径）。
fn drain(stdout: &mut BufReader<ChildStdout>, size: u64) -> Result<()> {
    let mut remaining = size;
    let mut buf = [0u8; 16 * 1024];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        stdout.read_exact(&mut buf[..want])?;
        remaining -= want as u64;
    }
    let mut lf = [0u8; 1];
    stdout.read_exact(&mut lf)?;
    Ok(())
}

impl std::fmt::Debug for CatFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatFile")
            .field("repo", &self.repo)
            .field("max_workers", &self.max_workers)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_parse() {
        let h = parse_header(b"e69de29bb2d1d6434b8b29ae775ad8c2e48c5391 blob 0").unwrap();
        match h {
            Header::Object { ty, size } => {
                assert_eq!(ty, "blob");
                assert_eq!(size, 0);
            }
            Header::Missing => panic!("expected object"),
        }
        let h = parse_header(b"e69de29bb2d1d6434b8b29ae775ad8c2e48c5391 missing").unwrap();
        assert!(matches!(h, Header::Missing));
        assert!(parse_header(b"garbage").is_none());
        assert!(parse_header(b"short blob 1 x").is_none());
    }
}
