import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

if (
  process.platform !== "win32" ||
  process.env.TAURI_ENV_PLATFORM === "android" ||
  process.env.TAURI_ENV_TARGET_TRIPLE?.includes("android")
) {
  process.exit(0);
}

const rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const release = process.argv.includes("--release");

function detectTargetTriple() {
  if (process.env.TAURI_ENV_TARGET_TRIPLE) {
    return process.env.TAURI_ENV_TARGET_TRIPLE;
  }
  try {
    const out = execFileSync("rustc", ["-vV"], { encoding: "utf8" });
    const match = out.match(/^host:\s*(\S+)/m);
    if (match) return match[1];
  } catch {
    // fallback below
  }
  return process.arch === "arm64"
    ? "aarch64-pc-windows-msvc"
    : "x86_64-pc-windows-msvc";
}

const targetTriple = detectTargetTriple();
const cargoArgs = ["build", "-p", "neardesk-service", "--target", targetTriple];
if (release) {
  cargoArgs.push("--release");
}

execFileSync("cargo", cargoArgs, { cwd: rootDir, stdio: "inherit" });

const profileDir = release ? "release" : "debug";
const builtExe = path.join(
  rootDir,
  "target",
  targetTriple,
  profileDir,
  "neardesk-service.exe",
);
if (!fs.existsSync(builtExe)) {
  throw new Error(`Expected built service binary at ${builtExe}`);
}

const binariesDir = path.join(rootDir, "src-tauri", "binaries");
fs.mkdirSync(binariesDir, { recursive: true });

const sidecarPath = path.join(binariesDir, `neardesk-service-${targetTriple}.exe`);
fs.copyFileSync(builtExe, sidecarPath);

// Also keep an un-suffixed copy next to cargo's dev binary if useful for direct runs.
const devExeDir = path.join(rootDir, "target", profileDir);
if (fs.existsSync(devExeDir)) {
  fs.copyFileSync(builtExe, path.join(devExeDir, "neardesk-service.exe"));
}

console.log(`Prepared Windows input service sidecar: ${sidecarPath}`);
