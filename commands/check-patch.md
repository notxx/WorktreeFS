---
description: Check whether local Kimi Code dist/main.mjs has the matching wtfs patch applied
---

Run the plugin's patch inspection script to check local Kimi Code's `dist/main.mjs` against the bundled `patches/<version>/sha256.txt`:

```bash
node "${KIMI_CODE_HOME:-$HOME/.kimi-code}/plugins/managed/wtfs/hooks/check-patch.mjs" --verbose
```

Report concisely:
- Installed Kimi Code version and `wtfs` binary availability/version
- Patch status (`patched`, `pristine`, `unpatched-new-version`, etc.) and actual vs expected SHA-256
- If `pristine` and a matching `patch_file` exists: present the exact safe backup + `patch --fuzz=0` / `git apply` commands (do not modify `dist/main.mjs` unless the user explicitly asks you to apply it)
- If `unpatched-new-version`: explain that Kimi Code upgraded past the newest bundled patch and needs a new `patches/<version>/` generated from pristine `dist/main.mjs`.
