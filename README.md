# WorktreeFS × Kimi Code 集成（插件 + 版本化补丁）

本孤儿分支 `kimi-code` 统一承载 **WorktreeFS (`wtfs`) 与 Kimi Code 的跨平台集成产物**，同时服务 Windows（`master` 分支）与 Linux（`linux` 分支）两端：

1. **Kimi Code 轻量插件**（根目录 `kimi.plugin.json`）：零常驻 MCP 进程，提供补丁升级失效自动检测、`TowerMerge` 后自动模板预热、`TowerTeardown` 后自动 `wtfs gc`、`/wtfs:*` 快捷斜杠命令以及按需加载的 `wtfs` Skill。
2. **版本化 `dist/main.mjs` 补丁**（`patches/<version>/`）：驱动 Kimi Code 底层 Tower `worktreeAdd` / `worktreeRemove` / `isRegisteredWorktree` 透明接入 `wtfs`；Windows 与 Linux 共用完全相同的补丁与 SHA-256。

## 目录结构

```text
.
├── kimi.plugin.json               # Kimi Code 插件清单（根目录直连 /plugins install）
├── README.md
├── hooks/
│   ├── check-patch.mjs            # UserPromptSubmit（每会话一次）检测补丁是否被升级覆盖
│   ├── post-tower-merge.mjs       # TowerMerge 后自动 wtfs template update --base HEAD（仅非 Windows；Windows CAS 无需模板）
│   └── post-tower-teardown.mjs    # TowerTeardown 后自动 wtfs gc
├── commands/
│   ├── status.md                  # /wtfs:status
│   ├── gc.md                      # /wtfs:gc
│   ├── warmup.md                  # /wtfs:warmup
│   └── check-patch.md             # /wtfs:check-patch
├── skills/
│   └── wtfs/SKILL.md              # 按需加载：CoW 缓存意识、排障与补丁操作指引
└── patches/
    ├── 2.5.0/
    │   ├── wtfs-backend.patch
    │   └── sha256.txt
    ├── 2.8.1/
    │   ├── wtfs-backend.patch
    │   └── sha256.txt
    ├── 2.9.0/
    │   ├── wtfs-backend.patch
    │   └── sha256.txt
    └── 2.9.1/
        ├── wtfs-backend.patch
        └── sha256.txt
```

---

## 一、安装插件

在 Kimi Code TUI 中直接从本分支安装（或从本地检出目录安装）：

```text
# 从 GitHub 分支直接安装
/plugins install https://github.com/<owner>/WorktreeFS/tree/kimi-code

# 或从本地目录安装
/plugins install /path/to/WorktreeFS-kimi-code-branch

# 安装后生效
/reload
```

安装后即可使用：
- `/wtfs:status` — 查看当前仓库 CoW 探测结果、模板缓存与活跃 `wt-*` worktree
- `/wtfs:warmup [ref]` — 预热或刷新指定基线（默认 `HEAD`）的 CoW 模板
- `/wtfs:gc [--dry-run]` — 清理 dead `wt-*` 目录与过期模板
- `/wtfs:check-patch` — 检查本机 Kimi Code 版本与 `dist/main.mjs` 补丁状态

---

## 二、版本化补丁（`patches/<version>/`）

插件本身负责感知、运维与自动化钩子，底层 `TowerSpawn` worktree 创建加速仍依赖对对应版本 `dist/main.mjs` 应用补丁。

### 版本索引

| Kimi Code 版本 | pristine `dist/main.mjs` SHA-256 | patched `dist/main.mjs` SHA-256 | 说明 |
|---|---|---|---|
| `2.9.1` | `0161c51fdc97182ef956798ba042a264a0db16f9b4ef0d1803b2533a0a8ac8a7` | `6567ffb6e9e74ac3b9ff72abd8d2c3d1efdaad1a33d323a5e9f093ed99df9931` | 跨 Windows/Linux；`HostFileSystem.realpath`（1544 行）+ `protocol/git.ts`（270993 行） |
| `2.9.0` | `eaafdaec8630b4fdaf7e7c4ca65a36f9a2957680c3b3ab9c106790e6f4ed84e8` | `e22ad996a51f5ab27e57385dd2ddf65c5b00da46afa42cb60ecee3baad291b95` | 跨 Windows/Linux；`HostFileSystem.realpath`（1544 行）+ `protocol/git.ts`（270981 行） |
| `2.8.1` | `8239be59316fde21d7fb24d9bfffab934033d0c6f21c0a5d9e3be3fa774a3ec4` | `6a7b7456eba8cd9dd6ec9cab9710fdebcb3bdaae7d9e4e053ef3b423c7c0a5d9` | 跨 Windows/Linux；`HostFileSystem.realpath`（1562 行）+ `protocol/git.ts`（264467 行） |
| `2.5.0` | `acd6894e2e2db50d37c449eefe9d3549a177bd2d12cf17a8e1da94c60eb359f` | `937a748ecb538668a675dc0ab0ac56296c6ea9ca305b2a5a95bb4509e43328f8` | 早期版本：`protocol/git.ts` wtfs 后端与 `isRegisteredWorktree` 回退 |

### 应用补丁

默认包路径（mise）：
- Linux：`~/.local/share/mise/installs/npm-moonshot-ai-kimi-code/latest/node_modules/@moonshot-ai/kimi-code`
- Windows：`%LOCALAPPDATA%\mise\installs\npm-moonshot-ai-kimi-code\latest\node_modules\@moonshot-ai\kimi-code`

```bash
VER="2.9.1"
PKG="$HOME/.local/share/mise/installs/npm-moonshot-ai-kimi-code/latest/node_modules/@moonshot-ai/kimi-code"

# 1. 核对 pristine 哈希并备份
sha256sum "$PKG/dist/main.mjs"
cp --preserve=mode,timestamps "$PKG/dist/main.mjs" "$PKG/dist/main.mjs.wtfs-backup"

# 2. 对独立副本打补丁再原子替换（断开硬链接、避免影响运行中进程）
STAGE=$(mktemp -d "$PKG/dist/.wtfs-stage-XXXXXX")
mkdir -p "$STAGE/dist"
cp "$PKG/dist/main.mjs" "$STAGE/dist/main.mjs"
patch --fuzz=0 -p1 -d "$STAGE" --batch < "patches/$VER/wtfs-backend.patch"
chmod --reference="$PKG/dist/main.mjs" "$STAGE/dist/main.mjs"
mv -f "$STAGE/dist/main.mjs" "$PKG/dist/main.mjs"
rm -rf "$STAGE"

# 3. 核对 patched 哈希（须与 patches/<ver>/sha256.txt 第二行一致）
sha256sum "$PKG/dist/main.mjs"
node --check "$PKG/dist/main.mjs"
```

### 恢复 pristine

```bash
cp "$PKG/dist/main.mjs.wtfs-backup" "$PKG/dist/main.mjs"
```

### 升级 Kimi Code 注意事项

- 升级会覆盖 `dist/main.mjs`，插件的 `UserPromptSubmit` hook 会在新会话首轮自动检测并提醒。
- 禁止跨版本套用补丁；升级后针对新版本 pristine `dist/main.mjs` 生成 `patches/<新版本>/wtfs-backend.patch` 与 `sha256.txt` 并提交至本分支。
