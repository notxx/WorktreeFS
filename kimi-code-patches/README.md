# Kimi Code 补丁

按 Kimi Code 版本保存 `dist/main.mjs` 的本地补丁。补丁只改构建产物，不改源码，升级 Kimi Code 后需要按新版本重新生成。

## 目录约定

```
kimi-code-patches/
  <version>/
    wtfs-backend.patch   # 相对 pristine dist/main.mjs 的统一 diff
    sha256.txt           # 打补丁前后 main.mjs 的 sha256
```

版本号取自 Kimi Code 包：

```bash
kimi --version
# 或
node -p "require('<包目录>/package.json').version"
```

## 2.8.1

目标文件（mise 安装，`latest` 是 2.8.1 的符号链接）：

```
C:\Users\notxx\AppData\Local\mise\installs\npm-moonshot-ai-kimi-code\latest\node_modules\@moonshot-ai\kimi-code\dist\main.mjs
```

补丁内容：

- 与 `2.5.0` 同构的 `protocol/git.ts` 修改（平移至 `264467` 行）：`wtfsBackendFor` / `wtfsRun` / `wtfsName` / `wtfsLeftovers`、`worktreeAdd` / `worktreeAddNewBranch` / `worktreeRemove`、`isRegisteredWorktree` + `realpathOrResolve`、`windowsHide: true`。
- `HostFileSystem.realpath`（`1562` 行）：捕获 WinFSP 目录挂载下 libuv 异步 `realpath` 抛出的 `UNKNOWN` 错误并回退到 `fs.realpathSync`，兜住只读 Bash 免审批路径校验与 Web 文件树/预览。

`sha256.txt`：

- pristine：`8239be59316fde21d7fb24d9bfffab934033d0c6f21c0a5d9e3be3fa774a3ec4`
- patched：`6a7b7456eba8cd9dd6ec9cab9710fdebcb3bdaae7d9e4e053ef3b423c7c0a5d9`

应用 / 恢复命令与下方 `2.5.0` 相同（将补丁路径换为 `kimi-code-patches/2.8.1/wtfs-backend.patch`）。

## 2.5.0

目标文件（mise 旧版本目录 `2.5.0`）：

```
C:\Users\notxx\AppData\Local\mise\installs\npm-moonshot-ai-kimi-code\latest\node_modules\@moonshot-ai\kimi-code\dist\main.mjs
```

补丁内容：

- `wtfsBackendFor` / `wtfsRun` / `wtfsName`：`KIMI_WORKTREE_BACKEND=auto|wtfs|git` 时探测并改走 `wtfs worktree-add/remove`。
- `worktreeAdd` / `worktreeAddNewBranch` / `worktreeRemove`：失败回落后先检查分支/worktree 是否已部分创建，有残留则拒绝回落。
- `execFile` / `execFileSync`：加 `windowsHide: true`，避免 Kimi 拉起 wtfs 时闪窗。
- `isRegisteredWorktree`：wtfs 模式下先调 `wtfs worktree-status` 判定；命令不可用时回退 `path.resolve`——WinFSP 目录挂载下 libuv 的异步 `realpath` 会稳定返回 `UNKNOWN`，会导致 `TowerTeardown` / `TowerMerge` / `TowerRebase` 的 worktree 校验失败。

### 应用

先确认版本一致，再用 `sha256sum` 校验 `dist/main.mjs` 是未打补丁的 pristine
版本：输出必须与 `sha256.txt` 第一行（pristine）完全一致。不一致说明目标
文件已被改动过（旧补丁残留或版本不符），补丁上下文可能错位，此时禁止应用，
先按 `### 恢复` 还原 pristine 再继续。校验通过后备份：

```bash
PKG="/c/Users/notxx/AppData/Local/mise/installs/npm-moonshot-ai-kimi-code/latest/node_modules/@moonshot-ai/kimi-code"
sha256sum "$PKG/dist/main.mjs"
# 必须等于 sha256.txt 第一行：
# acd6894e2e2db50d37c449eefe9d3549a0177bd2d12cf17a8e1da94c60eb359f  pristine dist/main.mjs
cp "$PKG/dist/main.mjs" "$PKG/dist/main.mjs.wtfs-backup"
```

应用（二选一）：

```bash
# GNU patch（Git Bash）；--fuzz=0 禁止模糊匹配：上下文有任何偏移即报错
# 失败，防止补丁打偏位置污染构建产物（patch 默认 fuzz=2 会强行错位套用）
patch --fuzz=0 -p1 -d "$PKG" --batch < kimi-code-patches/2.5.0/wtfs-backend.patch

# git apply；本身零 fuzz，但必须关闭 autocrlf，否则换行会被转成 CRLF
cd "$PKG" && git -c core.autocrlf=false apply -p1 /path/to/kimi-code-patches/2.5.0/wtfs-backend.patch
```

应用后再校验一次：`sha256sum "$PKG/dist/main.mjs"` 应等于 `sha256.txt`
第二行（patched）。

### 恢复

```bash
cp "$PKG/dist/main.mjs.wtfs-backup" "$PKG/dist/main.mjs"
```

这会同时撤销 wtfs backend 与 `windowsHide` 补丁。

### 升级 Kimi Code 前

升级会整体覆盖 `dist/main.mjs`（已打的补丁与旧备份一并失效）：

1. 升级前先按 `### 恢复` 还原 pristine 备份（或确认旧备份已无保留价值再让
   升级覆盖）；
2. 升级后对新的 pristine `main.mjs` 重新 `sha256sum`，并按新版本重新生成
   `kimi-code-patches/<新版本>/wtfs-backend.patch` 与 `sha256.txt`；
3. 不要把旧版本补丁直接套到新构建产物上（行号与上下文都可能变化），配合
   `--fuzz=0` 可让错配直接失败而不是打偏。

### 注意

- 不要跨版本套用补丁；行号与构建产物都可能变化。
- `Kimi Code` 升级会覆盖 `main.mjs`；升级后对新的 pristine 文件重新生成对应版本目录。
- 清理旧备份后重新打补丁前，务必核对 `sha256.txt` 的 pristine 哈希。
