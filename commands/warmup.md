---
description: Pre-warm or refresh the WorktreeFS CoW baseline template for a Git ref (default HEAD)
---

Pre-warm the CoW template for the current repository using `wtfs template update --repo . --base <ref> --json` (use `$ARGUMENTS` as `<ref>` when provided, otherwise default to `HEAD`).

Report the resolved commit, entry count, whether an existing template was reused or incrementally evolved (`created_from`), and the template directory path.
