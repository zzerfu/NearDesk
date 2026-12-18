/**
 * 将 src-tauri/platform/android 下的 NearDesk 安卓控制端定制配置应用到
 * `tauri android init` 生成的 src-tauri/gen/android 工程中（幂等，可重复执行）。
 *
 * 包含：
 * - MainActivity.kt（Wi-Fi MulticastLock、WebView 音频/混排、屏幕常亮/沉浸式/横竖屏桥接、返回键防误触）
 * - network_security_config.xml（允许局域网 ws:// 明文连接）
 * - AndroidManifest.xml 权限与 Activity 属性补丁
 * - 启动图标同步（src-tauri/icons/android -> res/）
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const androidGenDir = path.join(rootDir, "src-tauri", "gen", "android");
const appMainDir = path.join(androidGenDir, "app", "src", "main");
const platformAndroidDir = path.join(rootDir, "src-tauri", "platform", "android");
const androidIconsDir = path.join(rootDir, "src-tauri", "icons", "android");

if (!fs.existsSync(appMainDir)) {
  console.error(
    `未找到 ${path.relative(rootDir, appMainDir)}，请先执行 "npm run android:init" 初始化 Android 工程。`,
  );
  process.exit(1);
}

// 1. 同步 MainActivity.kt
const mainActivitySrc = path.join(platformAndroidDir, "MainActivity.kt");
const mainActivityDest = path.join(
  appMainDir,
  "java",
  "com",
  "zzerfu",
  "neardesk",
  "MainActivity.kt",
);
fs.mkdirSync(path.dirname(mainActivityDest), { recursive: true });
fs.copyFileSync(mainActivitySrc, mainActivityDest);
console.log(`[setup-android] 已写入 ${path.relative(rootDir, mainActivityDest)}`);

// 2. 同步 network_security_config.xml
const netSecSrc = path.join(platformAndroidDir, "network_security_config.xml");
const netSecDest = path.join(appMainDir, "res", "xml", "network_security_config.xml");
fs.mkdirSync(path.dirname(netSecDest), { recursive: true });
fs.copyFileSync(netSecSrc, netSecDest);
console.log(`[setup-android] 已写入 ${path.relative(rootDir, netSecDest)}`);

// 3. 同步 Android 应用图标（若存在）
function copyDirRecursive(src, dest) {
  if (!fs.existsSync(src)) return;
  fs.mkdirSync(dest, { recursive: true });
  for (const entry of fs.readdirSync(src, { withFileTypes: true })) {
    const srcPath = path.join(src, entry.name);
    const destPath = path.join(dest, entry.name);
    if (entry.isDirectory()) {
      copyDirRecursive(srcPath, destPath);
    } else {
      fs.copyFileSync(srcPath, destPath);
    }
  }
}

if (fs.existsSync(androidIconsDir)) {
  copyDirRecursive(androidIconsDir, path.join(appMainDir, "res"));
  console.log("[setup-android] 已同步 Android 启动图标资源");
}

// 4. 幂等修补 AndroidManifest.xml
const manifestPath = path.join(appMainDir, "AndroidManifest.xml");
if (!fs.existsSync(manifestPath)) {
  console.error(`未找到 ${path.relative(rootDir, manifestPath)}`);
  process.exit(1);
}

let manifest = fs.readFileSync(manifestPath, "utf8");

const requiredPermissions = [
  "android.permission.INTERNET",
  "android.permission.ACCESS_NETWORK_STATE",
  "android.permission.ACCESS_WIFI_STATE",
  "android.permission.CHANGE_WIFI_MULTICAST_STATE",
];

const missingPermissions = requiredPermissions.filter(
  (perm) => !manifest.includes(`android:name="${perm}"`),
);
if (missingPermissions.length > 0) {
  const block = missingPermissions
    .map((perm) => `    <uses-permission android:name="${perm}" />`)
    .join("\n");
  manifest = manifest.replace(/<application\b/, `${block}\n\n    <application`);
}

function ensureTagAttribute(xml, tagName, attrName, attrValue) {
  const tagRegex = new RegExp(`<${tagName}\\b[^>]*>`, "m");
  return xml.replace(tagRegex, (openTag) => {
    const attrRegex = new RegExp(`${attrName}="[^"]*"`);
    if (attrRegex.test(openTag)) {
      return openTag.replace(attrRegex, `${attrName}="${attrValue}"`);
    }
    return openTag.replace(/>$/, `\n        ${attrName}="${attrValue}">`);
  });
}

manifest = ensureTagAttribute(manifest, "application", "android:usesCleartextTraffic", "true");
manifest = ensureTagAttribute(
  manifest,
  "application",
  "android:networkSecurityConfig",
  "@xml/network_security_config",
);
manifest = ensureTagAttribute(
  manifest,
  "activity",
  "android:windowSoftInputMode",
  "adjustResize",
);
manifest = ensureTagAttribute(
  manifest,
  "activity",
  "android:configChanges",
  "orientation|keyboardHidden|keyboard|screenSize|locale|smallestScreenSize|screenLayout|uiMode",
);

fs.writeFileSync(manifestPath, manifest, "utf8");
console.log(`[setup-android] 已更新 ${path.relative(rootDir, manifestPath)}`);
