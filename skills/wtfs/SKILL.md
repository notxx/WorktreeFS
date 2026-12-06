---
name: wtfs
description: WorktreeFS (wtfs) operations, CoW build-cache awareness, diagnostics, and Kimi Code patch management across Linux and Windows. Use when inspecting wtfs status, troubleshooting Tower worktrees, managing templates/GC, controlling artifact warmup, or checking/re-applying the Kimi Code dist/main.mjs patch.
---

# WorktreeFS (wtfs)

WorktreeFS accelerates Kimi Code Tower worktrees under `<repo>/.tower/worktrees/wt-*` using copy-on-write:
- **Linux**: Daemonless native kernel CoW (`ioctl(FICLONE)` reflink on XFS/Btrfs/Bcachefs) + direct `DIRC` v2 index synthesis + best-effort build-artifact warmup (`target`, `node_modules`, `.venv`, `.pytest_cache`, `.next/cache`).
- **Windows**: WinFSP overlay (`wtfsd`) + CAS worktree backend with identical CLI contracts.

## Working Inside a wtfs-Accelerated Worktree

1. **Preserve pre-warmed build caches**: Newly created Linux CoW worktrees inherit reflinked copies of `.gitignore`-ignored build directories (`target/`, `node_modules/`, `.venv/`, `.pytest_cache/`, `.next/cache/`) sharing physical extents with the main repo. Do **not** run `cargo clean`, `rm -rf target`, or `rm -rf node_modules` out of habit — incremental builds already work out of the box and wiping caches throws away the CoW speedup.
2. **Temporarily disabling or customizing warmup**:
   - Disable artifact warmup for a run: `WTFS_WARMUP=0`
   - Override warmup directory whitelist: `WTFS_WARMUP_DIRS=target,node_modules`
3. **Forcing backend selection** (when Kimi Code patch is active):
   - `KIMI_WORKTREE_BACKEND=auto` (default: uses `wtfs detect --repo <cwd> --json`, falls back to native `git` if unsupported)
   - `KIMI_WORKTREE_BACKEND=git` (force native `git worktree`)
   - `KIMI_WORKTREE_BACKEND=wtfs` (force `wtfs`)
   - `WTFS_BIN=/path/to/wtfs` (override binary path)

## Common Diagnostics & Maintenance

- Check CoW capability (read-only, always exits 0): `wtfs detect --repo . --json`
- Inspect templates and active `wt-*` worktrees: `wtfs status --json`
- Pre-warm/update baseline template: `wtfs template update --repo . --base HEAD --json`
- Clean dead `wt-*` directories & expired templates (safe, never touches non-`wt-*`):
  - Preview: `wtfs gc --dry-run --json`
  - Apply: `wtfs gc --json`
- Check worktree registration: `wtfs worktree-status --repo . --name wt-1 --json`

## Kimi Code `dist/main.mjs` Patch Management

The plugin bundles cross-platform patches under `patches/<version>/` inside the plugin root (`$KIMI_PLUGIN_ROOT` or `${KIMI_CODE_HOME:-$HOME/.kimi-code}/plugins/managed/wtfs`).

1. Inspect status with:
   ```bash
   node "${KIMI_CODE_HOME:-$HOME/.kimi-code}/plugins/managed/wtfs/hooks/check-patch.mjs" --verbose
   ```
2. Before applying a patch, always verify:
   - Installed version matches `<version>`
   - `dist/main.mjs` SHA-256 equals line 1 (pristine) of `patches/<version>/sha256.txt`
   - Backup `dist/main.mjs` to `dist/main.mjs.wtfs-backup`
   - Patch a separate copy and atomically `mv` over `dist/main.mjs` (breaks hardlinks and avoids disrupting running `kimi` processes)
   - Verify resulting SHA-256 equals line 2 (patched) of `patches/<version>/sha256.txt` and `node --check` passes.
3. Never apply a patch across different Kimi Code versions; always use `--fuzz=0` (or `git -c core.autocrlf=false apply`).
