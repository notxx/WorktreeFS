---
description: Show WorktreeFS (wtfs) CoW detection, template pool, and active Tower worktree status
---

Run `wtfs detect --json` and `wtfs status --json` in the current repository (pass `$ARGUMENTS` through if provided, e.g. `--repo <path>`), then report concisely:
- Whether `wtfs` CoW backend is active (`supported`, `reason`, `fs_type`, `store_root`)
- Cached templates count and latest commit
- Active `wt-*` worktrees (name, branch, HEAD)

If `wtfs` is not installed or the repo is unsupported, state the exact reason without making any changes.
