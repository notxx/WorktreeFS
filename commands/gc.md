---
description: Run WorktreeFS garbage collection to clean dead wt-* directories and expired templates
---

Run `wtfs gc --json $ARGUMENTS` in the current repository (if `$ARGUMENTS` is empty, first preview with `wtfs gc --dry-run --json`; if anything is slated for removal, execute `wtfs gc --json` unless the user explicitly passed `--dry-run`).

Summarize removed dead worktrees, removed stale templates/tmp dirs, kept templates, and any errors. Never touch non-`wt-*` directories manually.
