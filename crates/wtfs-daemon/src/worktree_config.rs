//! worktree git 配置写入（spec §6.3.5，M4 任务）。
//!
//! * `<common>/worktrees/<name>/config.worktree`：`core.checkStat=minimal`、
//!   `core.trustctime=false`、`core.untrackedCache=false`——index stat 与 FS
//!   固定 stat 对齐，并关闭 mtime/untracked 缓存，`git status` 不误报。
//! * `<common>/config`：`extensions.worktreeConfig = true`——git 只在扩展开启
//!   时读取 config.worktree（该键必须位于主仓库 common config）。
//!
//! 无 git CLI 依赖：直接做幂等的 INI 追加。git config 允许同名 section 重复
//! 出现（后者覆盖前者），因此“缺 key 或已有值漂移就整段追加”始终安全；
//! 已有的自定义 key 与其他 section 原样保留。
//!
//! 并发与健壮性（多项目加固）：读改写全程持 `wtfs_core::FileLock`
//! （`*.wtfs-lock`，5s 超时）防并发写互相覆盖；临时文件带 `<pid>-<seq>` 唯一
//! 后缀；`MoveFileExW` 遇杀软瞬时占用（ACCESS_DENIED / SHARING_VIOLATION）
//! 最多重试 5 × 30ms。

use std::io::Write as _;
use std::os::windows::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING};

use wtfs_core::FileLock;

/// config.worktree 必须包含的三项（key → 值）。
pub const REQUIRED_KEYS: [(&str, &str); 3] = [
    ("checkStat", "minimal"),
    ("trustctime", "false"),
    ("untrackedCache", "false"),
];

/// 配置读改写的跨进程互斥锁超时。
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// `MoveFileExW` 瞬时占用的重试次数与间隔（杀软扫描目标文件的典型窗口）。
const MOVE_RETRY_ATTEMPTS: u32 = 5;
const MOVE_RETRY_DELAY: Duration = Duration::from_millis(30);

/// raw Win32 错误码（std 不暴露常量）：目标被另一进程打开 / 拒绝访问。
const ERROR_ACCESS_DENIED_RAW: u32 = 5;
const ERROR_SHARING_VIOLATION_RAW: u32 = 32;

/// 进程内临时文件序号（跨进程由 pid 区分，避免并发写互踩临时文件）。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 确保 `gitdir/config.worktree`（gitdir = `<common>/worktrees/<name>`）
/// 含全部三项且值未漂移。幂等；返回是否发生了写入（新建或追加）。
pub fn write_worktree_config(gitdir: &Path) -> std::io::Result<bool> {
    let path = gitdir.join("config.worktree");
    let _lock = FileLock::acquire_timeout(&path.with_extension("wtfs-lock"), LOCK_TIMEOUT)?;
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    if has_all_required_values(&existing) {
        return Ok(false);
    }
    let mut content = existing;
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(&core_section());
    write_atomic(&path, &content)?;
    Ok(true)
}

/// 确保 common config 的 `extensions.worktreeConfig` 最后生效值为 `true`。
/// 幂等；返回是否写入。
pub fn ensure_worktree_config_extension(common_config: &Path) -> std::io::Result<bool> {
    let _lock = FileLock::acquire_timeout(
        &common_config.with_extension("wtfs-lock"),
        LOCK_TIMEOUT,
    )?;
    let existing = std::fs::read_to_string(common_config).unwrap_or_default();
    if last_section_value(&existing, "extensions", "worktreeConfig")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return Ok(false);
    }
    let mut content = existing;
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str("[extensions]\n\tworktreeConfig = true\n");
    write_atomic(common_config, &content)?;
    Ok(true)
}

/// 规范的 `[core]` 三项 section 文本。
fn core_section() -> String {
    let mut s = String::from("[core]\n");
    for (key, value) in REQUIRED_KEYS {
        s.push_str(&format!("\t{key} = {value}\n"));
    }
    s
}

/// 三个必需 key 是否都已出现且最后一次生效值与要求一致（git config 对重复
/// key 取最后一个，因此按最后一次出现判定；大小写不敏感）。
fn has_all_required_values(text: &str) -> bool {
    REQUIRED_KEYS.iter().all(|(key, value)| {
        last_value_of_key(text, key).is_some_and(|v| v.eq_ignore_ascii_case(value))
    })
}

/// key 的最后一次生效值（任意 section 下、大小写不敏感；M0 的 config.worktree
/// 只有 git 与本模块写入，跨 section 误判不会发生）。
fn last_value_of_key(text: &str, key: &str) -> Option<String> {
    let mut last = None;
    for line in text.lines() {
        let code = strip_comment(line).trim();
        if let Some((k, v)) = code.split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                last = Some(v.trim().to_string());
            }
        }
    }
    last
}

/// 指定 section（含子节归属、key 大小写不敏感）内 key 的最后一次生效值。
fn last_section_value(text: &str, section: &str, key: &str) -> Option<String> {
    let mut current: Option<String> = None;
    let mut value: Option<String> = None;
    for line in text.lines() {
        let code = strip_comment(line).trim();
        if code.starts_with('[') {
            let name = code
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim();
            // section 名可能带子节：`extensions "media"` → 取首词。
            current = name
                .split_whitespace()
                .next()
                .map(|n| n.trim_matches('"').to_string());
        } else if current.as_deref() == Some(section) && line_has_key(code, key) {
            value = line_value(code);
        }
    }
    value
}

/// 行内是否为 `key = ...`（剥离 `;`/`#` 注释，key 大小写不敏感）。
fn line_has_key(line: &str, key: &str) -> bool {
    let code = strip_comment(line).trim();
    match code.split_once('=') {
        Some((k, _)) => k.trim().eq_ignore_ascii_case(key),
        None => false,
    }
}

/// 行内 `=` 之后的值（已 trim）。
fn line_value(line: &str) -> Option<String> {
    line.split_once('=').map(|(_, v)| v.trim().to_string())
}

fn strip_comment(line: &str) -> &str {
    match line.find([';', '#']) {
        Some(idx) => &line[..idx],
        None => line,
    }
}

/// `windows::core::Error` 的 HRESULT → Win32 错误码（非 win32 设施返回 0）。
fn win32_code(e: &windows::core::Error) -> u32 {
    let hr = e.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 {
        hr & 0xFFFF
    } else {
        0
    }
}

/// 杀软等外部进程的瞬时占用：ACCESS_DENIED / SHARING_VIOLATION → 值得重试。
fn is_transient_move_block(e: &windows::core::Error) -> bool {
    matches!(
        win32_code(e),
        ERROR_ACCESS_DENIED_RAW | ERROR_SHARING_VIOLATION_RAW
    )
}

/// `<pid>-<seq>` 唯一后缀的临时文件路径（并发写不互踩）。
fn unique_tmp_path(path: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    path.with_file_name(format!("{name}.{}-{seq}.wtfs-tmp", std::process::id()))
}

/// 写临时文件后用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` 原子替换——
/// rename 语义直接覆盖目标，不存在“先删后改名”的中间丢文件窗口
/// （评审 P3；崩溃时最多残留 .wtfs-tmp 临时文件）。杀软瞬时占用目标时
/// 短暂重试（最多 [`MOVE_RETRY_ATTEMPTS`] × [`MOVE_RETRY_DELAY`]）。
fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = unique_tmp_path(path);
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(content.as_bytes())?;
        file.flush()?;
    }
    let from: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut attempt = 0;
    loop {
        let replaced = unsafe {
            MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), MOVEFILE_REPLACE_EXISTING)
        };
        match replaced {
            Ok(()) => return Ok(()),
            Err(e) if is_transient_move_block(&e) && attempt + 1 < MOVE_RETRY_ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(MOVE_RETRY_DELAY);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(std::io::Error::from_raw_os_error(win32_code(&e) as i32));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn gitdir(dir: &Path) -> PathBuf {
        dir.join("worktrees").join("wt-1")
    }

    #[test]
    fn creates_canonical_config_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let git = gitdir(dir.path());
        std::fs::create_dir_all(&git).unwrap();

        assert!(write_worktree_config(&git).unwrap());
        let content = std::fs::read_to_string(git.join("config.worktree")).unwrap();
        for (key, value) in REQUIRED_KEYS {
            assert!(content.contains(&format!("{key} = {value}")), "missing {key}");
        }

        // 第二次调用不再写。
        assert!(!write_worktree_config(&git).unwrap());
        assert_eq!(
            std::fs::read_to_string(git.join("config.worktree")).unwrap(),
            content
        );
    }

    #[test]
    fn appends_missing_keys_and_preserves_existing() {
        let dir = tempfile::tempdir().unwrap();
        let git = gitdir(dir.path());
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("config.worktree"), "[core]\n\tbare = false\n").unwrap();

        write_worktree_config(&git).unwrap();
        let content = std::fs::read_to_string(git.join("config.worktree")).unwrap();
        assert!(content.contains("bare = false"), "已有 key 必须保留");
        for (key, value) in REQUIRED_KEYS {
            assert!(content.contains(&format!("{key} = {value}")));
        }
    }

    #[test]
    fn partial_keys_are_completed() {
        let dir = tempfile::tempdir().unwrap();
        let git = gitdir(dir.path());
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(
            git.join("config.worktree"),
            "; comment\n[core]\n\tcheckStat = minimal\n",
        )
        .unwrap();
        write_worktree_config(&git).unwrap();
        let content = std::fs::read_to_string(git.join("config.worktree")).unwrap();
        assert!(content.to_ascii_lowercase().contains("trustctime = false"));
        assert!(content.to_ascii_lowercase().contains("untrackedcache = false"));
    }

    #[test]
    fn value_drift_is_corrected_by_appending() {
        let dir = tempfile::tempdir().unwrap();
        let git = gitdir(dir.path());
        std::fs::create_dir_all(&git).unwrap();
        // 值全部漂移（checkStat 错值 + trustctime 显式 true）。
        std::fs::write(
            git.join("config.worktree"),
            "[core]\n\tcheckStat = stat\n\ttrustctime = true\n\tuntrackedCache = normal\n",
        )
        .unwrap();

        assert!(write_worktree_config(&git).unwrap(), "值漂移必须触发追加");
        let content = std::fs::read_to_string(git.join("config.worktree")).unwrap();
        // 原始行保留（不 rewrite），标准段追加在尾部（git 后者生效）。
        assert!(content.contains("checkStat = stat"));
        assert!(has_all_required_values(&content), "追加后最后生效值达标");
        assert!(content.rfind("[core]").unwrap() > content.find("trustctime = true").unwrap());

        // 修正后的文件再次调用不再写。
        assert!(!write_worktree_config(&git).unwrap());
    }

    #[test]
    fn partial_value_drift_only_fails_that_key() {
        let text = "[core]\n\tcheckStat = minimal\n\ttrustctime = false\n\tuntrackedCache = true\n";
        assert_eq!(last_value_of_key(text, "checkStat").as_deref(), Some("minimal"));
        assert_eq!(last_value_of_key(text, "trustctime").as_deref(), Some("false"));
        assert_eq!(last_value_of_key(text, "untrackedCache").as_deref(), Some("true"));
        assert!(!has_all_required_values(text));
        // 重复 key：最后一次生效。
        let dup = "[core]\n\tcheckStat = minimal\n\ttrustctime = true\n\tuntrackedCache = false\n[core]\n\ttrustctime = false\n";
        assert!(has_all_required_values(dup));
    }

    #[test]
    fn extension_flag_written_once_and_scoped_to_section() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        assert!(ensure_worktree_config_extension(&config).unwrap());
        let content = std::fs::read_to_string(&config).unwrap();
        assert!(content.contains("worktreeConfig = true"));
        // 第二次调用幂等。
        assert!(!ensure_worktree_config_extension(&config).unwrap());

        // key 出现在别的 section 下不算数。
        let other = dir.path().join("config2");
        std::fs::write(&other, "[core]\n\tworktreeConfig = false\n").unwrap();
        assert!(ensure_worktree_config_extension(&other).unwrap());
        let content = std::fs::read_to_string(&other).unwrap();
        assert!(content.contains("[extensions]"));
    }

    #[test]
    fn extension_value_drift_is_corrected() {
        let dir = tempfile::tempdir().unwrap();
        // 显式 false：值漂移必须重写为 true。
        let config = dir.path().join("config");
        std::fs::write(&config, "[extensions]\n\tworktreeConfig = false\n").unwrap();
        assert!(ensure_worktree_config_extension(&config).unwrap());
        let content = std::fs::read_to_string(&config).unwrap();
        assert!(content.contains("worktreeConfig = false"), "原值保留");
        assert_eq!(
            last_section_value(&content, "extensions", "worktreeConfig").as_deref(),
            Some("true"),
            "追加段在后，最后生效值必须为 true"
        );
        // 修正后幂等。
        assert!(!ensure_worktree_config_extension(&config).unwrap());

        // 裸 key（隐式 true）无 `=`：视为未达标，追加显式值。
        let bare = dir.path().join("config3");
        std::fs::write(&bare, "[extensions]\n\tworktreeConfig\n").unwrap();
        assert!(ensure_worktree_config_extension(&bare).unwrap());
    }

    #[test]
    fn extension_preserves_existing_config() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::write(
            &config,
            "[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = x\n",
        )
        .unwrap();
        ensure_worktree_config_extension(&config).unwrap();
        let content = std::fs::read_to_string(&config).unwrap();
        assert!(content.contains("repositoryformatversion = 0"));
        assert!(content.contains("url = x"));
        assert!(content.contains("[extensions]"));
    }

    #[test]
    fn tmp_names_are_unique_per_call() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("config");
        let a = unique_tmp_path(&base);
        let b = unique_tmp_path(&base);
        assert_ne!(a, b);
        assert!(a.to_string_lossy().contains(&format!("{}-", std::process::id())));
        assert!(a.to_string_lossy().ends_with(".wtfs-tmp"));
    }
}
