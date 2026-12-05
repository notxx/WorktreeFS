//! 受控 `git` 子进程执行层。
//!
//! 所有对 git 的调用必须经本模块，保证三件事：
//!
//! - **环境隔离**：剥离父进程全部 `GIT_*` 环境变量（`GIT_DIR`/`GIT_WORK_TREE`/
//!   `GIT_INDEX_FILE` 等会劫持受控调用的目标仓库），并设 `GIT_TERMINAL_PROMPT=0`
//!   禁止交互式凭据提示挂死（规格 §3.4 第 2 步）。
//! - **超时保护**：默认 [`DEFAULT_GIT_TIMEOUT`]（60s），超时 SIGKILL 并返回
//!   [`WtfsError::GitTimeout`]，杜绝单个 git 调用挂死整个 CLI。
//! - **防 pipe 死锁**：stdout/stderr 由独立线程并发排空——`git ls-tree -r -z` 等
//!   大输出场景不会因 64KiB pipe buffer 写满、子进程阻塞而与父进程互等死锁。

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{Result, WtfsError};

/// 受控 git 调用的默认超时（60s）。
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// 轮询子进程退出状态的间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// `git worktree list --porcelain` 的单条记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeEntry {
    /// worktree 绝对路径。
    pub path: PathBuf,
    /// HEAD commit sha；bare 主仓无 HEAD 时为 `None`。
    pub head: Option<String>,
    /// 检出分支名（已剥 `refs/heads/` 前缀）；detached 为 `None`。
    pub branch: Option<String>,
    /// 是否 bare worktree。
    pub bare: bool,
}

/// 主仓库布局：主仓工作根 + git 公共目录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoLayout {
    /// 主仓库工作树根（在子目录或 linked worktree 内调用均归一到此）。
    pub main_root: PathBuf,
    /// `git rev-parse --git-common-dir` 的归一绝对路径（常规仓库即 `<main_root>/.git`）。
    pub git_common_dir: PathBuf,
}

/// `run_command_with_timeout` 的采集结果。
#[derive(Clone, Debug)]
pub struct GitOutput {
    /// 进程退出码；被信号杀死时为 `None`。
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl GitOutput {
    /// 是否正常退出（exit 0）。
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// 构造环境已隔离的 `git` [`Command`]：不继承父进程任何 `GIT_*` 变量，
/// 并设 `GIT_TERMINAL_PROMPT=0`。调用方按需追加参数与工作目录。
pub fn git_command() -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(&key);
        }
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

/// 带超时地执行给定 [`Command`]，stdout/stderr 由独立线程并发排空后采集返回。
///
/// - stdin 置为 null，杜绝子进程意外等待交互输入；
/// - 超时到达时 SIGKILL 子进程并返回 [`WtfsError::GitTimeout`]；此时**不等待**
///   排空线程退出——孙进程（shell 别名、hook、ssh/凭据助手）可能继承了管道写端，
///   阻塞 join 会被其挂死，故直接 detach 排空线程立即返回；
/// - 成功路径同样**有界收集**：子进程 exit 后若排空线程迟迟收不到 EOF（孙进程
///   持有管道写端，如 post-checkout hook 后台进程），在剩余时间预算内等待，超限
///   即 detach 并返回 [`WtfsError::GitTimeout`]，绝不无限阻塞；
/// - stdout/stderr 已自动置为 piped，由本函数接管。
pub fn run_command_with_timeout(mut cmd: Command, timeout: Duration) -> Result<GitOutput> {
    let display = command_display(&cmd);
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(WtfsError::GitNotFound);
        }
        Err(err) => return Err(WtfsError::Io(err)),
    };

    let mut stdout_pipe = child.stdout.take().expect("stdout 已置为 piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr 已置为 piped");
    let (stdout_tx, stdout_rx) = mpsc::channel();
    let (stderr_tx, stderr_rx) = mpsc::channel();
    let stdout_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        let _ = stdout_tx.send(buf);
    });
    let stderr_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        let _ = stderr_tx.send(buf);
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    // 不 join：孙进程（shell 别名/hook/凭据助手）可能仍持有管道写端，
                    // join 会无限阻塞；detach 排空线程立即返回（P2-1）。
                    drop(stdout_reader);
                    drop(stderr_reader);
                    return Err(WtfsError::GitTimeout {
                        command: display,
                        timeout_secs: timeout.as_secs(),
                    });
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(stdout_reader);
                drop(stderr_reader);
                return Err(WtfsError::Io(err));
            }
        }
    };

    // 成功路径有界收集（P2-1 续）：总时间预算不超过 timeout。
    let deadline = started + timeout;
    let (stdout, stderr) = match (
        bounded_drain(&stdout_rx, deadline),
        bounded_drain(&stderr_rx, deadline),
    ) {
        (Some(stdout), Some(stderr)) => (stdout, stderr),
        // 任一排空线程超时未 EOF：孙进程持有管道写端；receiver 随返回值 drop，
        // 读线程被 detach（发送失败即静默退出），按超时处理。
        _ => {
            return Err(WtfsError::GitTimeout {
                command: display,
                timeout_secs: timeout.as_secs(),
            });
        }
    };
    Ok(GitOutput {
        code: status.and_then(|s| s.code()),
        stdout,
        stderr,
    })
}

/// 在 `deadline` 前等待单个排空线程的结果：`Some(buf)` = 已收到 EOF 与数据，
/// `None` = 超时未 EOF（调用方应 detach 处理）。
fn bounded_drain(rx: &mpsc::Receiver<Vec<u8>>, deadline: Instant) -> Option<Vec<u8>> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(buf) => Some(buf),
        Err(mpsc::RecvTimeoutError::Timeout) => None,
        Err(mpsc::RecvTimeoutError::Disconnected) => Some(Vec::new()),
    }
}

/// 受控执行 `git [args]`（可选 `cwd` 与超时）：非零退出返回
/// [`WtfsError::GitFailed`]，成功返回采集输出。
fn git_execute<S: AsRef<OsStr>>(
    args: &[S],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<GitOutput> {
    let mut cmd = git_command();
    cmd.args(args.iter().map(|arg| arg.as_ref()));
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let output = run_command_with_timeout(cmd, timeout)?;
    if !output.success() {
        return Err(WtfsError::GitFailed {
            command: args_display(args),
            status: output.code,
            stderr: String::from_utf8_lossy(&output.stderr)
                .trim_end()
                .to_owned(),
        });
    }
    Ok(output)
}

/// 受控执行 `git [args]`，只关心成功与否（丢弃输出）。
pub fn git_run<S: AsRef<OsStr>>(args: &[S], cwd: Option<&Path>, timeout: Duration) -> Result<()> {
    git_execute(args, cwd, timeout).map(|_| ())
}

/// 受控执行 `git [args]`，成功时返回按 UTF-8 解码并去除首尾空白的 stdout。
pub fn git_output<S: AsRef<OsStr>>(
    args: &[S],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<String> {
    let output = git_execute(args, cwd, timeout)?;
    String::from_utf8(output.stdout)
        .map(|s| s.trim().to_owned())
        .map_err(|_| WtfsError::Other("git stdout 不是合法 UTF-8".into()))
}

/// 受控执行 `git [args]`，成功时返回原始 stdout 字节
/// （供 `git ls-tree -r -z`、`cat-file` 等二进制安全场景）。
pub fn git_output_bytes<S: AsRef<OsStr>>(
    args: &[S],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<Vec<u8>> {
    git_execute(args, cwd, timeout).map(|output| output.stdout)
}

/// 校验 `git` 可用并返回其在 PATH 中的路径；找不到返回 [`WtfsError::GitNotFound`]。
pub fn preflight_git() -> Result<PathBuf> {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("git");
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }
    Err(WtfsError::GitNotFound)
}

/// 归一调用目录：在子目录或 linked worktree 内调用均解析到主仓工作根与
/// `git_common_dir`。非 Git 仓库返回 [`WtfsError::NotARepository`]。
///
/// `main_root` 推导（P2-2）：`--git-common-dir` 恰以 `.git` 结名结尾（常规布局）
/// 时取其父目录；`--separate-git-dir` 布局向上找 `.git` 指针文件指向 common_dir
/// 的目录；其余（submodule 等）回退 `--show-toplevel`。
pub fn main_repo_root(cwd: &Path) -> Result<RepoLayout> {
    let top = git_output(
        &["rev-parse", "--show-toplevel"],
        Some(cwd),
        DEFAULT_GIT_TIMEOUT,
    )
    .map_err(|err| match err {
        // `fatal: not a git repository ...`
        WtfsError::GitFailed { .. } => WtfsError::NotARepository(cwd.to_path_buf()),
        other => other,
    })?;
    let top = crate::fs_ops::normalize_path(Path::new(top.as_str()));
    let common_dir = git_output(
        &["rev-parse", "--git-common-dir"],
        Some(cwd),
        DEFAULT_GIT_TIMEOUT,
    )?;
    // 主仓根调用时输出可为相对路径（`.git`），其参照系是**命令的 cwd**（而非进程 cwd）。
    let common_dir_raw = PathBuf::from(common_dir.as_str());
    let common_dir = if common_dir_raw.is_absolute() {
        common_dir_raw
    } else {
        cwd.join(common_dir_raw)
    };
    let common_dir = crate::fs_ops::normalize_path(&common_dir);
    let main_root = resolve_main_root(&common_dir, &top);
    Ok(RepoLayout {
        main_root,
        git_common_dir: common_dir,
    })
}

/// `main_root` 推导（P2-2）：先做 `.git` 指针文件查找——分离 gitdir 恰名为
/// `.git` 时（如 `<store>/proj/.git`）也必须走此路径，否则快捷分支会误取 gitdir
/// 父目录；常规仓 `top/.git` 是目录不会命中指针文件，linked worktree 的指针指向
/// `<common>/worktrees/<id>` 不等于 `common_dir`，都会自然落到 `.git` 结名分支
/// （取父目录）；其余（submodule 等）兜底 `--show-toplevel`。
///
/// 注意不能用 `git worktree list` 首条兜底：实测 git 2.47 在 `--separate-git-dir`
/// 布局下会把 gitdir 本身报告为主 worktree 路径（而非工作树根），恰好得到错误答案。
fn resolve_main_root(common_dir: &Path, top: &Path) -> PathBuf {
    if let Some(root) = main_root_from_gitdir_pointer(top, common_dir) {
        return root;
    }
    if common_dir.file_name() == Some(OsStr::new(".git")) {
        if let Some(parent) = common_dir.parent() {
            if !parent.as_os_str().is_empty() {
                return parent.to_path_buf();
            }
        }
    }
    top.to_path_buf()
}

/// 沿 `start` 向上寻找 `.git` 指针文件内容恰好指向 `common_dir` 的目录
/// （`--separate-git-dir` 布局下主仓根的特征；linked worktree 的指针指向
/// `<common>/worktrees/<id>`，会被跳过，继续向上找到主仓根）。
fn main_root_from_gitdir_pointer(start: &Path, common_dir: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        let dot_git = dir.join(".git");
        if dot_git.is_file() {
            if let Ok(content) = std::fs::read_to_string(&dot_git) {
                if let Some(rest) = content.trim().strip_prefix("gitdir:") {
                    let referenced_raw = PathBuf::from(rest.trim());
                    let referenced = if referenced_raw.is_absolute() {
                        referenced_raw
                    } else {
                        dir.join(referenced_raw)
                    };
                    if crate::fs_ops::normalize_path(&referenced) == common_dir {
                        return Some(dir.to_path_buf());
                    }
                }
            }
        }
        current = dir.parent();
    }
    None
}

/// 查询仓库哈希算法（`git rev-parse --show-object-format`）：`sha1` 或 `sha256`。
pub fn object_format(repo: &Path) -> Result<String> {
    git_output(
        &["rev-parse", "--show-object-format"],
        Some(repo),
        DEFAULT_GIT_TIMEOUT,
    )
}

/// 将任意 rev 解析为完整 commit sha（`git rev-parse --verify <ref>^{commit}`）。
pub fn resolve_commit(repo: &Path, reference: &str) -> Result<String> {
    let spec = format!("{reference}^{{commit}}");
    git_output(
        &["rev-parse", "--verify", &spec],
        Some(repo),
        DEFAULT_GIT_TIMEOUT,
    )
}

/// 判断 `path` 是否为 `repo` 当前注册的 linked worktree
/// （目录已丢失但登记仍在时同样返回 `true`，供 GC 识别 dead 目录）。
pub fn is_registered_worktree(repo: &Path, path: &Path) -> Result<bool> {
    let target = crate::fs_ops::normalize_path(path);
    Ok(list_worktrees(repo)?
        .iter()
        .any(|entry| entry.path == target))
}

/// 解析 `git worktree list --porcelain`。
///
/// 注意（P2-2 实测）：git 2.47 在 `--separate-git-dir` 布局下首条（主 worktree）
/// 的路径会被误报为 gitdir 本身而非工作树根，消费方不应依赖"首条即主仓根"的语义。
pub fn list_worktrees(repo: &Path) -> Result<Vec<WorktreeEntry>> {
    let raw = git_output_bytes(
        &["worktree", "list", "--porcelain"],
        Some(repo),
        DEFAULT_GIT_TIMEOUT,
    )?;
    parse_worktree_list(&raw)
}

/// porcelain 输出解析（纯函数便于测试）。
///
/// 路径含引号等特殊字符时 git 可能输出 C 风格引号串，首版按原样解析（罕见场景）。
fn parse_worktree_list(raw: &[u8]) -> Result<Vec<WorktreeEntry>> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeEntry> = None;
    for line in raw.split(|&b| b == b'\n') {
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "worktree" => {
                if let Some(entry) = current.take() {
                    entries.push(entry);
                }
                current = Some(WorktreeEntry {
                    path: PathBuf::from(value),
                    head: None,
                    branch: None,
                    bare: false,
                });
            }
            "HEAD" => {
                if let Some(entry) = current.as_mut() {
                    entry.head = Some(value.to_owned());
                }
            }
            "branch" => {
                if let Some(entry) = current.as_mut() {
                    entry.branch = Some(
                        value
                            .strip_prefix("refs/heads/")
                            .unwrap_or(value)
                            .to_owned(),
                    );
                }
            }
            "bare" => {
                if let Some(entry) = current.as_mut() {
                    entry.bare = true;
                }
            }
            // `detached`/`locked`/`prunable` 等布尔与提示字段不影响结构，忽略保前向兼容。
            _ => {}
        }
    }
    if let Some(entry) = current.take() {
        entries.push(entry);
    }
    Ok(entries)
}

fn command_display(cmd: &Command) -> String {
    let mut display = cmd.get_program().to_string_lossy().into_owned();
    for arg in cmd.get_args() {
        display.push(' ');
        display.push_str(&arg.to_string_lossy());
    }
    display
}

fn args_display<S: AsRef<OsStr>>(args: &[S]) -> String {
    let mut display = String::from("git");
    for arg in args {
        display.push(' ');
        let arg_lossy = arg.as_ref().to_string_lossy();
        display.push_str(&arg_lossy);
    }
    display
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|md| md.is_file() && md.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// 在临时目录建一个带空提交的最小仓库（受控调用，环境已隔离）。
    fn init_temp_repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_run(
            &["init", "-q", "-b", "main", repo.to_str().unwrap()],
            None,
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        git_run(
            &[
                "-c",
                "user.email=wtfs-test@example.invalid",
                "-c",
                "user.name=wtfs-test",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
            Some(&repo),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        (dir, repo)
    }

    #[test]
    fn preflight_git_finds_executable() {
        let path = preflight_git().unwrap();
        assert!(path.ends_with("git"));
        assert!(is_executable_file(&path));
    }

    #[test]
    fn git_output_runs_version() {
        let version = git_output(&["--version"], None, DEFAULT_GIT_TIMEOUT).unwrap();
        assert!(version.contains("git version"), "实际: {version}");
    }

    #[test]
    fn git_timeout_kills_slow_command() {
        let (_dir, repo) = init_temp_repo();
        // shell 别名（`!` 前缀）执行 sleep，制造必然超时的受控调用；孙进程 `sleep`
        // 会持有管道写端，超时分支若阻塞 join 排空线程将被拖满 0.5s（P2-1）。
        let started = Instant::now();
        let err = git_run(
            &["-c", "alias.wtfs-slow=!sleep 0.5", "wtfs-slow"],
            Some(&repo),
            Duration::from_millis(80),
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            matches!(
                err,
                WtfsError::GitTimeout {
                    timeout_secs: 0,
                    ..
                }
            ),
            "实际错误: {err:?}"
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "超时分支应在 200ms 内返回，实际 {elapsed:?}"
        );
    }

    #[test]
    fn success_path_with_grandchild_pipe_holder_is_bounded() {
        let (_dir, repo) = init_temp_repo();
        // git 本身秒退（exit 0），但 shell 别名后台派生的孙进程 `sleep 2` 持有
        // stdout/stderr 管道写端：成功路径的有界收集不得阻塞 2s（P2-1）。
        let started = Instant::now();
        let err = git_run(
            &["-c", "alias.wtfs-bg=!sh -c 'sleep 2 &'", "wtfs-bg"],
            Some(&repo),
            Duration::from_millis(150),
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            matches!(err, WtfsError::GitTimeout { .. }),
            "排空超限应按 GitTimeout 处理，实际: {err:?}"
        );
        assert!(
            elapsed < Duration::from_millis(400),
            "成功路径收集应在 400ms 内返回，实际 {elapsed:?}"
        );
    }

    #[test]
    fn non_repo_reports_not_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        let err = main_repo_root(dir.path()).unwrap_err();
        assert!(matches!(err, WtfsError::NotARepository(_)), "实际: {err:?}");
    }

    #[test]
    fn main_repo_root_normalizes_worktree_to_main_root() {
        let (_dir, repo) = init_temp_repo();
        git_run(
            &["worktree", "add", "--detach", "wt", "HEAD"],
            Some(&repo),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        let wt = repo.join("wt");
        let layout = main_repo_root(&wt).unwrap();
        assert_eq!(layout.main_root, repo);
        assert_eq!(layout.git_common_dir, repo.join(".git"));
        // 在主仓根调用同样归一。
        let layout = main_repo_root(&repo).unwrap();
        assert_eq!(layout.main_root, repo);
    }

    /// 建一个 `--separate-git-dir` 仓库（gitdir 名可带/不带 `.git` 后缀）。
    fn init_repo_with_separate_gitdir(dir: &Path, repo_name: &str, gitdir_name: &str) -> PathBuf {
        let repo = dir.join(repo_name);
        let sep = dir.join(gitdir_name);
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
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        git_run(
            &[
                "-c",
                "user.email=wtfs-test@example.invalid",
                "-c",
                "user.name=wtfs-test",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
            Some(&repo),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        repo
    }

    #[test]
    fn main_repo_root_with_separate_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        // 同时覆盖不带 `.git` 后缀与带 `xxx.git` 后缀的分离 gitdir（P2-2）。
        for (repo_name, gitdir_name) in [("repo-a", "sep-gitdir"), ("repo-b", "sep2.git")] {
            let repo = init_repo_with_separate_gitdir(dir.path(), repo_name, gitdir_name);
            let sep = dir.path().join(gitdir_name);
            let layout = main_repo_root(&repo).unwrap();
            assert_eq!(layout.main_root, repo, "gitdir={gitdir_name}");
            assert_eq!(
                layout.git_common_dir,
                crate::fs_ops::normalize_path(&sep),
                "gitdir={gitdir_name}"
            );
        }
    }

    #[test]
    fn main_repo_root_with_separate_gitdir_named_dot_git() {
        let dir = tempfile::tempdir().unwrap();
        // 分离 gitdir 本身恰名为 `.git` 且不在 repo 下：若先走 `.git` 结名快捷
        // 分支会误取 store/proj 作主仓根；指针文件查找必须优先（P2-2）。
        let repo = dir.path().join("work/repo");
        std::fs::create_dir_all(&repo).unwrap();
        let sep = dir.path().join("store/proj/.git");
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
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        git_run(
            &[
                "-c",
                "user.email=wtfs-test@example.invalid",
                "-c",
                "user.name=wtfs-test",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
            Some(&repo),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        let layout = main_repo_root(&repo).unwrap();
        assert_eq!(layout.main_root, repo);
        assert_eq!(layout.git_common_dir, crate::fs_ops::normalize_path(&sep));
    }

    #[test]
    fn main_repo_root_from_linked_worktree_with_separate_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        let repo = init_repo_with_separate_gitdir(dir.path(), "repo", "sep3.git");
        let sep = dir.path().join("sep3.git");
        git_run(
            &["worktree", "add", "--detach", "wt", "HEAD"],
            Some(&repo),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        let layout = main_repo_root(&repo.join("wt")).unwrap();
        assert_eq!(layout.main_root, repo);
        assert_eq!(layout.git_common_dir, crate::fs_ops::normalize_path(&sep));
    }

    #[test]
    fn object_format_is_sha1() {
        let (_dir, repo) = init_temp_repo();
        assert_eq!(object_format(&repo).unwrap(), "sha1");
    }

    #[test]
    fn resolve_commit_returns_full_sha() {
        let (_dir, repo) = init_temp_repo();
        let head = git_output(&["rev-parse", "HEAD"], Some(&repo), DEFAULT_GIT_TIMEOUT).unwrap();
        let commit = resolve_commit(&repo, "HEAD").unwrap();
        assert_eq!(commit, head);
        assert_eq!(commit.len(), 40);
        assert!(commit.bytes().all(|b| b.is_ascii_hexdigit()));
        // 解析不了的 ref 返回 GitFailed。
        let err = resolve_commit(&repo, "no-such-ref").unwrap_err();
        assert!(matches!(err, WtfsError::GitFailed { .. }), "实际: {err:?}");
    }

    #[test]
    fn list_worktrees_and_registration() {
        let (dir, repo) = init_temp_repo();
        let entries = list_worktrees(&repo).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, repo);
        assert_eq!(entries[0].branch.as_deref(), Some("main"));
        assert!(!entries[0].bare);

        git_run(
            &["worktree", "add", "--detach", "wt", "HEAD"],
            Some(&repo),
            DEFAULT_GIT_TIMEOUT,
        )
        .unwrap();
        let entries = list_worktrees(&repo).unwrap();
        assert_eq!(entries.len(), 2);
        let linked = entries
            .iter()
            .find(|entry| entry.path == repo.join("wt"))
            .expect("linked worktree 应在列表中");
        assert!(linked.branch.is_none(), "detached 无分支");
        assert!(linked.head.is_some());

        assert!(is_registered_worktree(&repo, &repo.join("wt")).unwrap());
        assert!(!is_registered_worktree(&repo, &dir.path().join("elsewhere")).unwrap());
    }

    #[test]
    fn parse_worktree_list_handles_all_fields() {
        let raw = b"worktree /repo\n\
HEAD 1111111111111111111111111111111111111111\n\
branch refs/heads/main\n\
\n\
worktree /repo/.tower/worktrees/wt-1\n\
HEAD 2222222222222222222222222222222222222222\n\
detached\n\
\n\
worktree /bare-repo\n\
bare\n\
\n";
        let entries = parse_worktree_list(raw).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].branch.as_deref(), Some("main"));
        assert_eq!(
            entries[0].head.as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        assert!(entries[1].branch.is_none());
        assert_eq!(
            entries[1].path,
            PathBuf::from("/repo/.tower/worktrees/wt-1")
        );
        assert!(entries[2].bare);
        assert!(entries[2].head.is_none());
    }

    #[test]
    fn parse_worktree_list_empty_input() {
        assert!(parse_worktree_list(b"").unwrap().is_empty());
    }
}
