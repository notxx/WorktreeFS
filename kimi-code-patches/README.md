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

## 2.5.0

目标文件（mise 安装，`latest` 是 2.5.0 的符号链接）：

```
C:\Users\notxx\AppData\Local\mise\installs\npm-moonshot-ai-kimi-code\latest\node_modules\@moonshot-ai\kimi-code\dist\main.mjs
```

补丁内容：

- `wtfsBackendFor` / `wtfsRun` / `wtfsName`：`KIMI_WORKTREE_BACKEND=auto|wtfs|git` 时探测并改走 `wtfs worktree-add/remove`。
- `worktreeAdd` / `worktreeAddNewBranch` / `worktreeRemove`：失败回落后先检查分支/worktree 是否已部分创建，有残留则拒绝回落。
- `execFile` / `execFileSync`：加 `windowsHide: true`，避免 Kimi 拉起 wtfs 时闪窗。
- `isRegisteredWorktree`：wtfs 模式下先调 `wtfs worktree-status` 判定；命令不可用时回退 `path.resolve`——WinFSP 目录挂载下 libuv 的异步 `realpath` 会稳定返回 `UNKNOWN`，会导致 `TowerTeardown` / `TowerMerge` / `TowerRebase` 的 worktree 校验失败。

### 应用

先确认版本一致，并确认 `dist/main.mjs` 是未打补丁的 pristine 版本（对照 `sha256.txt`）。备份：

```bash
PKG="/c/Users/notxx/AppData/Local/mise/installs/npm-moonshot-ai-kimi-code/latest/node_modules/@moonshot-ai/kimi-code"
cp "$PKG/dist/main.mjs" "$PKG/dist/main.mjs.wtfs-backup"
```

应用（二选一）：

```bash
# GNU patch（Git Bash）
patch -p1 -d "$PKG" --batch < kimi-code-patches/2.5.0/wtfs-backend.patch

# git apply；必须关闭 autocrlf，否则换行会被转成 CRLF
cd "$PKG" && git -c core.autocrlf=false apply -p1 /path/to/kimi-code-patches/2.5.0/wtfs-backend.patch
```

### 恢复

```bash
cp "$PKG/dist/main.mjs.wtfs-backup" "$PKG/dist/main.mjs"
```

这会同时撤销 wtfs backend 与 `windowsHide` 补丁。

### 注意

- 不要跨版本套用补丁；行号与构建产物都可能变化。
- `Kimi Code` 升级会覆盖 `main.mjs`；升级后对新的 pristine 文件重新生成对应版本目录。
- 清理旧备份后重新打补丁前，务必核对 `sha256.txt` 的 pristine 哈希。
