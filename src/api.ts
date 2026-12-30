/**
 * Tauri 命令桥接层。
 *
 * 同一套前端既跑在 Tauri 窗口里，也可以直接用 `npm run dev` 在浏览器里预览界面。
 * 浏览器环境下所有命令退化为内存 / localStorage 的假实现，不会真的开端口。
 */

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export const isTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

export type VideoCodecPreference = "auto" | "h264" | "jpeg";
export type ThemePreference = "system" | "light" | "dark";
export type TouchControlMode = "trackpad" | "direct";

export interface AndroidNativeBridge {
  getDeviceName?: () => string;
  setKeepScreenOn?: (enabled: boolean) => void;
  setImmersive?: (enabled: boolean) => void;
  setOrientation?: (mode: "auto" | "landscape" | "portrait") => void;
  setTheme?: (isLight: boolean) => void;
}

declare global {
  interface Window {
    __NEARDESK_ANDROID__?: AndroidNativeBridge;
    __NEARDESK_HANDLE_BACK__?: () => boolean;
  }
}

export function getAndroidBridge(): AndroidNativeBridge | null {
  if (typeof window === "undefined") return null;
  return window.__NEARDESK_ANDROID__ ?? null;
}

export function isAndroidPreviewParam(): boolean {
  if (typeof window === "undefined") return false;
  try {
    return new URLSearchParams(window.location.search).get("android") === "1";
  } catch {
    return false;
  }
}

export function detectInitialAndroid(): boolean {
  if (typeof window === "undefined") return false;
  return (
    Boolean(window.__NEARDESK_ANDROID__) ||
    isAndroidPreviewParam() ||
    /android/i.test(navigator.userAgent)
  );
}

export interface ScreenInfo {
  width: number;
  height: number;
  scale_factor: number;
  origin_x?: number;
  origin_y?: number;
}

export interface InputServiceStatus {
  supported: boolean;
  installed: boolean;
  running: boolean;
  agent_ready: boolean;
  process_elevated: boolean;
  binary_found: boolean;
}

export interface AppInfo {
  name: string;
  os: string;
  arch: string;
  version: string;
  protocol_version: number;
  host_supported: boolean;
  local_ips: string[];
  hostname: string;
  hw_encoder: string | null;
  screen_capture_granted: boolean;
  accessibility_granted: boolean;
  input_service: InputServiceStatus;
  default_download_dir: string;
}

export interface MacosPermissionsStatus {
  supported: boolean;
  screen_recording: boolean;
  accessibility: boolean;
  app_path: string | null;
  app_name: string;
}

export interface PeerView {
  name: string;
  os: string;
  version: string;
  address: string;
  alt_addresses: string[];
  port: number;
  serving: boolean;
  requires_token: boolean;
  screen: ScreenInfo | null;
}

export interface StreamStats {
  fps: number;
  capture_fps: number;
  kbps: number;
  frames: number;
  dropped: number;
  max_frame_gap_ms: number;
  screen_width: number;
  screen_height: number;
}

export interface HostSnapshot {
  running: boolean;
  port: number;
  address: string | null;
  connected: boolean;
  client: string | null;
  stats: StreamStats;
  last_error: string | null;
  name: string;
  os: string;
  version: string;
  requires_token: boolean;
}

export interface DisplayDto {
  id: number;
  name: string;
  x: number;
  y: number;
  width: number;
  height: number;
  scale_factor: number;
  is_primary: boolean;
}

export interface Settings {
  port: number;
  fps: number;
  max_width: number;
  jpeg_quality: number;
  bitrate_kbps: number;
  codec: VideoCodecPreference;
  token: string;
  swap_cmd_ctrl: boolean;
  allow_input: boolean;
  enable_audio: boolean;
  mute_host_audio: boolean;
  display_id: number | null;
  download_dir: string;
  auto_start_host: boolean;
  launch_on_startup: boolean;
  theme: ThemePreference;
  screensaver_enabled: boolean;
  screensaver_timeout_secs: number;
  touch_mode: TouchControlMode;
  touch_sensitivity: number;
}

export interface HostConfig {
  port: number;
  display_id: number | null;
  fps: number;
  max_width: number;
  jpeg_quality: number;
  bitrate_kbps: number;
  codec: VideoCodecPreference;
  token: string;
  swap_cmd_ctrl: boolean;
  allow_input: boolean;
  enable_audio: boolean;
  mute_host_audio: boolean;
  receive_dir: string | null;
}

export type OfferOutcomeDto =
  | { kind: "accepted" }
  | { kind: "completed"; saved_path: string };

export type ChunkOutcomeDto =
  | { kind: "progress"; received_bytes: number; should_ack: boolean }
  | { kind: "completed"; saved_path: string; total_bytes: number };

export type SessionEvent =
  | { type: "client_connected"; peer: string; client: string }
  | { type: "client_disconnected"; reason: string }
  | { type: "stream_started"; width: number; height: number; format: string; encoder?: string }
  | { type: "stats"; stats: StreamStats }
  | { type: "clipboard"; text: string }
  | { type: "text_received"; text: string }
  | { type: "file_incoming"; transfer_id: number; path: string; size: number; is_dir: boolean }
  | { type: "file_progress"; transfer_id: number; received_bytes: number; total_bytes: number }
  | { type: "file_received"; transfer_id: number; path: string; saved_path: string; size: number; is_dir: boolean }
  | { type: "file_failed"; transfer_id: number; message: string }
  | { type: "file_signal"; message: Record<string, unknown> }
  | { type: "error"; message: string };

export const protocolVersion = 2;

export const defaultSettings: Settings = {
  port: 9527,
  fps: 60,
  max_width: 2560,
  jpeg_quality: 78,
  bitrate_kbps: 20000,
  codec: "auto",
  token: "",
  swap_cmd_ctrl: true,
  allow_input: true,
  enable_audio: true,
  mute_host_audio: false,
  display_id: null,
  download_dir: "",
  auto_start_host: false,
  launch_on_startup: false,
  theme: "light",
  screensaver_enabled: false,
  screensaver_timeout_secs: 180,
  touch_mode: "trackpad",
  touch_sensitivity: 1.2,
};

const SETTINGS_KEY = "neardesk.settings";

function readLocalSettings(): Settings {
  try {
    const raw = localStorage.getItem(SETTINGS_KEY);
    if (!raw) return { ...defaultSettings };
    return { ...defaultSettings, ...(JSON.parse(raw) as Partial<Settings>) };
  } catch {
    return { ...defaultSettings };
  }
}

const emptyStats: StreamStats = {
  fps: 0,
  capture_fps: 0,
  kbps: 0,
  frames: 0,
  dropped: 0,
  max_frame_gap_ms: 0,
  screen_width: 0,
  screen_height: 0,
};

const mockHost: HostSnapshot = {
  running: false,
  port: 9527,
  address: "127.0.0.1",
  connected: false,
  client: null,
  stats: emptyStats,
  last_error: null,
  name: "浏览器预览",
  os: "web",
  version: "0.1.0",
  requires_token: false,
};

export async function getAppInfo(): Promise<AppInfo> {
  if (isTauri) return invoke<AppInfo>("get_app_info");
  const androidPreview = isAndroidPreviewParam();
  return {
    name: "NearDesk",
    os: androidPreview ? "android" : "web",
    arch: androidPreview ? "aarch64" : "browser",
    version: "0.2.0",
    protocol_version: protocolVersion,
    host_supported: !androidPreview,
    local_ips: ["127.0.0.1"],
    hostname: androidPreview ? "Android 预览" : "浏览器预览",
    hw_encoder: null,
    screen_capture_granted: !androidPreview,
    accessibility_granted: !androidPreview,
    input_service: {
      supported: false,
      installed: false,
      running: false,
      agent_ready: false,
      process_elevated: false,
      binary_found: false,
    },
    default_download_dir: "Downloads/NearDesk",
  };
}

export async function localInfo(): Promise<PeerView> {
  if (isTauri) return invoke<PeerView>("local_info");
  return {
    name: "浏览器预览",
    os: "web",
    version: "0.1.0",
    address: "127.0.0.1",
    alt_addresses: [],
    port: defaultSettings.port,
    serving: false,
    requires_token: false,
    screen: null,
  };
}

export async function scanPeers(timeoutMs = 1200): Promise<PeerView[]> {
  if (isTauri) return invoke<PeerView[]>("scan_peers", { timeoutMs });
  return [];
}

export async function startHost(config: HostConfig): Promise<HostSnapshot> {
  if (!isTauri) {
    throw new Error("浏览器预览模式无法开启被控端，请用 npm run tauri dev 启动桌面应用");
  }
  return invoke<HostSnapshot>("start_host", { config });
}

export async function stopHost(): Promise<HostSnapshot> {
  if (!isTauri) return { ...mockHost };
  return invoke<HostSnapshot>("stop_host");
}

export async function disconnectHostClient(): Promise<HostSnapshot> {
  if (!isTauri) return { ...mockHost };
  return invoke<HostSnapshot>("disconnect_host_client");
}

export async function hostStatus(): Promise<HostSnapshot> {
  if (!isTauri) return { ...mockHost };
  return invoke<HostSnapshot>("host_status");
}

export async function listDisplays(): Promise<DisplayDto[]> {
  if (!isTauri) {
    return [
      {
        id: 1,
        name: "预览显示器",
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        scale_factor: 1,
        is_primary: true,
      },
    ];
  }
  return invoke<DisplayDto[]>("list_displays");
}

export async function loadSettings(): Promise<Settings> {
  if (!isTauri) return readLocalSettings();
  const value = await invoke<Settings>("load_settings");
  return { ...defaultSettings, ...value };
}

export async function saveSettings(settings: Settings): Promise<void> {
  if (!isTauri) {
    localStorage.setItem(SETTINGS_KEY, JSON.stringify(settings));
    return;
  }
  await invoke("save_settings", { settings });
}

export async function openSystemSettings(kind: "screen" | "accessibility"): Promise<void> {
  if (!isTauri) return;
  await invoke("open_system_settings", { kind });
}

export async function getMacosPermissions(): Promise<MacosPermissionsStatus> {
  if (!isTauri) {
    return {
      supported: true,
      screen_recording: false,
      accessibility: true,
      app_path: "/Applications/NearDesk.app",
      app_name: "NearDesk.app",
    };
  }
  return invoke<MacosPermissionsStatus>("get_macos_permissions");
}

export async function resetMacosPermissions(
  kind: "screen" | "accessibility" | "all" = "all",
): Promise<MacosPermissionsStatus> {
  if (!isTauri) {
    return getMacosPermissions();
  }
  return invoke<MacosPermissionsStatus>("reset_macos_permissions", { kind });
}

export async function showPermissionDragHelper(kind: "screen" | "accessibility"): Promise<void> {
  if (!isTauri) return;
  await invoke("show_permission_drag_helper", { kind });
}

export async function closePermissionDragHelper(): Promise<void> {
  if (!isTauri) return;
  await invoke("close_permission_drag_helper");
}

export async function startWindowDrag(): Promise<void> {
  if (!isTauri) return;
  await invoke("start_window_drag");
}

export async function startDragAppBundle(): Promise<void> {
  if (!isTauri) return;
  await invoke("start_drag_app_bundle");
}

export async function setRelativeMouseMode(
  enabled: boolean,
  anchorX?: number,
  anchorY?: number,
): Promise<boolean> {
  if (!isTauri) return false;
  return invoke<boolean>("set_relative_mouse_mode", {
    enabled,
    anchorX: anchorX ?? null,
    anchorY: anchorY ?? null,
  });
}

export async function setSyntheticCopyGuard(enabled: boolean): Promise<void> {
  if (!isTauri) return;
  await invoke("set_synthetic_copy_guard", { enabled });
}

export async function onRelativeMouseDelta(
  handler: (delta: { dx: number; dy: number }) => void,
): Promise<UnlistenFn> {
  if (!isTauri) return () => undefined;
  return listen<{ dx: number; dy: number }>("neardesk-relative-mouse", (event) =>
    handler(event.payload),
  );
}

export async function onRelativeMouseState(
  handler: (active: boolean) => void,
): Promise<UnlistenFn> {
  if (!isTauri) return () => undefined;
  return listen<boolean>("neardesk-relative-mouse-state", (event) => handler(event.payload));
}

export async function revealAppInFinder(): Promise<string> {
  if (!isTauri) return "/Applications/NearDesk.app";
  return invoke<string>("reveal_app_in_finder");
}

export async function relaunchApp(): Promise<void> {
  if (!isTauri) return;
  await invoke("relaunch_app");
}

export async function broadcastTheme(theme: ThemePreference): Promise<void> {
  if (!isTauri) return;
  await invoke("broadcast_theme", { theme });
}

export async function onMacosPermissionsChanged(
  handler: (status: MacosPermissionsStatus) => void,
): Promise<UnlistenFn> {
  if (!isTauri) return () => undefined;
  return listen<MacosPermissionsStatus>("neardesk-permissions-changed", (event) =>
    handler(event.payload),
  );
}

export async function onThemeBroadcast(
  handler: (theme: ThemePreference) => void,
): Promise<UnlistenFn> {
  if (!isTauri) return () => undefined;
  return listen<ThemePreference>("neardesk-theme-changed", (event) => handler(event.payload));
}

const emptyInputService: InputServiceStatus = {
  supported: false,
  installed: false,
  running: false,
  agent_ready: false,
  process_elevated: false,
  binary_found: false,
};

export async function getInputServiceStatus(): Promise<InputServiceStatus> {
  if (!isTauri) return { ...emptyInputService };
  return invoke<InputServiceStatus>("get_input_service_status");
}

export async function installInputService(): Promise<InputServiceStatus> {
  if (!isTauri) return { ...emptyInputService };
  return invoke<InputServiceStatus>("install_input_service");
}

export async function startInputService(): Promise<InputServiceStatus> {
  if (!isTauri) return { ...emptyInputService };
  return invoke<InputServiceStatus>("start_input_service");
}

export async function stopInputService(): Promise<InputServiceStatus> {
  if (!isTauri) return { ...emptyInputService };
  return invoke<InputServiceStatus>("stop_input_service");
}

export async function onSessionEvent(handler: (event: SessionEvent) => void): Promise<UnlistenFn> {
  if (!isTauri) return () => undefined;
  return listen<SessionEvent>("neardesk-session", (event) => handler(event.payload));
}

export async function openReceiveDir(path?: string): Promise<string> {
  if (!isTauri) return path || "Downloads/NearDesk";
  return invoke<string>("open_receive_dir", { path: path?.trim() || null });
}

export async function viewerFileOffer(
  transferId: number,
  path: string,
  size: number,
  isDir: boolean,
  receiveDir?: string,
): Promise<OfferOutcomeDto> {
  if (!isTauri) {
    throw new Error("浏览器预览模式不支持本地文件接收");
  }
  return invoke<OfferOutcomeDto>("viewer_file_offer", {
    transferId,
    path,
    size,
    isDir,
    receiveDir: receiveDir?.trim() || null,
  });
}

export async function viewerFileChunk(
  transferId: number,
  offset: number,
  eof: boolean,
  bytes: Uint8Array,
): Promise<ChunkOutcomeDto> {
  if (!isTauri) {
    throw new Error("浏览器预览模式不支持本地文件写入");
  }
  return invoke<ChunkOutcomeDto>("viewer_file_chunk", bytes, {
    headers: {
      "x-transfer-id": String(transferId),
      "x-offset": String(offset),
      "x-eof": eof ? "1" : "0",
    },
  });
}

export async function viewerFileCancel(transferId: number): Promise<void> {
  if (!isTauri) return;
  await invoke("viewer_file_cancel", { transferId });
}

export async function viewerFileReset(): Promise<void> {
  if (!isTauri) return;
  await invoke("viewer_file_reset");
}

export async function hostSendFileControl(message: Record<string, unknown>): Promise<void> {
  if (!isTauri) return;
  await invoke("host_send_file_control", { message });
}

export async function hostSendFileChunk(
  transferId: number,
  offset: number,
  eof: boolean,
  bytes: Uint8Array,
): Promise<void> {
  if (!isTauri) return;
  await invoke("host_send_file_chunk", bytes, {
    headers: {
      "x-transfer-id": String(transferId),
      "x-offset": String(offset),
      "x-eof": eof ? "1" : "0",
    },
  });
}

export function toHostConfig(settings: Settings): HostConfig {
  return {
    port: settings.port,
    display_id: settings.display_id,
    fps: settings.fps,
    max_width: settings.max_width,
    jpeg_quality: settings.jpeg_quality,
    bitrate_kbps: settings.bitrate_kbps,
    codec: settings.codec,
    token: settings.token,
    swap_cmd_ctrl: settings.swap_cmd_ctrl,
    allow_input: settings.allow_input,
    enable_audio: settings.enable_audio,
    mute_host_audio: settings.mute_host_audio,
    receive_dir: settings.download_dir.trim() || null,
  };
}

/**
 * 返回本次设置变更中需要重启「被控服务」才能生效的项目名称列表。
 *
 * 外观主题、文件接收目录（已支持热更新）、开机自启、启动自动开启被控、
 * 自动屏保及超时（保存时后端实时生效）、触控模式与灵敏度等修改后均无需重启被控服务。
 */
export function getHostRestartReasons(prev: Settings, next: Settings): string[] {
  const reasons: string[] = [];
  if (
    prev.codec !== next.codec ||
    prev.bitrate_kbps !== next.bitrate_kbps ||
    prev.fps !== next.fps ||
    prev.max_width !== next.max_width ||
    prev.jpeg_quality !== next.jpeg_quality
  ) {
    reasons.push("画质与编码");
  }
  if (prev.display_id !== next.display_id) reasons.push("共享显示器");
  if (prev.port !== next.port) reasons.push("控制端口");
  if (prev.token.trim() !== next.token.trim()) reasons.push("连接密码");
  if (
    prev.swap_cmd_ctrl !== next.swap_cmd_ctrl ||
    prev.allow_input !== next.allow_input ||
    prev.enable_audio !== next.enable_audio ||
    prev.mute_host_audio !== next.mute_host_audio
  ) {
    reasons.push("控制与音频选项");
  }
  return reasons;
}

export function hostConfigRequiresRestart(prev: Settings, next: Settings): boolean {
  return getHostRestartReasons(prev, next).length > 0;
}
