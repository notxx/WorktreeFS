#!/usr/bin/env node
import { execFileSync } from "node:child_process";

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

async function main() {
  if (process.platform === "win32") {
    return;
  }
  if ((process.env.KIMI_WORKTREE_BACKEND || "auto") === "git") {
    return;
  }
  const raw = await readStdin();
  if (!raw.trim()) return;
  const payload = JSON.parse(raw);
  const cwd = payload.cwd;
  if (!cwd) return;

  const bin = process.env.WTFS_BIN || "wtfs";
  const detectOut = execFileSync(bin, ["detect", "--repo", cwd, "--json"], {
    encoding: "utf8",
    timeout: 2000,
    windowsHide: true,
    stdio: ["ignore", "pipe", "ignore"],
  });
  const detect = JSON.parse(detectOut);
  if (detect.supported !== true) return;

  execFileSync(bin, ["template", "update", "--repo", cwd, "--base", "HEAD"], {
    encoding: "utf8",
    timeout: 25000,
    windowsHide: true,
    stdio: ["ignore", "ignore", "ignore"],
  });
}

main().catch(() => {});
