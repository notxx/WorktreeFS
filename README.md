# Kimi Code 补丁（跨平台独立分支）

本孤儿分支统一维护 `@moonshot-ai/kimi-code` 各版本 `dist/main.mjs` 的 WorktreeFS 后端补丁，供 Windows（`master` 分支）与 Linux（`linux` 分支）两端 `wtfs` 客户端**字节级共用**。

`@moonshot-ai/kimi-code` 发布的是跨平台统一的 npm 包，同一版本号在 Windows 与 Linux 上的 pristine `dist/main.mjs` 字节和 SHA-256 完全一致。补丁只改构建产物，不改源码；升级 Kimi Code 后需按新版本生成新的版本目录。

## 目录约定

```text
.
├── README.md
├── 2.5.0/
│   ├── wtfs-backend.patch   # 相对 pristine dist/main.mjs 的统一 diff
│   └── sha256.txt           # 打补丁前后 main.mjs 的 sha256
├── 2.8.1/
│   ├── wtfs-backend.patch
│   └── sha256.txt
└── 2.9.0/
    ├── wtfs-backend.patch
    └── sha256.txt
```

确认本机 Kimi Code 版本号：

```bash
kimi --version
# 或
node -p "require('<包目录>/package.json').version"
```

默认安装路径（mise）：
- Linux：`~/.local/share/mise/installs/npm-moonshot-ai-kimi-code/latest/node_modules/@moonshot-ai/kimi-code`
- Windows：`%LOCALAPPDATA%\mise\installs\npm-moonshot-ai-kimi-code\latest\node_modules\@moonshot-ai\kimi-code`

## 版本索引

| Kimi Code 版本 | pristine `dist/main.mjs` SHA-256 | patched `dist/main.mjs` SHA-256 | 说明 |
|---|---|---|---|
| `2.9.0` | `eaafdaec8630b4fdaf7e7c4ca65a36f9a2957680c3b3ab9c106790e6f4ed84e8` | `e22ad996a51f5ab27e57385dd2ddf65c5b00da46afa42cb60ecee3baad291b95` | 跨 Windows/Linux；`HostFileSystem.realpath`（1544 行）+ `protocol/git.ts`（270981 行） |
| `2.8.1` | `8239be59316fde21d7fb24d9bfffab934033d0c6f21c0a5d9e3be3fa774a3ec4` | `6a7b7456eba8cd9dd6ec9cab9710fdebcb3bdaae7d9e4e053ef3b423c7c0a5d9` | 跨 Windows/Linux；`HostFileSystem.realpath`（1562 行）+ `protocol/git.ts`（264467 行） |
| `2.5.0` | `acd6894e2e2db50d37c449eefe9d3549a177bd2d12cf17a8e1da94c60eb359f` | `937a748ecb538668a675dc0ab0ac56296c6ea9ca305b2a5a95bb4509e43328f8` | 早期版本：`protocol/git.ts` wtfs 后端与 `isRegisteredWorktree` 回退 |

## 补丁行为概览

- `KIMI_WORKTREE_BACKEND=auto|wtfs|git`（默认 `auto`）：调用 `WTFS_BIN ?? "wtfs"` 执行 `wtfs detect --repo <cwd> --json`，仅当 `supported === true` 时走 `wtfs`，不支持（如 Linux ext4/tmpfs 或 Windows 未装 WinFSP）时无感回退原生 `git worktree`。
- `worktreeAdd` / `worktreeAddNewBranch` / `worktreeRemove` / `isRegisteredWorktree`：对应转发到 `wtfs worktree-add` / `worktree-remove` / `worktree-status`；`worktree-add` 失败时先用 `wtfsLeftovers` 校验零残留才允许回退原生 `git`。
- `HostFileSystem.realpath`（2.8.1+）：捕获 Windows WinFSP 挂载下 libuv 异步 `realpath` 抛出的 `UNKNOWN` 错误并回退 `realpathSync`（Linux 上无副作用）。
- `windowsHide: true`：避免 Windows 下拉起 `wtfs` 时弹出控制台窗口（Linux 上忽略）。

## 应用补丁

先确认版本号与目标 `dist/main.mjs` 的 SHA-256 与对应 `<version>/sha256.txt` 第一行（pristine）完全一致；不一致说明已被改过或版本不匹配，禁止直接套用。

```bash
VER="2.9.0"
# Linux（Windows Git Bash 下改为 /c/Users/<user>/AppData/Local/mise/...）
PKG="$HOME/.local/share/mise/installs/npm-moonshot-ai-kimi-code/latest/node_modules/@moonshot-ai/kimi-code"

# 1. 核对 pristine 哈希并备份
sha256sum "$PKG/dist/main.mjs"
cp "$PKG/dist/main.mjs" "$PKG/dist/main.mjs.wtfs-backup"

# 2. 应用补丁（二选一；均禁止模糊匹配）
patch --fuzz=0 -p1 -d "$PKG" --batch < "$VER/wtfs-backend.patch"
# 或
(cd "$PKG" && git -c core.autocrlf=false apply -p1 "/path/to/repo/$VER/wtfs-backend.patch")

# 3. 核对 patched 哈希（须与 <version>/sha256.txt 第二行一致）
sha256sum "$PKG/dist/main.mjs"
```

## 恢复 pristine

```bash
cp "$PKG/dist/main.mjs.wtfs-backup" "$PKG/dist/main.mjs"
```

## 升级 Kimi Code 注意事项

1. 升级会覆盖 `dist/main.mjs`，升级前先还原 pristine 备份。
2. 禁止跨版本套用补丁；升级后针对新版本的 pristine `dist/main.mjs` 生成新的 `<新版本>/wtfs-backend.patch` 与 `sha256.txt` 并提交到本分支。
