import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const root = resolve(import.meta.dirname, "..");
const base = JSON.parse(readFileSync(resolve(root, "src-tauri/tauri.conf.json"), "utf8"));
const mac = JSON.parse(readFileSync(resolve(root, "src-tauri/tauri.macos.conf.json"), "utf8"));
const android = JSON.parse(readFileSync(resolve(root, "src-tauri/tauri.android.conf.json"), "utf8"));

const minSdk = android.bundle?.android?.minSdkVersion;
if (!Number.isInteger(minSdk) || minSdk < 24) {
  console.error("tauri.android.conf.json 必须声明 bundle.android.minSdkVersion >= 24");
  process.exit(1);
}

const baseWindow = base.app?.windows?.find((w) => w.label === "main");
const macWindow = mac.app?.windows?.find((w) => w.label === "main");
if (!baseWindow || !macWindow) {
  console.error("tauri.conf.json 与 tauri.macos.conf.json 都必须包含 main 窗口");
  process.exit(1);
}

const allowedOverrides = new Set(["transparent"]);
let failed = false;
for (const [key, value] of Object.entries(baseWindow)) {
  if (allowedOverrides.has(key)) continue;
  if (!(key in macWindow)) {
    console.error(`macOS 窗口配置缺少字段：${key}`);
    failed = true;
  } else if (JSON.stringify(macWindow[key]) !== JSON.stringify(value)) {
    console.error(`macOS 窗口字段 ${key} 与基础配置不一致：${JSON.stringify(macWindow[key])} != ${JSON.stringify(value)}`);
    failed = true;
  }
}
if (failed) process.exit(1);
console.log("tauri 窗口配置检查通过");
