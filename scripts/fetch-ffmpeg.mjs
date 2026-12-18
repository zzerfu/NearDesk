// 获取 NearDesk 裁剪版 FFmpeg 边车（Windows x64）并放进 src-tauri/binaries。
//
// 体积约 10 MB，仅含 h264_nvenc / h264_amf / h264_qsv / h264_mf 编码器、flv 封装、
// rawvideo 输入和 scale 滤镜，LGPL 授权。构建脚本见 scripts/build-ffmpeg-win.sh。
//
// 非 Windows 平台直接跳过（macOS 使用原生 VideoToolbox，不需要 ffmpeg）。
import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

// 非 Windows 或构建 Android 目标时不需要该边车；NEARDESK_FORCE_FETCH=1 可强制拉取用于验证链路。
if (
  (process.platform !== "win32" ||
    process.env.TAURI_ENV_PLATFORM === "android" ||
    process.env.TAURI_ENV_TARGET_TRIPLE?.includes("android")) &&
  !process.env.NEARDESK_FORCE_FETCH
) {
  process.exit(0);
}

const rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const version = process.env.NEARDESK_FFMPEG_VERSION ?? "8.1.4";
const cacheDir = path.join(rootDir, "vendor", "ffmpeg");
const cachedExe = path.join(cacheDir, "ffmpeg.exe");
const binariesDir = path.join(rootDir, "src-tauri", "binaries");

const defaultBase = `https://github.com/zzerfu/NearDesk/releases/download/ffmpeg-sidecar-${version}`;
const zipUrl = process.env.NEARDESK_FFMPEG_URL ?? `${defaultBase}/ffmpeg-win64-lgpl.zip`;
const sha256Url = process.env.NEARDESK_FFMPEG_SHA256_URL ?? `${defaultBase}/ffmpeg-win64-lgpl.zip.sha256`;

function detectTargetTriple() {
  if (process.env.TAURI_ENV_TARGET_TRIPLE) return process.env.TAURI_ENV_TARGET_TRIPLE;
  try {
    const out = execFileSync("rustc", ["-vV"], { encoding: "utf8" });
    const match = out.match(/^host:\s*(\S+)/m);
    if (match) return match[1];
  } catch {
    // fall through
  }
  return process.arch === "arm64"
    ? "aarch64-pc-windows-msvc"
    : "x86_64-pc-windows-msvc";
}

async function download(url, dest) {
  const res = await fetch(url, { redirect: "follow" });
  if (!res.ok) throw new Error(`下载失败 ${res.status} ${res.statusText}: ${url}`);
  const buf = Buffer.from(await res.arrayBuffer());
  fs.writeFileSync(dest, buf);
  return buf;
}

async function ensureFfmpeg() {
  if (fs.existsSync(cachedExe) && fs.statSync(cachedExe).size > 1024 * 1024) {
    return cachedExe;
  }

  fs.mkdirSync(cacheDir, { recursive: true });
  const zipPath = path.join(cacheDir, "ffmpeg-win64-lgpl.zip");

  console.log(`[fetch-ffmpeg] 下载裁剪版 FFmpeg ${version} ...`);
  await download(zipUrl, zipPath);

  // 校验完整性：优先用发布页上的 sha256，缺省时至少确认压缩包可用。
  let expected = process.env.NEARDESK_FFMPEG_SHA256?.trim().toLowerCase() ?? "";
  if (!expected) {
    try {
      const res = await fetch(sha256Url, { redirect: "follow" });
      if (res.ok) {
        const text = await res.text();
        expected = text.trim().split(/\s+/)[0].toLowerCase();
      }
    } catch {
      // 校验文件不可用时跳过，压缩包本身能解开即可
    }
  }
  if (expected) {
    const actual = createHash("sha256").update(fs.readFileSync(zipPath)).digest("hex");
    if (actual !== expected) {
      fs.rmSync(zipPath, { force: true });
      throw new Error(`FFmpeg 边车校验失败：期望 ${expected}，实际 ${actual}`);
    }
    console.log("[fetch-ffmpeg] sha256 校验通过");
  } else {
    console.warn("[fetch-ffmpeg] 未取得 sha256，跳过校验");
  }

  execFileSync("tar", ["-xf", zipPath, "-C", cacheDir], { stdio: "inherit" });
  fs.rmSync(zipPath, { force: true });

  if (!fs.existsSync(cachedExe)) {
    throw new Error(`压缩包内未找到 ffmpeg.exe（${cacheDir}）`);
  }
  return cachedExe;
}

const exe = await ensureFfmpeg();
fs.mkdirSync(binariesDir, { recursive: true });
const triple = detectTargetTriple();
const staged = path.join(binariesDir, `ffmpeg-${triple}.exe`);
fs.copyFileSync(exe, staged);

const sizeMb = (fs.statSync(staged).size / 1048576).toFixed(1);
console.log(`[fetch-ffmpeg] 已就位 ${path.relative(rootDir, staged)}（${sizeMb} MB）`);
