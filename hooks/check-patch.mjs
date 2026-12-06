#!/usr/bin/env node
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const PLUGIN_ROOT = process.env.KIMI_PLUGIN_ROOT || path.resolve(__dirname, "..");

function readStdin() {
  return new Promise((resolve) => {
    if (process.stdin.isTTY) return resolve("");
    let data = "";
    process.stdin.setEncoding("utf8");
    process.stdin.on("data", (chunk) => {
      data += chunk;
    });
    process.stdin.on("end", () => resolve(data));
    process.stdin.on("error", () => resolve(""));
  });
}

function sha256File(filePath) {
  const hash = crypto.createHash("sha256");
  hash.update(fs.readFileSync(filePath));
  return hash.digest("hex");
}

function findKimiCodePackageDir() {
  const candidates = [];
  if (process.env.KIMI_CODE_PKG_DIR) {
    candidates.push(process.env.KIMI_CODE_PKG_DIR);
  }
  const home = os.homedir();
  candidates.push(
    path.join(
      home,
      ".local",
      "share",
      "mise",
      "installs",
      "npm-moonshot-ai-kimi-code",
      "latest",
      "node_modules",
      "@moonshot-ai",
      "kimi-code"
    )
  );
  if (process.env.LOCALAPPDATA) {
    candidates.push(
      path.join(
        process.env.LOCALAPPDATA,
        "mise",
        "installs",
        "npm-moonshot-ai-kimi-code",
        "latest",
        "node_modules",
        "@moonshot-ai",
        "kimi-code"
      )
    );
  }

  for (const dir of candidates) {
    if (fs.existsSync(path.join(dir, "package.json")) && fs.existsSync(path.join(dir, "dist", "main.mjs"))) {
      return dir;
    }
  }

  try {
    const cmd = process.platform === "win32" ? "where" : "which";
    const resolved = execFileSync(cmd, ["kimi"], {
      encoding: "utf8",
      timeout: 1500,
      windowsHide: true,
      stdio: ["ignore", "pipe", "ignore"],
    })
      .split(/\r?\n/)[0]
      ?.trim();
    if (resolved) {
      let cur = path.dirname(fs.realpathSync(resolved));
      for (let i = 0; i < 6; i++) {
        const pkgPath = path.join(cur, "package.json");
        if (fs.existsSync(pkgPath) && fs.existsSync(path.join(cur, "dist", "main.mjs"))) {
          try {
            const pkg = JSON.parse(fs.readFileSync(pkgPath, "utf8"));
            if (pkg.name === "@moonshot-ai/kimi-code") return cur;
          } catch {}
        }
        const parent = path.dirname(cur);
        if (parent === cur) break;
        cur = parent;
      }
    }
  } catch {}

  return null;
}

function readExpectedHashes(version) {
  const shaFile = path.join(PLUGIN_ROOT, "patches", version, "sha256.txt");
  const patchFile = path.join(PLUGIN_ROOT, "patches", version, "wtfs-backend.patch");
  if (!fs.existsSync(shaFile)) {
    return { shaFile: null, patchFile: fs.existsSync(patchFile) ? patchFile : null, pristine: null, patched: null };
  }
  const lines = fs
    .readFileSync(shaFile, "utf8")
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean);
  const pristine = lines[0]?.split(/\s+/)[0] || null;
  const patched = lines[1]?.split(/\s+/)[0] || null;
  return {
    shaFile,
    patchFile: fs.existsSync(patchFile) ? patchFile : null,
    pristine,
    patched,
  };
}

function probeWtfsBin() {
  const bin = process.env.WTFS_BIN || "wtfs";
  try {
    const out = execFileSync(bin, ["--version"], {
      encoding: "utf8",
      timeout: 1500,
      windowsHide: true,
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
    return { available: true, bin, version: out };
  } catch {
    return { available: false, bin, version: null };
  }
}

function inspect() {
  const wtfs = probeWtfsBin();
  const pkgDir = findKimiCodePackageDir();
  if (!pkgDir) {
    return {
      status: "kimi-pkg-not-found",
      kimi_version: null,
      pkg_dir: null,
      main_mjs: null,
      actual_sha256: null,
      expected_pristine: null,
      expected_patched: null,
      patch_file: null,
      wtfs,
    };
  }

  let version = null;
  try {
    version = JSON.parse(fs.readFileSync(path.join(pkgDir, "package.json"), "utf8")).version || null;
  } catch {}

  const mainMjs = path.join(pkgDir, "dist", "main.mjs");
  const actualSha = sha256File(mainMjs);
  const expected = version ? readExpectedHashes(version) : { pristine: null, patched: null, patchFile: null };

  let status = "unknown";
  if (expected.patched && actualSha === expected.patched) {
    status = "patched";
  } else if (expected.pristine && actualSha === expected.pristine) {
    status = "pristine";
  } else {
    const content = fs.readFileSync(mainMjs, "utf8");
    const hasMarker = content.includes("WTFS_BACKEND_CACHE");
    if (expected.patchFile) {
      status = hasMarker ? "patched-modified" : "modified-unpatched";
    } else {
      status = hasMarker ? "patched-untracked-version" : "unpatched-new-version";
    }
  }

  return {
    status,
    kimi_version: version,
    pkg_dir: pkgDir,
    main_mjs: mainMjs,
    actual_sha256: actualSha,
    expected_pristine: expected.pristine,
    expected_patched: expected.patched,
    patch_file: expected.patchFile,
    wtfs,
  };
}

function markCheckedOnce(sessionId) {
  if (!sessionId) return false;
  const safeId = String(sessionId).replace(/[^A-Za-z0-9._-]/g, "_").slice(0, 80);
  const marker = path.join(os.tmpdir(), `wtfs-patch-check-${safeId}.flag`);
  try {
    fs.writeFileSync(marker, `${Date.now()}\n`, { flag: "wx" });
    return true;
  } catch {
    return false;
  }
}

async function main() {
  const verbose = process.argv.includes("--verbose");
  if (verbose) {
    console.log(JSON.stringify(inspect(), null, 2));
    return;
  }

  if ((process.env.KIMI_WORKTREE_BACKEND || "auto") === "git") {
    return;
  }

  const raw = await readStdin();
  let payload = {};
  try {
    if (raw.trim()) payload = JSON.parse(raw);
  } catch {}

  if (!markCheckedOnce(payload.session_id)) {
    return;
  }

  const info = inspect();
  if (info.status === "patched" || info.status === "patched-untracked-version") {
    if (!info.wtfs.available) {
      console.log(
        `[wtfs] Kimi Code ${info.kimi_version ?? ""} patch is active, but \`${info.wtfs.bin}\` was not found in PATH; Tower will fall back to native git.`
      );
    }
    return;
  }

  if (info.status === "pristine") {
    console.log(
      `[wtfs] Kimi Code ${info.kimi_version} dist/main.mjs is unpatched (possibly overwritten by an upgrade). Matching patch is available at ${info.patch_file}; run /wtfs:check-patch for instructions.`
    );
  } else if (info.status === "unpatched-new-version") {
    console.log(
      `[wtfs] Kimi Code upgraded to ${info.kimi_version} and dist/main.mjs is unpatched (no matching patch in patches/${info.kimi_version}/ yet). Run /wtfs:check-patch for details.`
    );
  }
}

main().catch(() => {});
