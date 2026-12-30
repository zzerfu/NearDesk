/**
 * NearDesk 主界面。
 *
 * 布局与文案在 index.html，这里负责状态机：
 *   本机被控（Rust 引擎） ↔ 设备发现 ↔ 主控会话（WebSocket + WebCodecs / Canvas）
 */

import { getCurrentWindow } from "@tauri-apps/api/window";
import "./styles.css";
import {
  type AppInfo,
  type HostSnapshot,
  type MacosPermissionsStatus,
  type PeerView,
  type Settings,
  type ThemePreference,
  type TouchControlMode,
  broadcastTheme,
  defaultSettings,
  detectInitialAndroid,
  disconnectHostClient,
  getAndroidBridge,
  getAppInfo,
  getHostRestartReasons,
  getMacosPermissions,
  hostConfigRequiresRestart,
  hostStatus,
  hostSendFileChunk,
  hostSendFileControl,
  isTauri,
  loadSettings,
  localInfo,
  onMacosPermissionsChanged,
  onRelativeMouseDelta,
  onRelativeMouseState,
  onSessionEvent,
  openReceiveDir,
  saveSettings,
  scanPeers,
  setRelativeMouseMode,
  setSyntheticCopyGuard,
  startHost,
  stopHost,
  toHostConfig,
  viewerFileCancel,
  viewerFileChunk,
  viewerFileOffer,
  viewerFileReset,
} from "./api";
import { PcmAudioPlayer } from "./audio";
import { WebGlVideoRenderer } from "./webgl-renderer";
import { createMobileSelectController, type MobileSelectController } from "./mobile-select";
import { createPermissionsPanel, type PermissionsPanelController } from "./permissions-panel";
import { createSettingsPanel, type SettingsPanelController } from "./settings-panel";
import {
  createTouchInputController,
  resolveRenderedVideoRect,
  type TouchInputController,
} from "./touch-input";
import { createTransfersPanel, type TransfersPanelController } from "./transfers-panel";
import { bindReliableWindowDrag } from "./window-drag";
import {
  QUALITY_PRESETS,
  clampNumber,
  compactCodecLabel,
  encoderLabel,
  osLabel,
  parseAddress,
  resolveQualityPreset,
  shortEncoderLabel,
} from "./format";
import { StreamClient, StreamRejectError, type WelcomeInfo } from "./stream";
import {
  type TransferBatchItem,
  type TransferEntry,
  FileSendQueue,
  collectDroppedEntries,
  collectInputFiles,
  formatBytes,
} from "./transfer";

function el<T extends Element>(id: string): T {
  const node = document.getElementById(id);
  if (!node) throw new Error(`页面缺少元素 #${id}`);
  return node as unknown as T;
}

const dom = {
  app: el<HTMLDivElement>("app"),
  titlebar: el<HTMLElement>("titlebar"),
  winControlsMac: el<HTMLDivElement>("winControlsMac"),
  btnMacClose: el<HTMLButtonElement>("btnMacClose"),
  btnMacMin: el<HTMLButtonElement>("btnMacMin"),
  btnMacMax: el<HTMLButtonElement>("btnMacMax"),
  winControlsWin: el<HTMLDivElement>("winControlsWin"),
  btnWinMin: el<HTMLButtonElement>("btnWinMin"),
  btnWinMax: el<HTMLButtonElement>("btnWinMax"),
  btnWinClose: el<HTMLButtonElement>("btnWinClose"),
  netBadge: el<HTMLSpanElement>("netBadge"),
  mobileRoleBadge: el<HTMLSpanElement>("mobileRoleBadge"),
  toggleHost: el<HTMLInputElement>("toggleHost"),
  hostState: el<HTMLParagraphElement>("hostState"),
  btnHostDisconnect: el<HTMLButtonElement>("btnHostDisconnect"),
  hostAddressBtn: el<HTMLButtonElement>("hostAddressBtn"),
  hostAddress: el<HTMLElement>("hostAddress"),
  hostPort: el<HTMLElement>("hostPort"),
  hostEncoder: el<HTMLElement>("hostEncoder"),
  hostToken: el<HTMLElement>("hostToken"),
  hostScreen: el<HTMLElement>("hostScreen"),
  btnHostTransfers: el<HTMLButtonElement>("btnHostTransfers"),
  hostTransferBadge: el<HTMLSpanElement>("hostTransferBadge"),
  hostTransferActiveDot: el<HTMLSpanElement>("hostTransferActiveDot"),
  btnMacPermissions: el<HTMLButtonElement>("btnMacPermissions"),
  macPermBadge: el<HTMLSpanElement>("macPermBadge"),
  peerCount: el<HTMLSpanElement>("peerCount"),
  kpiOnlineDot: el<HTMLSpanElement>("kpiOnlineDot"),
  kpiOnlinePeers: el<HTMLSpanElement>("kpiOnlinePeers"),
  kpiOnlineSub: el<HTMLSpanElement>("kpiOnlineSub"),
  kpiTotalPeers: el<HTMLSpanElement>("kpiTotalPeers"),
  kpiLockedSub: el<HTMLSpanElement>("kpiLockedSub"),
  kpiHostDot: el<HTMLSpanElement>("kpiHostDot"),
  kpiHostMetric: el<HTMLSpanElement>("kpiHostMetric"),
  kpiHostUnit: el<HTMLSpanElement>("kpiHostUnit"),
  kpiHostSub: el<HTMLSpanElement>("kpiHostSub"),
  peerList: el<HTMLDivElement>("peerList"),
  btnScan: el<HTMLButtonElement>("btnScan"),
  btnScanText: el<HTMLSpanElement>("btnScanText"),
  inputAddress: el<HTMLInputElement>("inputAddress"),
  inputToken: el<HTMLInputElement>("inputToken"),
  btnConnect: el<HTMLButtonElement>("btnConnect"),
  welcome: el<HTMLDivElement>("welcome"),
  transfersView: el<HTMLElement>("transfersView"),
  permissionsView: el<HTMLElement>("permissionsView"),
  settingsView: el<HTMLElement>("settingsView"),
  viewer: el<HTMLDivElement>("viewer"),
  canvas: el<HTMLCanvasElement>("screen"),
  virtualCursor: el<HTMLDivElement>("virtualCursor"),
  audioPopover: el<HTMLDivElement>("audioPopover"),
  shortcutBar: el<HTMLDivElement>("shortcutBar"),
  hudPeer: el<HTMLSpanElement>("hudPeer"),
  hudCodec: el<HTMLSpanElement>("hudCodec"),
  hudFps: el<HTMLSpanElement>("hudFps"),
  hudKbps: el<HTMLSpanElement>("hudKbps"),
  hudLatency: el<HTMLSpanElement>("hudLatency"),
  hudResolution: el<HTMLSpanElement>("hudResolution"),
  hudReadonly: el<HTMLSpanElement>("hudReadonly"),
  hudSwap: el<HTMLSpanElement>("hudSwap"),
  hudRelMouse: el<HTMLSpanElement>("hudRelMouse"),
  playerDock: el<HTMLDivElement>("playerDock"),
  playerBar: el<HTMLDivElement>("playerBar"),
  playerDockHandle: el<HTMLButtonElement>("playerDockHandle"),
  btnAudio: el<HTMLButtonElement>("btnAudio"),
  iconAudioOn: el<SVGSVGElement>("iconAudioOn"),
  iconAudioOff: el<SVGSVGElement>("iconAudioOff"),
  audioVolume: el<HTMLInputElement>("audioVolume"),
  btnKeyframe: el<HTMLButtonElement>("btnKeyframe"),
  btnRelMouse: el<HTMLButtonElement>("btnRelMouse"),
  btnTouchMode: el<HTMLButtonElement>("btnTouchMode"),
  iconTouchTrackpad: el<SVGSVGElement>("iconTouchTrackpad"),
  iconTouchDirect: el<SVGSVGElement>("iconTouchDirect"),
  btnRightClick: el<HTMLButtonElement>("btnRightClick"),
  btnShortcutBar: el<HTMLButtonElement>("btnShortcutBar"),
  btnResetZoom: el<HTMLButtonElement>("btnResetZoom"),
  btnRotateScreen: el<HTMLButtonElement>("btnRotateScreen"),
  viewerQuality: el<HTMLSelectElement>("viewerQuality"),
  viewerDisplay: el<HTMLSelectElement>("viewerDisplay"),
  btnTextToggle: el<HTMLButtonElement>("btnTextToggle"),
  btnFileToggle: el<HTMLButtonElement>("btnFileToggle"),
  fileActiveDot: el<HTMLSpanElement>("fileActiveDot"),
  dockFileActiveDot: el<HTMLSpanElement>("dockFileActiveDot"),
  textPopover: el<HTMLDivElement>("textPopover"),
  btnSendText: el<HTMLButtonElement>("btnSendText"),
  filePopover: el<HTMLDivElement>("filePopover"),
  btnViewerOpenDir: el<HTMLButtonElement>("btnViewerOpenDir"),
  btnViewerPickFiles: el<HTMLButtonElement>("btnViewerPickFiles"),
  btnViewerPickDir: el<HTMLButtonElement>("btnViewerPickDir"),
  viewerTransferList: el<HTMLDivElement>("viewerTransferList"),
  inputViewerFiles: el<HTMLInputElement>("inputViewerFiles"),
  inputViewerDir: el<HTMLInputElement>("inputViewerDir"),
  viewerDropOverlay: el<HTMLDivElement>("viewerDropOverlay"),
  btnWindowFullscreen: el<HTMLButtonElement>("btnWindowFullscreen"),
  iconWinFsEnter: el<SVGSVGElement>("iconWinFsEnter"),
  iconWinFsExit: el<SVGSVGElement>("iconWinFsExit"),
  btnFullscreen: el<HTMLButtonElement>("btnFullscreen"),
  iconFsEnter: el<SVGSVGElement>("iconFsEnter"),
  iconFsExit: el<SVGSVGElement>("iconFsExit"),
  inputText: el<HTMLInputElement>("inputText"),
  btnDisconnect: el<HTMLButtonElement>("btnDisconnect"),
  overlay: el<HTMLDivElement>("overlay"),
  overlayText: el<HTMLParagraphElement>("overlayText"),
  btnSettings: el<HTMLButtonElement>("btnSettings"),
  restartConfirmDialog: el<HTMLDialogElement>("restartConfirmDialog"),
  restartConfirmDesc: el<HTMLParagraphElement>("restartConfirmDesc"),
  btnRestartCancel: el<HTMLButtonElement>("btnRestartCancel"),
  btnRestartConfirm: el<HTMLButtonElement>("btnRestartConfirm"),
};

let settings: Settings = { ...defaultSettings };
let appInfo: AppInfo | null = null;
let snapshot: HostSnapshot | null = null;
let peers: PeerView[] = [];
let stream: StreamClient | null = null;
let audioPlayer: PcmAudioPlayer | null = null;
let audioAvailable = false;
let audioMuted = false;
type AudioRouteMode = "viewer_only" | "host_only" | "both" | "mute_all";
let audioRoute: AudioRouteMode = "both";
let hostAudioMuted = false;
let userOverrodeAudioRoute = false;
let webglRenderer: WebGlVideoRenderer | null = null;
let webglInitAttempted = false;
let canvasCtx: CanvasRenderingContext2D | null = null;
let isWindowFullscreen = false;
let isFullscreenActive = false;
let fullscreenTransitionInFlight = false;
let hostDisconnecting = false;
let nativeSystemTheme: "light" | "dark" | null = null;
let previewThemePref: ThemePreference | null = null;
let receivedTexts: string[] = [];
let resizeKeyframeTimer: number | null = null;
type WorkspaceView = "welcome" | "transfers" | "permissions" | "settings" | "viewer";

const WORKSPACE_VIEW_ORDER: Record<WorkspaceView, number> = {
  welcome: 0,
  viewer: 0,
  transfers: 1,
  permissions: 2,
  settings: 3,
};

const VIEW_ANIMATION_MS = 270;

let activeWorkspaceView: WorkspaceView = "welcome";
let isViewingSession = false;
const viewCleanupTimers = new Map<WorkspaceView, number>();
let settingsPanel: SettingsPanelController | null = null;
let transfersPanel: TransfersPanelController | null = null;
let permissionsPanel: PermissionsPanelController | null = null;
let touchInput: TouchInputController | null = null;
let mobileSelects: MobileSelectController | null = null;
let isAndroidMode = detectInitialAndroid();
let remoteHostOs = "";
let remoteSwapCmdCtrl = false;
let landscapeLocked = false;
let lastAndroidBackAt = 0;
const stickyModifiers = new Map<string, string>();

let viewerSender: FileSendQueue | null = null;
let viewerSendBatches: TransferBatchItem[] = [];
const viewerReceiveItems = new Map<number, TransferBatchItem>();
let hostSender: FileSendQueue | null = null;
let hostSendBatches: TransferBatchItem[] = [];
const hostReceiveItems = new Map<number, TransferBatchItem>();
let viewerDragDepth = 0;
const PLAYER_BAR_INITIAL_HIDE_MS = 2400;
const PLAYER_BAR_COLLAPSE_MS = 1200;
let playerBarCollapseTimer: number | null = null;
let playerDockHovered = false;
let playerVolumeDragging = false;
let canvasRectW = 0;
let canvasRectH = 0;
let pendingRenderFrame: {
  source: ImageBitmap | VideoFrame;
  width: number;
  height: number;
} | null = null;
let renderRafId: number | null = null;
let drawErrorReported = false;

const canvasLayout = {
  srcW: 0,
  srcH: 0,
  backingW: 0,
  backingH: 0,
  dpr: 1,
  dx: 0,
  dy: 0,
  dw: 0,
  dh: 0,
  cssLeft: 0,
  cssTop: 0,
  cssWidth: 0,
  cssHeight: 0,
  dirty: true,
};

/* ------------------------------------------------------------------ 工具 */

function isControllerOnly(): boolean {
  if (appInfo) {
    return !appInfo.host_supported || appInfo.os === "android";
  }
  return isAndroidMode;
}

function activeTouchMode(): TouchControlMode {
  return settings.touch_mode === "direct" ? "direct" : "trackpad";
}

function syncTouchModeUi(): void {
  const mode = activeTouchMode();
  const isDirect = mode === "direct";
  dom.iconTouchTrackpad.classList.toggle("hidden", isDirect);
  dom.iconTouchDirect.classList.toggle("hidden", !isDirect);
  dom.btnTouchMode.classList.toggle("active", isDirect);
  const label = isDirect
    ? "当前：直接触控模式（点击切换为触控板模式）"
    : "当前：触控板模式（点击切换为直接触控模式）";
  dom.btnTouchMode.title = label;
  dom.btnTouchMode.setAttribute("aria-label", label);
  touchInput?.syncCursorVisual();
}

function syncZoomButton(scale: number): void {
  const zoomed = scale > 1.04;
  dom.btnResetZoom.classList.toggle("hidden", !zoomed);
  if (zoomed) {
    dom.btnResetZoom.textContent = `${scale.toFixed(1)}×`;
  }
}

function releaseStickyModifiers(): void {
  if (stickyModifiers.size === 0) return;
  for (const [code, key] of stickyModifiers.entries()) {
    stream?.sendInput({ kind: "key", code, key, down: false });
  }
  stickyModifiers.clear();
  for (const btn of dom.shortcutBar.querySelectorAll<HTMLButtonElement>("[data-mod-code]")) {
    btn.classList.remove("active");
  }
}

function sendTapKey(code: string, key: string): void {
  if (!stream) return;
  stream.sendInput({ kind: "key", code, key, down: true });
  stream.sendInput({ kind: "key", code, key, down: false });
  if (stickyModifiers.size > 0) {
    releaseStickyModifiers();
  }
}

function sendShortcutCombo(combo: string): void {
  if (!stream) return;
  releaseStickyModifiers();
  const useMacMeta = remoteHostOs === "macos";
  const primaryCode = useMacMeta
    ? remoteSwapCmdCtrl
      ? "ControlLeft"
      : "MetaLeft"
    : remoteSwapCmdCtrl
      ? "MetaLeft"
      : "ControlLeft";
  const primaryKey = primaryCode === "MetaLeft" ? "Meta" : "Control";

  const pressCombo = (mods: Array<[string, string]>, code: string, key: string): void => {
    for (const [mCode, mKey] of mods) {
      stream?.sendInput({ kind: "key", code: mCode, key: mKey, down: true });
    }
    stream?.sendInput({ kind: "key", code, key, down: true });
    stream?.sendInput({ kind: "key", code, key, down: false });
    for (let i = mods.length - 1; i >= 0; i--) {
      const [mCode, mKey] = mods[i];
      stream?.sendInput({ kind: "key", code: mCode, key: mKey, down: false });
    }
  };

  switch (combo) {
    case "copy":
      pressCombo([[primaryCode, primaryKey]], "KeyC", "c");
      break;
    case "paste":
      pressCombo([[primaryCode, primaryKey]], "KeyV", "v");
      break;
    case "select_all":
      pressCombo([[primaryCode, primaryKey]], "KeyA", "a");
      break;
    case "undo":
      pressCombo([[primaryCode, primaryKey]], "KeyZ", "z");
      break;
    case "alt_tab":
      if (useMacMeta) {
        pressCombo([[primaryCode, primaryKey]], "Tab", "Tab");
      } else {
        pressCombo([["AltLeft", "Alt"]], "Tab", "Tab");
      }
      break;
    case "desktop":
      if (useMacMeta) {
        pressCombo([["F11", "F11"]], "F11", "F11");
      } else {
        const winCode = remoteSwapCmdCtrl ? "ControlLeft" : "MetaLeft";
        const winKey = winCode === "MetaLeft" ? "Meta" : "Control";
        pressCombo([[winCode, winKey]], "KeyD", "d");
      }
      break;
    default:
      break;
  }
}

function ensureMobileSelects(): void {
  if (!isAndroidMode) return;
  if (!mobileSelects) {
    mobileSelects = createMobileSelectController({
      onBeforeOpen: (variant) => {
        if (variant === "player") {
          closeAllViewerPopovers(false);
          expandPlayerBar();
        }
      },
      shouldDeferOutsideClose: (target, variant) =>
        variant === "player" && target === dom.canvas,
    });
  }
  const setTouchMode = document.getElementById("setTouchMode");
  if (setTouchMode instanceof HTMLSelectElement) {
    mobileSelects.attach({ select: setTouchMode, variant: "form" });
  }
  const setTheme = document.getElementById("setTheme");
  if (setTheme instanceof HTMLSelectElement) {
    mobileSelects.attach({ select: setTheme, variant: "form" });
  }
  mobileSelects.attach({ select: dom.viewerQuality, variant: "player" });
  mobileSelects.attach({ select: dom.viewerDisplay, variant: "player" });
  mobileSelects.syncAll();
}

function applyPlatformModeUi(): void {
  const controllerOnly = isControllerOnly();
  isAndroidMode = isAndroidMode || (appInfo?.os ?? "") === "android";
  document.documentElement.classList.toggle("platform-android", isAndroidMode);
  document.documentElement.classList.toggle("controller-only", controllerOnly);
  dom.mobileRoleBadge.classList.toggle("hidden", !controllerOnly);
  dom.btnTouchMode.classList.toggle("hidden", !isAndroidMode);
  dom.btnRightClick.classList.toggle("hidden", !isAndroidMode);
  dom.btnShortcutBar.classList.toggle("hidden", !isAndroidMode);
  dom.btnRotateScreen.classList.toggle("hidden", !isAndroidMode);
  ensureMobileSelects();
  syncTouchModeUi();
}

function blurOnTouch(target: EventTarget | null): void {
  if (!isAndroidMode) return;
  if (target instanceof HTMLElement) {
    target.blur();
  }
}

function toast(message: string, kind: "info" | "error" = "info"): void {
  const node = document.createElement("div");
  node.className = `toast ${kind}`;
  node.textContent = message;
  document.body.appendChild(node);
  window.setTimeout(() => node.classList.add("show"), 16);
  window.setTimeout(() => {
    node.classList.remove("show");
    window.setTimeout(() => node.remove(), 240);
  }, kind === "error" ? 5200 : 3000);
}

function renderMacPermissionsButton(): void {
  const mac = (appInfo?.os ?? "") === "macos";
  dom.btnMacPermissions.classList.toggle("hidden", !mac);
  if (!mac || !appInfo) return;

  const granted =
    Number(appInfo.screen_capture_granted) + Number(appInfo.accessibility_granted);
  if (granted === 2) {
    dom.macPermBadge.textContent = "已就绪";
    dom.macPermBadge.className = "perm-entry-badge ok";
    dom.btnMacPermissions.classList.remove("needs-attention");
  } else {
    dom.macPermBadge.textContent = `待授权 ${granted}/2`;
    dom.macPermBadge.className = "perm-entry-badge warn";
    dom.btnMacPermissions.classList.add("needs-attention");
  }
}

function syncMacPermissionsState(status: MacosPermissionsStatus): void {
  if (!appInfo) return;
  appInfo.screen_capture_granted = status.screen_recording;
  appInfo.accessibility_granted = status.accessibility;
  renderMacPermissionsButton();
  permissionsPanel?.applyStatus(status);
}

async function refreshMacPermissions(): Promise<void> {
  if (!isTauri || appInfo?.os !== "macos") return;
  try {
    const status = await getMacosPermissions();
    syncMacPermissionsState(status);
  } catch {
    /* 忽略权限刷新异常 */
  }
}

/* -------------------------------------------------------------- 渲染状态 */

function renderHost(): void {
  if (isControllerOnly()) {
    dom.toggleHost.checked = false;
    dom.toggleHost.disabled = true;
    return;
  }
  const running = snapshot?.running ?? false;
  dom.toggleHost.checked = running;
  dom.netBadge.textContent = running ? (snapshot?.connected ? "被控中" : "已开启") : "未启动";
  dom.netBadge.className = `badge ${running ? (snapshot?.connected ? "busy" : "on") : ""}`;

  if (running) {
    dom.hostState.textContent = snapshot?.connected
      ? `正在被 ${snapshot.client ?? "其它设备"} 控制`
      : "被控服务已开启，等待连接";
  } else {
    dom.hostState.textContent = "被控服务已关闭";
  }

  const address = snapshot?.address ?? null;
  const port = snapshot?.port ?? settings.port;
  dom.hostAddress.textContent = running && address ? `${address}:${port}` : "—";
  dom.hostAddressBtn.disabled = !(running && address);
  dom.hostPort.textContent = String(port);
  const fullEncoderText =
    settings.codec === "jpeg"
      ? "JPEG（已强制软件编码）"
      : appInfo?.hw_encoder
        ? encoderLabel(appInfo.hw_encoder, "h264")
        : "JPEG（未检测到 H.264 硬件编码器）";
  dom.hostEncoder.textContent =
    settings.codec === "jpeg"
      ? "JPEG 软编"
      : appInfo?.hw_encoder
        ? shortEncoderLabel(appInfo.hw_encoder, "h264")
        : "JPEG 软编";
  dom.hostEncoder.title = fullEncoderText;
  dom.hostToken.textContent = settings.token ? "已设置" : "未设置";
  const stats = snapshot?.stats;
  dom.hostScreen.textContent =
    running && stats && stats.screen_width > 0 ? `${stats.screen_width} × ${stats.screen_height}` : "—";

  renderMacPermissionsButton();
  dom.toggleHost.disabled = !isTauri;
  if (!isTauri) {
    dom.hostState.textContent = "浏览器预览模式，请在 Tauri 窗口中运行被控";
  }
  const showHostSend = Boolean(isTauri && running && snapshot?.connected);
  dom.btnHostDisconnect.classList.toggle("hidden", !showHostSend);
  dom.btnHostDisconnect.disabled = hostDisconnecting;

  if (running && snapshot?.connected) {
    const fps = Math.round(stats?.fps ?? 0);
    dom.kpiHostDot.className = "kpi-dot accent";
    if (fps > 0) {
      dom.kpiHostMetric.textContent = String(fps);
      dom.kpiHostMetric.classList.remove("compact");
      dom.kpiHostUnit.textContent = "fps";
      dom.kpiHostUnit.classList.remove("hidden");
    } else {
      dom.kpiHostMetric.textContent = "被控中";
      dom.kpiHostMetric.classList.add("compact");
      dom.kpiHostUnit.classList.add("hidden");
    }
    dom.kpiHostSub.textContent = `已连接：${snapshot.client ?? "主控端"}`;
  } else if (running) {
    dom.kpiHostDot.className = "kpi-dot ok";
    dom.kpiHostMetric.textContent = String(port);
    dom.kpiHostMetric.classList.remove("compact");
    dom.kpiHostUnit.textContent = "端口监听";
    dom.kpiHostUnit.classList.remove("hidden");
    dom.kpiHostSub.textContent = address ? `${address} · 等待连接` : "被控服务运行中";
  } else {
    dom.kpiHostDot.className = "kpi-dot";
    dom.kpiHostMetric.textContent = "未运行";
    dom.kpiHostMetric.classList.add("compact");
    dom.kpiHostUnit.classList.add("hidden");
    dom.kpiHostSub.textContent = isTauri
      ? "开启左侧开关即可接受连接"
      : "浏览器预览模式";
  }

  transfersPanel?.render();
}

function peerCardKey(peer: PeerView): string {
  return `${peer.address}:${peer.port}:${peer.name}`;
}

function createPeerDeviceSvg(os: string): SVGSVGElement {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 20 20");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.6");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");

  if (os === "macos") {
    const rect = document.createElementNS(ns, "rect");
    rect.setAttribute("x", "3");
    rect.setAttribute("y", "4");
    rect.setAttribute("width", "14");
    rect.setAttribute("height", "9.5");
    rect.setAttribute("rx", "1.8");
    const base = document.createElementNS(ns, "path");
    base.setAttribute("d", "M1.8 16h16.4");
    svg.append(rect, base);
  } else {
    const rect = document.createElementNS(ns, "rect");
    rect.setAttribute("x", "2.5");
    rect.setAttribute("y", "3.5");
    rect.setAttribute("width", "15");
    rect.setAttribute("height", "10.5");
    rect.setAttribute("rx", "2");
    const stand = document.createElementNS(ns, "path");
    stand.setAttribute("d", "M7 16.5h6M10 14v2.5");
    svg.append(rect, stand);
  }
  return svg;
}

function renderPeers(): void {
  dom.peerList.replaceChildren();
  const onlineCount = peers.filter((p) => p.serving).length;
  const lockedCount = peers.filter((p) => p.serving && p.requires_token).length;
  dom.peerCount.textContent = `${onlineCount} 台在线`;
  dom.peerCount.classList.toggle("is-empty", onlineCount === 0);
  dom.kpiOnlinePeers.textContent = String(onlineCount);
  dom.kpiOnlineDot.className = `kpi-dot ${onlineCount > 0 ? "ok" : ""}`;
  dom.kpiOnlineSub.textContent =
    onlineCount > 0 ? "可立即发起低延迟直连" : "等待局域网设备开启被控";
  dom.kpiTotalPeers.textContent = String(peers.length);
  dom.kpiLockedSub.textContent =
    lockedCount > 0 ? `其中 ${lockedCount} 台已设连接密码` : "当前无密码保护设备";

  if (peers.length === 0) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = isTauri
      ? isControllerOnly()
        ? "没有发现可控制的电脑。确认对方已开启 NearDesk 被控服务，并与手机连接同一 Wi-Fi。"
        : "没有发现设备。确认对方已开启被控，并与本机在同一局域网。"
      : isControllerOnly()
        ? "浏览器预览模式不支持 UDP 发现，可在上方通过 IP 直连测试。"
        : "浏览器预览模式不支持 UDP 发现，可在左侧通过 IP 直连测试。";
    dom.peerList.appendChild(empty);
    return;
  }

  for (const peer of peers) {
    const card = document.createElement("article");
    card.className = "peer";
    card.dataset.peerKey = peerCardKey(peer);

    const head = document.createElement("div");
    head.className = "peer-head";

    const identity = document.createElement("div");
    identity.className = "peer-identity";

    const avatar = document.createElement("span");
    avatar.className = `peer-avatar${peer.serving ? "" : " is-offline"}`;
    avatar.appendChild(createPeerDeviceSvg(peer.os));

    const info = document.createElement("div");
    info.className = "peer-info";

    const name = document.createElement("div");
    name.className = "peer-name";
    name.textContent = peer.name;

    const osSub = document.createElement("div");
    osSub.className = "peer-os";
    osSub.textContent = peer.version ? `${osLabel(peer.os)} · v${peer.version}` : osLabel(peer.os);

    info.append(name, osSub);
    identity.append(avatar, info);

    const statusPill = document.createElement("span");
    statusPill.className = `peer-status-pill${peer.serving ? " is-online" : ""}`;
    statusPill.textContent = peer.serving ? "在线" : "未运行";

    head.append(identity, statusPill);

    const foot = document.createElement("div");
    foot.className = "peer-foot";

    const meta = document.createElement("div");
    meta.className = "peer-meta";

    const addr = document.createElement("div");
    addr.className = "peer-addr";
    addr.textContent = `${peer.address}:${peer.port}`;

    const tags = document.createElement("div");
    tags.className = "peer-tags";
    if (peer.screen && peer.screen.width > 0 && peer.screen.height > 0) {
      const resTag = document.createElement("span");
      resTag.className = "peer-tag";
      resTag.textContent = `${peer.screen.width} × ${peer.screen.height}`;
      tags.appendChild(resTag);
    }
    if (peer.requires_token) {
      const lockTag = document.createElement("span");
      lockTag.className = "peer-tag is-lock";
      lockTag.textContent = "需要密码";
      tags.appendChild(lockTag);
    }
    if (!peer.serving) {
      const offTag = document.createElement("span");
      offTag.className = "peer-tag";
      offTag.textContent = "未开启被控服务";
      tags.appendChild(offTag);
    } else if (tags.childElementCount === 0) {
      const readyTag = document.createElement("span");
      readyTag.className = "peer-tag";
      readyTag.textContent = "免密直连";
      tags.appendChild(readyTag);
    }

    meta.append(addr, tags);

    const action = document.createElement("button");
    action.className = "btn mini primary peer-action-btn";
    action.type = "button";
    action.textContent = "连接";
    action.disabled = !peer.serving;
    action.addEventListener("click", () => {
      if (peer.requires_token) {
        showTokenPrompt(card, peer);
        return;
      }
      void connectTo(connectionAddresses(peer), peer.port, "", peer.name, peer);
    });

    foot.append(meta, action);
    card.append(head, foot);
    dom.peerList.appendChild(card);
  }
}

/** 需要密码时在卡片内就地展开输入框，避免依赖 WebView 不支持的原生 prompt。 */
function showTokenPrompt(card: HTMLElement, peer: PeerView): void {
  const existing = card.querySelector<HTMLInputElement>(".peer-token input");
  if (existing) {
    existing.focus();
    existing.select();
    return;
  }
  const row = document.createElement("div");
  row.className = "peer-token";

  const input = document.createElement("input");
  input.type = "password";
  input.placeholder = "输入连接密码";
  input.autocomplete = "off";

  const confirm = document.createElement("button");
  confirm.className = "btn mini primary";
  confirm.type = "button";
  confirm.textContent = "确认";

  let submitting = false;
  const submit = (): void => {
    if (submitting) return;
    const trimmed = input.value.trim();
    if (!trimmed) {
      toast("请输入连接密码", "error");
      input.focus();
      return;
    }
    submitting = true;
    confirm.disabled = true;
    void connectTo(connectionAddresses(peer), peer.port, trimmed, peer.name, peer).finally(() => {
      submitting = false;
      confirm.disabled = false;
    });
  };
  confirm.addEventListener("click", submit);
  input.addEventListener("keydown", (event) => {
    if (event.key === "Enter" && !event.isComposing) submit();
  });

  row.append(input, confirm);
  card.appendChild(row);
  input.focus();
}

/* ------------------------------------------------------------ 主控会话 */

function showOverlay(text: string): void {
  dom.overlayText.textContent = text;
  dom.overlay.classList.remove("hidden");
}

function hideOverlay(): void {
  dom.overlay.classList.add("hidden");
}

function pushReceivedText(text: string): void {
  if (!text) return;
  receivedTexts.unshift(text);
  if (receivedTexts.length > 20) {
    receivedTexts.length = 20;
  }
  renderHostTransfers();
}

function renderTransferList(
  container: HTMLElement,
  sends: TransferBatchItem[],
  receives: Map<number, TransferBatchItem>,
  onCancel: (batchId: number) => void,
): boolean {
  const receiveList = Array.from(receives.values()).reverse();
  const items = [...sends, ...receiveList].slice(0, 12);
  container.classList.toggle("hidden", items.length === 0);
  container.replaceChildren();

  let hasActive = false;
  for (const item of items) {
    if (item.status === "active") hasActive = true;

    const row = document.createElement("div");
    row.className = "transfer-item";

    const top = document.createElement("div");
    top.className = "transfer-top";

    const name = document.createElement("span");
    name.className = "transfer-name";
    name.textContent = `${item.direction === "send" ? "↑" : "↓"} ${item.name}`;
    name.title = item.savedPath ? `${item.name}\n保存位置：${item.savedPath}` : item.name;
    top.appendChild(name);

    if (item.status === "active" && item.direction === "send") {
      const cancelBtn = document.createElement("button");
      cancelBtn.type = "button";
      cancelBtn.className = "mini-link";
      cancelBtn.textContent = "取消";
      cancelBtn.addEventListener("click", () => onCancel(item.id));
      top.appendChild(cancelBtn);
    }

    const bar = document.createElement("div");
    bar.className = "transfer-bar";
    const fill = document.createElement("div");
    const pct =
      item.status === "done"
        ? 100
        : item.totalBytes > 0
          ? Math.min(100, Math.round((item.doneBytes / item.totalBytes) * 100))
          : 0;
    fill.className = `transfer-bar-fill ${item.status === "done" ? "done" : item.status === "error" || item.status === "cancelled" ? "error" : ""}`;
    fill.style.width = `${pct}%`;
    bar.appendChild(fill);

    const meta = document.createElement("div");
    meta.className = `transfer-meta ${item.status === "error" ? "error" : ""}`;
    const left = document.createElement("span");
    const right = document.createElement("span");
    if (item.status === "active") {
      left.textContent =
        item.totalFiles > 1 ? `${item.doneFiles}/${item.totalFiles} 项` : "传输中";
      right.textContent =
        item.totalBytes > 0
          ? `${formatBytes(item.doneBytes)} / ${formatBytes(item.totalBytes)}`
          : "";
    } else if (item.status === "done") {
      left.textContent = item.totalFiles > 1 ? `已完成 ${item.totalFiles} 项` : "已完成";
      right.textContent = item.totalBytes > 0 ? formatBytes(item.totalBytes) : "";
    } else if (item.status === "cancelled") {
      left.textContent = "已取消";
      right.textContent = "";
    } else {
      left.textContent = item.error ? `失败：${item.error}` : "传输失败";
      right.textContent = "";
    }
    meta.append(left, right);

    row.append(top, bar, meta);
    container.appendChild(row);
  }
  return hasActive;
}

function renderViewerTransfers(): void {
  const hasActive = renderTransferList(
    dom.viewerTransferList,
    viewerSendBatches,
    viewerReceiveItems,
    (batchId) => viewerSender?.cancelBatch(batchId),
  );
  dom.fileActiveDot.classList.toggle("hidden", !hasActive);
  dom.dockFileActiveDot.classList.toggle("hidden", !hasActive);
}

type ViewerPopoverKind = "audio" | "text" | "file" | "shortcut";

function hasOpenViewerPopover(): boolean {
  return (
    !dom.audioPopover.classList.contains("hidden") ||
    !dom.textPopover.classList.contains("hidden") ||
    !dom.filePopover.classList.contains("hidden") ||
    !dom.shortcutBar.classList.contains("hidden") ||
    Boolean(mobileSelects?.isOpenVariant("player"))
  );
}

function closeAllViewerPopovers(focusCanvas = false): void {
  mobileSelects?.close();
  dom.audioPopover.classList.add("hidden");
  dom.btnAudio.classList.remove("active");
  dom.textPopover.classList.add("hidden");
  dom.btnTextToggle.classList.remove("active");
  dom.filePopover.classList.add("hidden");
  dom.btnFileToggle.classList.remove("active");
  dom.shortcutBar.classList.add("hidden");
  dom.btnShortcutBar.classList.remove("active");
  releaseStickyModifiers();
  if (isAndroidMode) {
    const active = document.activeElement;
    if (active instanceof HTMLElement && dom.viewer.contains(active)) {
      active.blur();
    }
  } else if (focusCanvas && stream && isViewerActive()) {
    dom.canvas.focus();
  }
}

function toggleViewerPopover(kind: ViewerPopoverKind): void {
  const map: Record<ViewerPopoverKind, { panel: HTMLElement; button: HTMLButtonElement }> = {
    audio: { panel: dom.audioPopover, button: dom.btnAudio },
    text: { panel: dom.textPopover, button: dom.btnTextToggle },
    file: { panel: dom.filePopover, button: dom.btnFileToggle },
    shortcut: { panel: dom.shortcutBar, button: dom.btnShortcutBar },
  };
  const { panel, button } = map[kind];
  const wasOpen = !panel.classList.contains("hidden");
  closeAllViewerPopovers(false);
  if (!wasOpen) {
    if (kind === "text") {
      remoteKeysDown.clear();
      stream?.releaseModifiers();
    }
    panel.classList.remove("hidden");
    button.classList.add("active");
    expandPlayerBar();
    if (kind === "text") {
      dom.inputText.focus();
    } else {
      blurOnTouch(button);
    }
  } else {
    blurOnTouch(button);
    if (!isAndroidMode) {
      schedulePlayerBarCollapse();
      if (kind === "text" && stream && isViewerActive()) {
        dom.canvas.focus();
      }
    }
  }
  syncSyntheticCopyGuard();
}

function cancelPlayerBarCollapse(): void {
  if (playerBarCollapseTimer !== null) {
    window.clearTimeout(playerBarCollapseTimer);
    playerBarCollapseTimer = null;
  }
}

function setPlayerBarExpanded(expanded: boolean): void {
  dom.playerDock.classList.toggle("is-expanded", expanded);
  dom.playerDockHandle.setAttribute("aria-expanded", String(expanded));
  const handleLabel = expanded ? "收起工具栏" : "展开工具栏";
  dom.playerDockHandle.title = handleLabel;
  dom.playerDockHandle.setAttribute("aria-label", handleLabel);
  if (!expanded && isAndroidMode) {
    const active = document.activeElement;
    if (active instanceof HTMLElement && dom.playerDock.contains(active)) {
      active.blur();
    }
  }
}

function collapsePlayerBarNow(): void {
  cancelPlayerBarCollapse();
  if (hasOpenViewerPopover() || playerVolumeDragging) return;
  setPlayerBarExpanded(false);
}

function schedulePlayerBarCollapse(delay = PLAYER_BAR_COLLAPSE_MS): void {
  cancelPlayerBarCollapse();
  if (hasOpenViewerPopover() || playerDockHovered || playerVolumeDragging) return;
  playerBarCollapseTimer = window.setTimeout(() => {
    playerBarCollapseTimer = null;
    if (!hasOpenViewerPopover() && !playerDockHovered && !playerVolumeDragging) {
      setPlayerBarExpanded(false);
    }
  }, delay);
}

function expandPlayerBar(autoHideAfterMs?: number): void {
  cancelPlayerBarCollapse();
  setPlayerBarExpanded(true);
  if (autoHideAfterMs !== undefined) {
    schedulePlayerBarCollapse(autoHideAfterMs);
  }
}

function getWorkspaceViewElement(view: WorkspaceView): HTMLElement {
  switch (view) {
    case "welcome":
      return dom.welcome;
    case "transfers":
      return dom.transfersView;
    case "permissions":
      return dom.permissionsView;
    case "settings":
      return dom.settingsView;
    case "viewer":
      return dom.viewer;
  }
}

function isViewerActive(): boolean {
  return isViewingSession && activeWorkspaceView === "viewer";
}

function baseWorkspaceView(): "welcome" | "viewer" {
  return isViewingSession ? "viewer" : "welcome";
}

function clearViewAnimationClasses(node: HTMLElement): void {
  node.classList.remove(
    "anim-in-forward",
    "anim-out-forward",
    "anim-in-back",
    "anim-out-back",
    "is-leaving",
  );
}

function cancelViewCleanupTimer(view: WorkspaceView): void {
  const timer = viewCleanupTimers.get(view);
  if (timer !== undefined) {
    window.clearTimeout(timer);
    viewCleanupTimers.delete(view);
  }
}

function updateBackButtonLabels(): void {
  const label = isViewingSession ? "返回远程画面" : "返回设备列表";
  for (const node of document.querySelectorAll<HTMLElement>("[data-back-label]")) {
    node.textContent = label;
  }
}

function updateNavActiveStates(): void {
  dom.btnHostTransfers.classList.toggle("is-active", activeWorkspaceView === "transfers");
  dom.btnMacPermissions.classList.toggle("is-active", activeWorkspaceView === "permissions");
  dom.btnSettings.classList.toggle("is-active", activeWorkspaceView === "settings");
}

function switchWorkspaceView(next: WorkspaceView, animate = true): void {
  const prev = activeWorkspaceView;
  if (next === prev) return;
  mobileSelects?.close();

  if (prev === "settings") {
    settingsPanel?.onLeave();
  } else if (prev === "permissions") {
    permissionsPanel?.onLeave();
  } else if (prev === "viewer") {
    exitRelativeMouse(true);
    activeButtons = 0;
    remoteKeysDown.clear();
    stream?.releaseModifiers();
    closeAllViewerPopovers(false);
  }

  const prevEl = getWorkspaceViewElement(prev);
  const nextEl = getWorkspaceViewElement(next);
  const allViews: WorkspaceView[] = ["welcome", "transfers", "permissions", "settings", "viewer"];

  for (const view of allViews) {
    if (view !== prev && view !== next) {
      cancelViewCleanupTimer(view);
      const otherEl = getWorkspaceViewElement(view);
      clearViewAnimationClasses(otherEl);
      otherEl.classList.remove("is-active");
      otherEl.classList.add("hidden");
    }
  }

  cancelViewCleanupTimer(prev);
  cancelViewCleanupTimer(next);
  clearViewAnimationClasses(prevEl);
  clearViewAnimationClasses(nextEl);

  const forward =
    WORKSPACE_VIEW_ORDER[next] !== WORKSPACE_VIEW_ORDER[prev]
      ? WORKSPACE_VIEW_ORDER[next] > WORKSPACE_VIEW_ORDER[prev]
      : next === "viewer";

  if (!animate) {
    prevEl.classList.remove("is-active");
    prevEl.classList.add("hidden");
    nextEl.classList.remove("hidden");
    nextEl.classList.add("is-active");
  } else {
    prevEl.classList.remove("is-active", "hidden");
    prevEl.classList.add("is-leaving", forward ? "anim-out-forward" : "anim-out-back");

    nextEl.classList.remove("hidden", "is-leaving");
    // 强制重排以支持快速连续切换时重新触发 CSS 动画。
    void nextEl.offsetWidth;
    nextEl.classList.add("is-active", forward ? "anim-in-forward" : "anim-in-back");

    viewCleanupTimers.set(
      prev,
      window.setTimeout(() => {
        viewCleanupTimers.delete(prev);
        clearViewAnimationClasses(prevEl);
        if (activeWorkspaceView !== prev) {
          prevEl.classList.add("hidden");
        }
      }, VIEW_ANIMATION_MS),
    );

    viewCleanupTimers.set(
      next,
      window.setTimeout(() => {
        viewCleanupTimers.delete(next);
        clearViewAnimationClasses(nextEl);
        if (next === "viewer" && activeWorkspaceView === "viewer") {
          const size = readCanvasCssSize();
          if (size.width > 0 && size.height > 0) {
            canvasRectW = size.width;
            canvasRectH = size.height;
          }
          canvasLayout.dirty = true;
          redrawLastFrameIfReady();
          touchInput?.syncCursorVisual();
        }
      }, VIEW_ANIMATION_MS),
    );
  }

  activeWorkspaceView = next;
  dom.app.classList.toggle("is-subpage", next !== "welcome" && next !== "viewer");
  updateNavActiveStates();
  updateBackButtonLabels();

  if (next === "settings") {
    void settingsPanel?.onEnter();
  } else if (next === "transfers") {
    transfersPanel?.render();
  } else if (next === "permissions") {
    permissionsPanel?.onEnter();
  } else if (next === "viewer") {
    const size = readCanvasCssSize();
    if (size.width > 0 && size.height > 0) {
      canvasRectW = size.width;
      canvasRectH = size.height;
    }
    canvasLayout.dirty = true;
    stream?.requestKeyframe();
    dom.canvas.focus();
  }
}

function toggleWorkspaceSubpage(target: "transfers" | "permissions" | "settings"): void {
  if (activeWorkspaceView === target) {
    switchWorkspaceView(baseWorkspaceView(), true);
  } else {
    switchWorkspaceView(target, true);
  }
}

function renderHostTransfers(): void {
  const receiveList = Array.from(hostReceiveItems.values());
  const totalCount = hostSendBatches.length + receiveList.length + receivedTexts.length;
  const hasActive =
    hostSendBatches.some((item) => item.status === "active") ||
    receiveList.some((item) => item.status === "active");
  dom.hostTransferBadge.textContent = String(totalCount);
  dom.hostTransferBadge.classList.toggle("hidden", totalCount === 0);
  dom.hostTransferActiveDot.classList.toggle("hidden", !hasActive);
  transfersPanel?.render();
}

function createHostSender(): FileSendQueue {
  return new FileSendQueue(
    2,
    {
      sendOffer: async (transferId, path, size, isDir) => {
        await hostSendFileControl({
          t: "file_offer",
          transfer_id: transferId,
          path,
          size,
          is_dir: isDir,
        });
      },
      sendChunk: async (transferId, offset, eof, data) => {
        await hostSendFileChunk(transferId, offset, eof, data);
      },
      sendCancel: async (transferId) => {
        await hostSendFileControl({ t: "file_cancel", transfer_id: transferId });
      },
      getBufferedAmount: () => 0,
    },
    (batches) => {
      hostSendBatches = batches;
      renderHostTransfers();
    },
  );
}

function sendEntriesFromViewer(entries: TransferEntry[]): void {
  if (entries.length === 0) return;
  if (!viewerSender || !stream?.connected) {
    toast("当前未连接到被控端", "error");
    return;
  }
  const batch = viewerSender.enqueue(entries);
  if (batch) {
    closeAllViewerPopovers(false);
    dom.filePopover.classList.remove("hidden");
    dom.btnFileToggle.classList.add("active");
    expandPlayerBar();
    toast(`开始发送：${batch.name}`);
  }
}

function sendEntriesFromHost(entries: TransferEntry[]): void {
  if (entries.length === 0) return;
  if (!snapshot?.connected) {
    toast("当前没有主控端连接", "error");
    return;
  }
  hostSender ??= createHostSender();
  const batch = hostSender.enqueue(entries);
  if (batch) {
    toast(`开始发送：${batch.name}`);
  }
}

function enterViewer(peerName: string): void {
  isViewingSession = true;
  dom.app.classList.add("is-viewing");
  setWindowFullscreenUi(false);
  updateBackButtonLabels();
  switchWorkspaceView("viewer", true);
  closeAllViewerPopovers(false);
  touchInput?.reset();
  syncZoomButton(1);
  if (isAndroidMode) {
    const bridge = getAndroidBridge();
    bridge?.setKeepScreenOn?.(true);
    bridge?.setImmersive?.(true);
  }
  dom.dockFileActiveDot.classList.add("hidden");
  dom.viewerDropOverlay.classList.add("hidden");
  viewerDragDepth = 0;
  playerDockHovered = false;
  playerVolumeDragging = false;
  expandPlayerBar(PLAYER_BAR_INITIAL_HIDE_MS);
  dom.hudPeer.textContent = peerName;
  dom.hudCodec.textContent = "—";
  dom.hudCodec.title = "";
  dom.hudFps.textContent = "0 fps";
  dom.hudFps.title = "编码发送帧率 / 采集帧率";
  dom.hudKbps.textContent = "0 kbps";
  dom.hudKbps.title = "实际码率 / 目标码率";
  dom.hudLatency.textContent = "— ms";
  dom.hudResolution.textContent = "—";
  audioAvailable = false;
  audioMuted = false;
  hostAudioMuted = false;
  audioRoute = "both";
  userOverrodeAudioRoute = false;
  const size = readCanvasCssSize();
  canvasRectW = size.width;
  canvasRectH = size.height;
  canvasLayout.dirty = true;
  remoteKeysDown.clear();
  renderAudioControls();
  dom.canvas.focus();
  syncSyntheticCopyGuard();
}

const AUDIO_ROUTE_LABELS: Record<AudioRouteMode, string> = {
  viewer_only: "声音在本机（远程端静音）",
  host_only: "声音在远程端（本机静音）",
  both: "两端均播放",
  mute_all: "两端均静音",
};

function applyAudioRoute(route: AudioRouteMode, notifyHost: boolean, showToast = false): void {
  const effectiveRoute: AudioRouteMode =
    !audioAvailable && (route === "viewer_only" || route === "both")
      ? route === "viewer_only"
        ? "mute_all"
        : "host_only"
      : route;

  audioRoute = effectiveRoute;
  const playLocal = audioAvailable && (effectiveRoute === "viewer_only" || effectiveRoute === "both");
  const muteRemote = effectiveRoute === "viewer_only" || effectiveRoute === "mute_all";

  audioMuted = !playLocal;
  hostAudioMuted = muteRemote;
  audioPlayer?.setMuted(audioMuted);
  if (!audioMuted) {
    audioPlayer?.resume();
  }
  if (notifyHost && stream) {
    stream.setAudioEnabled(playLocal, muteRemote);
  }
  renderAudioControls();
  if (showToast) {
    toast(AUDIO_ROUTE_LABELS[effectiveRoute]);
  }
}

function renderAudioControls(): void {
  const localMutedOrOff = !audioAvailable || audioMuted;
  dom.btnAudio.disabled = !stream;
  dom.audioVolume.disabled = !audioAvailable || audioMuted;
  dom.btnAudio.classList.toggle("muted", localMutedOrOff);
  dom.iconAudioOn.classList.toggle("hidden", localMutedOrOff);
  dom.iconAudioOff.classList.toggle("hidden", !localMutedOrOff);
  const label = stream ? `声音输出：${AUDIO_ROUTE_LABELS[audioRoute]}` : "声音输出设置";
  dom.btnAudio.title = label;
  dom.btnAudio.setAttribute("aria-label", label);

  for (const btn of dom.audioPopover.querySelectorAll<HTMLButtonElement>("[data-audio-route]")) {
    const mode = btn.dataset.audioRoute as AudioRouteMode | undefined;
    if (!mode) continue;
    const needsStream = mode === "viewer_only" || mode === "both";
    const disabled = needsStream && !audioAvailable;
    const selected = mode === audioRoute;
    btn.disabled = disabled;
    btn.classList.toggle("is-selected", selected);
    btn.setAttribute("aria-checked", String(selected));
  }
}

function leaveViewer(): void {
  remoteCursorVisible = null;
  exitRelativeMouse(true);
  setWindowFullscreenUi(false);
  void exitFullscreenIfNeeded();
  if (renderRafId !== null) {
    window.cancelAnimationFrame(renderRafId);
    renderRafId = null;
  }
  if (pendingRenderFrame) {
    pendingRenderFrame.source.close();
    pendingRenderFrame = null;
  }
  if (resizeKeyframeTimer !== null) {
    window.clearTimeout(resizeKeyframeTimer);
    resizeKeyframeTimer = null;
  }
  audioPlayer?.close();
  audioPlayer = null;
  audioAvailable = false;
  audioMuted = false;
  hostAudioMuted = false;
  audioRoute = "both";
  userOverrodeAudioRoute = false;
  renderAudioControls();
  viewerSender?.reset();
  viewerSender = null;
  viewerSendBatches = [];
  viewerReceiveItems.clear();
  renderViewerTransfers();
  void viewerFileReset();
  isViewingSession = false;
  dom.app.classList.remove("is-viewing");
  dom.hudReadonly.classList.add("hidden");
  dom.hudSwap.classList.add("hidden");
  dom.viewerDisplay.classList.add("hidden");
  closeAllViewerPopovers(false);
  touchInput?.reset();
  syncZoomButton(1);
  remoteHostOs = "";
  remoteSwapCmdCtrl = false;
  if (isAndroidMode) {
    landscapeLocked = false;
    dom.btnRotateScreen.classList.remove("active");
    const bridge = getAndroidBridge();
    bridge?.setKeepScreenOn?.(false);
    bridge?.setImmersive?.(false);
    bridge?.setOrientation?.("auto");
  }
  dom.dockFileActiveDot.classList.add("hidden");
  dom.viewerDropOverlay.classList.add("hidden");
  viewerDragDepth = 0;
  remoteKeysDown.clear();
  cancelPlayerBarCollapse();
  playerDockHovered = false;
  playerVolumeDragging = false;
  setPlayerBarExpanded(false);
  updateBackButtonLabels();
  if (activeWorkspaceView === "viewer") {
    switchWorkspaceView("welcome", true);
  }
  syncSyntheticCopyGuard();
  hideOverlay();
  canvasLayout.srcW = 0;
  canvasLayout.srcH = 0;
  canvasLayout.backingW = 0;
  canvasLayout.backingH = 0;
  canvasLayout.dx = 0;
  canvasLayout.dy = 0;
  canvasLayout.dw = 0;
  canvasLayout.dh = 0;
  canvasLayout.cssLeft = 0;
  canvasLayout.cssTop = 0;
  canvasLayout.cssWidth = 0;
  canvasLayout.cssHeight = 0;
  canvasLayout.dirty = true;
  canvasRectW = 0;
  canvasRectH = 0;
  const canvas = dom.canvas;
  if (webglRenderer) {
    webglRenderer.clear();
    canvas.width = 1;
    canvas.height = 1;
  } else {
    canvas.width = 0;
    canvas.height = 0;
    canvasCtx?.clearRect(0, 0, canvas.width, canvas.height);
  }
}

function connectionAddresses(peer: PeerView): string[] {
  const candidates = [peer.address, ...(peer.alt_addresses ?? [])]
    .map((address) => address.trim())
    .filter((address) => address.length > 0);
  return Array.from(new Set(candidates));
}

async function connectTo(
  addresses: string[],
  port: number,
  token: string,
  name: string,
  sourcePeer?: PeerView,
): Promise<void> {
  const normalizedToken = token.trim();
  const address = addresses[0];
  if (!address) {
    toast("设备没有可用地址", "error");
    return;
  }
  const fallbackAddresses = addresses.slice(1);
  if (!isTauri) {
    toast("浏览器预览模式无法发起真实连接，请用 npm run tauri dev 启动桌面应用", "error");
    return;
  }
  stream?.disconnect("切换设备");
  audioPlayer?.close();
  audioPlayer = new PcmAudioPlayer();
  audioPlayer.setVolume(clampNumber(dom.audioVolume.value, 100, 0, 100) / 100);
  audioPlayer.resume();

  enterViewer(name);
  showOverlay(`正在连接 ${name}（${address}:${port}）…`);

  const remote = {
    format: "",
    bitrateKbps: 0,
    screenWidth: 0,
    screenHeight: 0,
    encodedWidth: 0,
    encodedHeight: 0,
  };
  let receiveChain: Promise<void> = Promise.resolve();
  const enqueueReceive = (task: () => Promise<void>): void => {
    receiveChain = receiveChain.then(task).catch(() => {});
  };
  const renderResolution = (): void => {
    if (remote.screenWidth <= 0 || remote.screenHeight <= 0) return;
    const source = `${remote.screenWidth}×${remote.screenHeight}`;
    dom.hudResolution.textContent =
      remote.encodedWidth > 0 &&
      (remote.encodedWidth !== remote.screenWidth || remote.encodedHeight !== remote.screenHeight)
        ? `${source}→${remote.encodedWidth}×${remote.encodedHeight}`
        : source;
  };

  const client = new StreamClient({
    onStatus: (statusText) => {
      if (stream !== client) return;
      showOverlay(`${statusText}（${address}:${port}）`);
    },
    onWelcome: (info: WelcomeInfo) => {
      hideOverlay();
      dom.hudPeer.textContent = info.host;
      dom.hudCodec.textContent = compactCodecLabel(info.encoder, info.format);
      dom.hudCodec.title = encoderLabel(info.encoder, info.format);
      remote.format = info.format;
      remote.bitrateKbps = info.bitrate_kbps ?? 0;
      remote.screenWidth = info.screen.width;
      remote.screenHeight = info.screen.height;
      remoteHostOs = info.os;
      remoteSwapCmdCtrl = info.swap_cmd_ctrl;
      audioAvailable = Boolean(info.audio);
      hostAudioMuted = Boolean(info.host_audio_muted);
      if (userOverrodeAudioRoute) {
        // 已在底部栏手动调整过声音方案（例如断线重连后），继续以底部栏选择为准。
        applyAudioRoute(audioRoute, true, false);
      } else {
        const defaultRoute: AudioRouteMode = audioAvailable
          ? hostAudioMuted
            ? "viewer_only"
            : "both"
          : hostAudioMuted
            ? "mute_all"
            : "host_only";
        applyAudioRoute(defaultRoute, false, false);
      }
      renderResolution();
      dom.hudReadonly.classList.toggle("hidden", info.allow_input);
      dom.hudSwap.classList.toggle("hidden", !info.swap_cmd_ctrl);
      const availableDisplays = info.displays ?? [];
      dom.viewerDisplay.classList.toggle("hidden", availableDisplays.length <= 1);
      dom.viewerDisplay.innerHTML = "";
      for (const display of availableDisplays) {
        const option = document.createElement("option");
        option.value = String(display.id);
        option.textContent = `${display.name} · ${display.width}×${display.height}${display.is_primary ? "（主屏）" : ""}`;
        dom.viewerDisplay.appendChild(option);
      }
      const activeDisplayId =
        info.active_display_id ??
        availableDisplays.find((display) => display.is_primary)?.id ??
        availableDisplays[0]?.id ??
        null;
      if (activeDisplayId != null) {
        dom.viewerDisplay.value = String(activeDisplayId);
      }
      dom.viewerDisplay.onchange = () => {
        if (stream !== client) return;
        const value = Number(dom.viewerDisplay.value);
        dom.viewerDisplay.blur();
        if (!Number.isFinite(value)) return;
        client.setDisplay(value);
        toast("正在切换被控端显示器…");
      };
      const initialPreset = resolveQualityPreset(info.fps, info.bitrate_kbps);
      dom.viewerQuality.value = initialPreset.id;
      dom.viewerQuality.onchange = () => {
        if (stream !== client) return;
        const preset = QUALITY_PRESETS.find((p) => p.id === dom.viewerQuality.value);
        dom.viewerQuality.blur();
        if (!preset) return;
        client.setQuality({
          fps: preset.fps,
          bitrate_kbps: preset.bitrate_kbps,
          max_width: preset.max_width,
          jpeg_quality: preset.jpeg_quality,
        });
        remote.bitrateKbps = preset.bitrate_kbps;
        toast(`已切换画质：${preset.fps} fps · ${preset.bitrate_kbps / 1000} Mbps`);
      };
      viewerSender?.reset();
      viewerSender = new FileSendQueue(
        1,
        {
          sendOffer: (transferId, path, size, isDir) => {
            client.sendFileControl({
              t: "file_offer",
              transfer_id: transferId,
              path,
              size,
              is_dir: isDir,
            });
          },
          sendChunk: (transferId, offset, eof, data) => {
            client.sendFileChunk(transferId, offset, eof, data);
          },
          sendCancel: (transferId) => {
            client.sendFileControl({ t: "file_cancel", transfer_id: transferId });
          },
          getBufferedAmount: () => client.bufferedAmount,
        },
        (batches) => {
          if (stream !== client) return;
          viewerSendBatches = batches;
          renderViewerTransfers();
        },
      );
    },
    onFrame: ({ source, width, height }) => {
      if (width > 0 && height > 0 && (width !== remote.encodedWidth || height !== remote.encodedHeight)) {
        remote.encodedWidth = width;
        remote.encodedHeight = height;
        renderResolution();
      }
      queueDrawFrame(source, width, height);
    },
    onAudio: (frame) => {
      if (!audioMuted) {
        audioPlayer?.feed(frame.pcm, frame.sampleRate, frame.channels);
      }
    },
    onFileControl: (msg) => {
      if (stream !== client) return;
      if (msg.t === "file_offer") {
        enqueueReceive(async () => {
          if (stream !== client) return;
          const id = msg.transfer_id;
          const isDir = Boolean(msg.is_dir);
          viewerReceiveItems.set(id, {
            id: -id,
            direction: "receive",
            name: msg.path,
            totalFiles: 1,
            doneFiles: 0,
            totalBytes: msg.size,
            doneBytes: 0,
            status: "active",
          });
          renderViewerTransfers();
          try {
            const res = await viewerFileOffer(
              id,
              msg.path,
              msg.size,
              isDir,
              settings.download_dir,
            );
            if (stream !== client) return;
            if (res.kind === "accepted") {
              client.sendFileControl({ t: "file_accept", transfer_id: id });
            } else {
              const item = viewerReceiveItems.get(id);
              if (item) {
                item.doneFiles = 1;
                item.doneBytes = msg.size;
                item.status = "done";
                item.savedPath = res.saved_path;
                renderViewerTransfers();
              }
              client.sendFileControl({
                t: "file_complete",
                transfer_id: id,
                saved_path: res.saved_path,
              });
            }
          } catch (error) {
            const message = error instanceof Error ? error.message : String(error);
            const item = viewerReceiveItems.get(id);
            if (item) {
              item.status = "error";
              item.error = message;
              renderViewerTransfers();
            }
            client.sendFileControl({ t: "file_error", transfer_id: id, message });
          }
        });
        return;
      }

      if (msg.t === "file_cancel") {
        viewerSender?.handleSignal(msg);
        enqueueReceive(async () => {
          if (stream !== client) return;
          await viewerFileCancel(msg.transfer_id);
          const item = viewerReceiveItems.get(msg.transfer_id);
          if (item && item.status === "active") {
            item.status = "cancelled";
            renderViewerTransfers();
          }
        });
        return;
      }

      viewerSender?.handleSignal(msg);
    },
    onFileChunk: (chunk) => {
      if (stream !== client) return;
      enqueueReceive(async () => {
        if (stream !== client) return;
        const id = chunk.transferId;
        try {
          const res = await viewerFileChunk(id, chunk.offset, chunk.eof, chunk.data);
          if (stream !== client) return;
          const item = viewerReceiveItems.get(id);
          if (res.kind === "progress") {
            if (item) {
              item.doneBytes = res.received_bytes;
              renderViewerTransfers();
            }
            if (res.should_ack) {
              client.sendFileControl({
                t: "file_ack",
                transfer_id: id,
                received_bytes: res.received_bytes,
              });
            }
          } else {
            if (item) {
              item.doneFiles = 1;
              item.doneBytes = res.total_bytes;
              item.status = "done";
              item.savedPath = res.saved_path;
              renderViewerTransfers();
            }
            client.sendFileControl({
              t: "file_complete",
              transfer_id: id,
              saved_path: res.saved_path,
            });
          }
        } catch (error) {
          const message = error instanceof Error ? error.message : String(error);
          const item = viewerReceiveItems.get(id);
          if (item) {
            item.status = "error";
            item.error = message;
            renderViewerTransfers();
          }
          client.sendFileControl({ t: "file_error", transfer_id: id, message });
        }
      });
    },
    onStats: (stats) => {
      const sentFps = Math.max(0, stats.fps);
      const captureFps = Math.max(0, stats.capture_fps ?? 0);
      const maxGapMs = Math.max(0, Math.round(stats.max_frame_gap_ms ?? 0));
      const baseFps =
        captureFps > 0 && Math.abs(captureFps - sentFps) > 1.5
          ? `${Math.round(sentFps)} / ${Math.round(captureFps)} fps`
          : `${Math.round(sentFps)} fps`;
      dom.hudFps.textContent = maxGapMs >= 60 ? `${baseFps} · ${maxGapMs}ms` : baseFps;
      dom.hudFps.title =
        `编码发送 ${Math.round(sentFps)} fps / 真实采集 ${Math.round(captureFps)} fps` +
        (maxGapMs > 0 ? ` / 最大帧间隔 ${maxGapMs} ms` : "") +
        "（静止超时占位帧不计入采集）";

      const targetMbps = remote.format === "h264" ? remote.bitrateKbps / 1000 : 0;
      dom.hudKbps.textContent =
        targetMbps > 0
          ? `${(stats.kbps / 1000).toFixed(1)} / ${targetMbps.toFixed(0)} Mbps`
          : stats.kbps >= 1000
            ? `${(stats.kbps / 1000).toFixed(1)} Mbps`
            : `${Math.round(stats.kbps)} kbps`;
      dom.hudKbps.title = "实际码率 / 目标码率（实际码率随画面内容变化）";
    },
    onLatency: (ms) => {
      dom.hudLatency.textContent = `${ms} ms`;
    },
    onCursorState: (visible) => {
      if (stream !== client) return;
      handleRemoteCursorState(visible);
    },
    onClosed: (reason) => {
      if (stream !== client) return;
      stream = null;
      leaveViewer();
      toast(reason);
    },
  });
  stream = client;

  try {
    const nativeAndroidName = getAndroidBridge()?.getDeviceName?.()?.trim();
    const clientLabel = isAndroidMode
      ? `NearDesk Android · ${nativeAndroidName || appInfo?.hostname || "Android"}`
      : `NearDesk Viewer · ${appInfo?.hostname ?? ""}`;
    await client.connect(`ws://${address}:${port}`, normalizedToken, clientLabel);
    toast(`已连接到 ${name}`);
  } catch (error) {
    const isCurrent = stream === client;
    if (isCurrent) {
      stream = null;
    }
    client.disconnect("连接失败");
    if (!isCurrent) {
      return;
    }
    // 协议层已明确拒绝（如密码错误、正被占用、尝试次数过多）说明已连通真实被控端，
    // 绝不继续尝试其它备用/虚拟网卡 IP，避免把「密码错误」掩盖成不可达网卡的「连接超时」。
    if (error instanceof StreamRejectError) {
      leaveViewer();
      if (error.reason === "bad_token" && sourcePeer) {
        sourcePeer.requires_token = true;
        renderPeers();
        const key = peerCardKey(sourcePeer);
        const card = Array.from(dom.peerList.querySelectorAll<HTMLElement>(".peer")).find(
          (node) => node.dataset.peerKey === key,
        );
        if (card) {
          showTokenPrompt(card, sourcePeer);
        }
        if (normalizedToken) {
          toast(error.message, "error");
        }
        return;
      }
      if (error.reason === "bad_token" && !sourcePeer) {
        dom.inputToken.focus();
        dom.inputToken.select();
        if (normalizedToken) {
          toast(error.message, "error");
        }
        return;
      }
      toast(error.message, "error");
      return;
    }
    if (fallbackAddresses.length > 0) {
      await connectTo(fallbackAddresses, port, normalizedToken, name, sourcePeer);
      return;
    }
    leaveViewer();
    toast(error instanceof Error ? error.message : String(error), "error");
  }
}

function disconnect(): void {
  const current = stream;
  stream = null;
  current?.disconnect();
  leaveViewer();
}

function flushRenderFrame(): void {
  renderRafId = null;
  const frame = pendingRenderFrame;
  pendingRenderFrame = null;
  if (!frame) return;
  if (!isViewerActive()) {
    frame.source.close();
    return;
  }
  drawFrame(frame.source, frame.width, frame.height);
}

function queueDrawFrame(source: ImageBitmap | VideoFrame, width: number, height: number): void {
  if (pendingRenderFrame) {
    pendingRenderFrame.source.close();
  }
  pendingRenderFrame = { source, width, height };
  if (renderRafId === null) {
    renderRafId = window.requestAnimationFrame(flushRenderFrame);
  }
}

function isViewerTransitionAnimating(): boolean {
  return (
    dom.viewer.classList.contains("anim-in-forward") ||
    dom.viewer.classList.contains("anim-in-back") ||
    dom.viewer.classList.contains("anim-out-forward") ||
    dom.viewer.classList.contains("anim-out-back")
  );
}

function readCanvasCssSize(entries?: ResizeObserverEntry[]): { width: number; height: number } {
  if (entries && entries.length > 0) {
    const rect = entries[0].contentRect;
    return { width: rect.width, height: rect.height };
  }
  const zoom = touchInput?.getZoom() ?? 1;
  // 入场/退场过渡动画会临时施加 scale(0.992) 变换，期间 getBoundingClientRect() 会偏小，
  // 必须回退到不受 CSS transform 影响的 clientWidth/clientHeight。
  if (zoom <= 1.001 && !isViewerTransitionAnimating()) {
    const rect = dom.canvas.getBoundingClientRect();
    if (rect.width > 0 && rect.height > 0) {
      return { width: rect.width, height: rect.height };
    }
  }
  return { width: dom.canvas.clientWidth, height: dom.canvas.clientHeight };
}

function syncCanvasBackingAndLayout(
  srcW: number,
  srcH: number,
): { backingW: number; backingH: number; layoutChanged: boolean } | null {
  if (srcW <= 0 || srcH <= 0) return null;
  const canvas = dom.canvas;
  if (canvasRectW <= 0 || canvasRectH <= 0) {
    const size = readCanvasCssSize();
    canvasRectW = size.width;
    canvasRectH = size.height;
  } else if (!isViewerTransitionAnimating()) {
    const clientW = canvas.clientWidth;
    const clientH = canvas.clientHeight;
    if (
      clientW > 0 &&
      clientH > 0 &&
      (Math.abs(canvasRectW - clientW) > 1.5 || Math.abs(canvasRectH - clientH) > 1.5)
    ) {
      const size = readCanvasCssSize();
      canvasRectW = size.width;
      canvasRectH = size.height;
    }
  }
  if (canvasRectW <= 0 || canvasRectH <= 0) return null;

  const dpr = Math.max(1, window.devicePixelRatio || 1);
  const backingW = Math.max(1, Math.round(canvasRectW * dpr));
  const backingH = Math.max(1, Math.round(canvasRectH * dpr));

  const layoutChanged =
    canvasLayout.dirty ||
    canvasLayout.srcW !== srcW ||
    canvasLayout.srcH !== srcH ||
    canvasLayout.backingW !== backingW ||
    canvasLayout.backingH !== backingH ||
    canvas.width !== backingW ||
    canvas.height !== backingH;

  if (canvas.width !== backingW || canvas.height !== backingH) {
    canvas.width = backingW;
    canvas.height = backingH;
  }

  if (layoutChanged) {
    const scale = Math.min(backingW / srcW, backingH / srcH);
    const dw = Math.max(1, Math.round(srcW * scale));
    const dh = Math.max(1, Math.round(srcH * scale));
    const dx = Math.floor((backingW - dw) / 2);
    const dy = Math.floor((backingH - dh) / 2);

    canvasLayout.srcW = srcW;
    canvasLayout.srcH = srcH;
    canvasLayout.backingW = backingW;
    canvasLayout.backingH = backingH;
    canvasLayout.dpr = dpr;
    canvasLayout.dx = dx;
    canvasLayout.dy = dy;
    canvasLayout.dw = dw;
    canvasLayout.dh = dh;
    canvasLayout.cssLeft = dx / dpr;
    canvasLayout.cssTop = dy / dpr;
    canvasLayout.cssWidth = dw / dpr;
    canvasLayout.cssHeight = dh / dpr;
    canvasLayout.dirty = false;
    touchInput?.syncCursorVisual();
  }

  return { backingW, backingH, layoutChanged };
}

function redrawLastFrameIfReady(): void {
  if (!isViewerActive() || canvasLayout.srcW <= 0 || canvasLayout.srcH <= 0) {
    return;
  }
  if (webglRenderer?.hasCachedFrame()) {
    const synced = syncCanvasBackingAndLayout(canvasLayout.srcW, canvasLayout.srcH);
    if (!synced) return;
    webglRenderer.redrawLast(
      synced.backingW,
      synced.backingH,
      canvasLayout.dx,
      canvasLayout.dy,
      canvasLayout.dw,
      canvasLayout.dh,
    );
    return;
  }

  if (
    canvasCtx &&
    canvasLayout.dw > 0 &&
    canvasLayout.dh > 0 &&
    dom.canvas.width > 0 &&
    dom.canvas.height > 0
  ) {
    const prevDx = canvasLayout.dx;
    const prevDy = canvasLayout.dy;
    const prevDw = canvasLayout.dw;
    const prevDh = canvasLayout.dh;
    const snapshotCanvas = document.createElement("canvas");
    snapshotCanvas.width = prevDw;
    snapshotCanvas.height = prevDh;
    const snapCtx = snapshotCanvas.getContext("2d", { alpha: false });
    if (snapCtx) {
      snapCtx.drawImage(dom.canvas, prevDx, prevDy, prevDw, prevDh, 0, 0, prevDw, prevDh);
      const synced = syncCanvasBackingAndLayout(canvasLayout.srcW, canvasLayout.srcH);
      if (!synced) return;
      canvasCtx.fillStyle = "#000";
      canvasCtx.fillRect(0, 0, synced.backingW, synced.backingH);
      canvasCtx.imageSmoothingEnabled = true;
      canvasCtx.imageSmoothingQuality = "high";
      canvasCtx.drawImage(
        snapshotCanvas,
        0,
        0,
        prevDw,
        prevDh,
        canvasLayout.dx,
        canvasLayout.dy,
        canvasLayout.dw,
        canvasLayout.dh,
      );
    }
  }
}

function drawFrame(source: ImageBitmap | VideoFrame, width: number, height: number): void {
  try {
    const synced = syncCanvasBackingAndLayout(width, height);
    if (!synced) return;
    const { backingW, backingH, layoutChanged } = synced;
    const canvas = dom.canvas;

    if (!webglInitAttempted) {
      webglInitAttempted = true;
      webglRenderer = WebGlVideoRenderer.tryCreate(canvas);
    }

    if (webglRenderer) {
      if (
        !webglRenderer.render(
          source,
          width,
          height,
          backingW,
          backingH,
          canvasLayout.dx,
          canvasLayout.dy,
          canvasLayout.dw,
          canvasLayout.dh,
        ) &&
        !drawErrorReported
      ) {
        drawErrorReported = true;
        console.warn("WebGL2 绘制远程画面失败，已跳过该帧");
      }
      return;
    }

    canvasCtx ??= canvas.getContext("2d", { alpha: false, desynchronized: true });
    if (canvasCtx) {
      if (layoutChanged) {
        canvasCtx.fillStyle = "#000";
        canvasCtx.fillRect(0, 0, backingW, backingH);
      }
      const exactOneToOne = canvasLayout.dw === width && canvasLayout.dh === height;
      canvasCtx.imageSmoothingEnabled = !exactOneToOne;
      if (!exactOneToOne) {
        canvasCtx.imageSmoothingQuality = "high";
      }
      try {
        canvasCtx.drawImage(source, canvasLayout.dx, canvasLayout.dy, canvasLayout.dw, canvasLayout.dh);
      } catch (error) {
        // 帧可能在绘制前被释放（例如解码器重置），此时只丢弃这一帧，避免 rAF 抛异常中断渲染。
        if (!drawErrorReported) {
          drawErrorReported = true;
          console.warn("绘制远程画面失败，已跳过该帧", error);
        }
      }
    }
  } finally {
    source.close();
  }
}

/** 画面按等比居中的物理像素区域绘制在 canvas 内，这里把鼠标坐标还原成相对画面的比例。 */
function toRatio(event: MouseEvent): { x: number; y: number } | null {
  const videoRect = resolveRenderedVideoRect(dom.canvas, canvasLayout);
  if (!videoRect || videoRect.width <= 0 || videoRect.height <= 0) return null;
  return {
    x: Math.min(1, Math.max(0, (event.clientX - videoRect.left) / videoRect.width)),
    y: Math.min(1, Math.max(0, (event.clientY - videoRect.top) / videoRect.height)),
  };
}

/* ---------------------------------------------------------------- 输入 */

let pendingMove: { x: number; y: number } | null = null;
let moveScheduled = false;
let gameMouseEnabled = false;
let relativeMouseActive = false;
let nativeRelativeMouse = false;
let remoteCursorVisible: boolean | null = null;
let pendingAutoLockOnClick = false;
let pendingRelX = 0;
let pendingRelY = 0;
let relMoveScheduled = false;
let activeButtons = 0;
let wheelAccX = 0;
let wheelAccY = 0;
interface HeldRemoteKey {
  code: string;
  key: string;
  withMeta: boolean;
  synthesized?: boolean;
}
const remoteKeysDown = new Map<string, HeldRemoteKey>();
let leftDragStartX = 0;
let leftDragStartY = 0;
let leftDragMoved = false;
let leftMouseDownAt = 0;
let lastMouseSelectionEndAt = 0;
let synthesizedMetaReleaseTimer: number | null = null;
let lastSyntheticCopyGuardSent: boolean | null = null;

function syncSyntheticCopyGuard(): void {
  if (!isTauri || isAndroidMode) return;
  const shouldGuard = Boolean(
    isMacHostApp() &&
      stream &&
      isViewerActive() &&
      !isTextPopoverOpen() &&
      document.hasFocus() &&
      !document.hidden,
  );
  if (lastSyntheticCopyGuardSent === shouldGuard) return;
  lastSyntheticCopyGuardSent = shouldGuard;
  void setSyntheticCopyGuard(shouldGuard).catch(() => undefined);
}

function clearSynthesizedMetaReleaseTimer(): void {
  if (synthesizedMetaReleaseTimer !== null) {
    window.clearTimeout(synthesizedMetaReleaseTimer);
    synthesizedMetaReleaseTimer = null;
  }
}

function scheduleSynthesizedMetaRelease(): void {
  clearSynthesizedMetaReleaseTimer();
  synthesizedMetaReleaseTimer = window.setTimeout(() => {
    synthesizedMetaReleaseTimer = null;
    if (!stream) return;
    const hasSynthMeta =
      Boolean(remoteKeysDown.get("MetaLeft")?.synthesized) ||
      Boolean(remoteKeysDown.get("MetaRight")?.synthesized);
    if (hasSynthMeta) {
      releaseMetaHeldKeys();
      releaseSynthesizedModifiers();
    }
  }, 90);
}

function isModifierCode(code: string): boolean {
  return (
    code === "MetaLeft" ||
    code === "MetaRight" ||
    code === "ControlLeft" ||
    code === "ControlRight" ||
    code === "AltLeft" ||
    code === "AltRight" ||
    code === "ShiftLeft" ||
    code === "ShiftRight"
  );
}

function releaseMetaHeldKeys(): void {
  if (!stream) return;
  for (const [id, held] of Array.from(remoteKeysDown.entries())) {
    if (!isModifierCode(held.code) && held.withMeta) {
      remoteKeysDown.delete(id);
      stream.sendInput({ kind: "key", code: held.code, key: held.key, down: false });
    }
  }
}

function releaseSynthesizedModifiers(event?: {
  metaKey: boolean;
  ctrlKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
}): void {
  if (!stream) return;
  clearSynthesizedMetaReleaseTimer();
  const stillHeld = (code: string): boolean => {
    if (!event) return false;
    if (code === "MetaLeft" || code === "MetaRight") return event.metaKey;
    if (code === "ControlLeft" || code === "ControlRight") return event.ctrlKey;
    if (code === "AltLeft" || code === "AltRight") return event.altKey;
    if (code === "ShiftLeft" || code === "ShiftRight") return event.shiftKey;
    return false;
  };
  // 释放合成 Meta（如 Ctrl）前务必先释放所有 withMeta 的普通键，
  // 否则 macOS WKWebView 吞掉字母 keyup 后若先抬起 Ctrl，Windows 端残留按下的字母会直接触发连发输入（如误输 c）。
  const releasingSynthMeta =
    (Boolean(remoteKeysDown.get("MetaLeft")?.synthesized) && !stillHeld("MetaLeft")) ||
    (Boolean(remoteKeysDown.get("MetaRight")?.synthesized) && !stillHeld("MetaRight"));
  if (releasingSynthMeta) {
    releaseMetaHeldKeys();
  }
  for (const [id, held] of Array.from(remoteKeysDown.entries())) {
    if (held.synthesized && isModifierCode(held.code) && !stillHeld(held.code)) {
      remoteKeysDown.delete(id);
      stream.sendInput({ kind: "key", code: held.code, key: held.key, down: false });
    }
  }
}

function syncRemoteModifiersBeforeKeyDown(event: KeyboardEvent): void {
  if (!stream) return;
  const syncPair = (
    pressed: boolean,
    leftCode: string,
    rightCode: string,
    keyName: string,
    isMetaPair = false,
  ): void => {
    const hasLeft = remoteKeysDown.has(leftCode);
    const hasRight = remoteKeysDown.has(rightCode);
    if (pressed && !hasLeft && !hasRight) {
      remoteKeysDown.set(leftCode, {
        code: leftCode,
        key: keyName,
        withMeta: false,
        synthesized: true,
      });
      stream?.sendInput({ kind: "key", code: leftCode, key: keyName, down: true });
    } else if (!pressed) {
      if (isMetaPair && (hasLeft || hasRight)) {
        releaseMetaHeldKeys();
      }
      if (hasLeft) {
        remoteKeysDown.delete(leftCode);
        stream?.sendInput({ kind: "key", code: leftCode, key: keyName, down: false });
      }
      if (hasRight) {
        remoteKeysDown.delete(rightCode);
        stream?.sendInput({ kind: "key", code: rightCode, key: keyName, down: false });
      }
    }
  };
  syncPair(event.metaKey, "MetaLeft", "MetaRight", "Meta", true);
  syncPair(event.ctrlKey, "ControlLeft", "ControlRight", "Control");
  syncPair(event.altKey, "AltLeft", "AltRight", "Alt");
  syncPair(event.shiftKey, "ShiftLeft", "ShiftRight", "Shift");
}
let inputTextComposing = false;
let lastInputTextCompositionEndAt = 0;

function isMacHostApp(): boolean {
  return (appInfo?.os ?? "") === "macos" || /mac/i.test(navigator.userAgent);
}

function syncGameMouseHud(): void {
  dom.btnRelMouse.classList.toggle("active", gameMouseEnabled);
  dom.hudRelMouse.classList.toggle("hidden", !gameMouseEnabled);
  if (!gameMouseEnabled) return;
  if (relativeMouseActive) {
    dom.hudRelMouse.textContent = isMacHostApp()
      ? "游戏鼠标 · ⌘/Ctrl+Option+G 退出"
      : "游戏鼠标 · Esc / Ctrl+Alt+G 退出";
  } else if (pendingAutoLockOnClick) {
    dom.hudRelMouse.textContent = "游戏鼠标 · 点击画面恢复视角";
  } else {
    dom.hudRelMouse.textContent = "游戏鼠标 · 菜单指针（自动）";
  }
}

function setRelativeMouseUi(active: boolean): void {
  relativeMouseActive = active;
  if (active) {
    pendingAutoLockOnClick = false;
    dom.textPopover.classList.add("hidden");
    dom.btnTextToggle.classList.remove("active");
    dom.filePopover.classList.add("hidden");
    dom.btnFileToggle.classList.remove("active");
    playerDockHovered = false;
    collapsePlayerBarNow();
    dom.canvas.focus();
  } else {
    pendingRelX = 0;
    pendingRelY = 0;
    relMoveScheduled = false;
  }
  syncGameMouseHud();
}

function flushRelativeMove(): void {
  relMoveScheduled = false;
  if (!stream || !relativeMouseActive) {
    pendingRelX = 0;
    pendingRelY = 0;
    return;
  }
  const dx = Math.trunc(pendingRelX);
  const dy = Math.trunc(pendingRelY);
  if (dx !== 0 || dy !== 0) {
    pendingRelX -= dx;
    pendingRelY -= dy;
    stream.sendInput({ kind: "mouse_move_rel", dx, dy });
  }
}

function enqueueRelativeMove(dx: number, dy: number): void {
  if (!stream || !relativeMouseActive) return;
  if (!Number.isFinite(dx) || !Number.isFinite(dy)) return;
  if (dx === 0 && dy === 0) return;
  pendingRelX += dx;
  pendingRelY += dy;
  if (!relMoveScheduled) {
    relMoveScheduled = true;
    window.requestAnimationFrame(flushRelativeMove);
  }
}

async function lockRelativePointer(silent: boolean): Promise<void> {
  if (!stream || !isViewerActive()) return;
  if (relativeMouseActive) return;
  const rect = dom.canvas.getBoundingClientRect();
  const anchorX = rect.left + rect.width * 0.5;
  const anchorY = rect.top + rect.height * 0.5;
  try {
    const handledNatively = await setRelativeMouseMode(true, anchorX, anchorY);
    if (handledNatively) {
      nativeRelativeMouse = true;
      setRelativeMouseUi(true);
      if (!silent) {
        toast("已开启 3D 游戏鼠标（打开设置/背包自动显示指针，⌘/Ctrl+Option+G 退出）");
      }
      return;
    }
  } catch (err) {
    if (!silent) {
      gameMouseEnabled = false;
      syncGameMouseHud();
      toast(err instanceof Error ? err.message : String(err), "error");
    }
    return;
  }

  nativeRelativeMouse = false;
  try {
    const req = dom.canvas.requestPointerLock as (options?: {
      unadjustedMovement?: boolean;
    }) => Promise<void> | void;
    try {
      const maybePromise = req.call(dom.canvas, { unadjustedMovement: true });
      if (maybePromise && typeof maybePromise.then === "function") {
        await maybePromise;
      }
    } catch {
      const maybePromise = req.call(dom.canvas);
      if (maybePromise && typeof maybePromise.then === "function") {
        await maybePromise;
      }
    }
  } catch {
    if (silent && gameMouseEnabled) {
      // WebView2 / 浏览器自动重新锁定需要用户手势，下一次点击画面即立刻恢复。
      pendingAutoLockOnClick = true;
      syncGameMouseHud();
    } else if (!silent) {
      gameMouseEnabled = false;
      syncGameMouseHud();
      toast("当前环境无法锁定鼠标指针", "error");
    }
  }
}

function unlockRelativePointer(): void {
  if (nativeRelativeMouse || isMacHostApp()) {
    nativeRelativeMouse = false;
    void setRelativeMouseMode(false).catch(() => undefined);
  }
  if (document.pointerLockElement) {
    try {
      document.exitPointerLock();
    } catch {
      /* 忽略指针锁定退出异常 */
    }
  }
  setRelativeMouseUi(false);
}

function handleRemoteCursorState(visible: boolean): void {
  const prev = remoteCursorVisible;
  remoteCursorVisible = visible;
  if (!gameMouseEnabled || !stream || !isViewerActive()) return;
  if (visible) {
    pendingAutoLockOnClick = false;
    // 游戏从隐藏光标切回显示光标（如打开设置/背包/地图）：自动解除锁定让本地指针出现。
    if (prev === false && relativeMouseActive) {
      unlockRelativePointer();
    } else {
      syncGameMouseHud();
    }
  } else if (!relativeMouseActive) {
    // 游戏重新隐藏光标（关闭设置/背包回到 3D 视角）：自动重新锁定鼠标。
    void lockRelativePointer(true);
  }
}

function exitRelativeMouse(silent = false): void {
  const wasEnabled =
    gameMouseEnabled || relativeMouseActive || document.pointerLockElement === dom.canvas;
  gameMouseEnabled = false;
  pendingAutoLockOnClick = false;
  unlockRelativePointer();
  if (wasEnabled && !silent) {
    toast("已退出 3D 游戏鼠标");
  }
}

function toggleRelativeMouse(): void {
  if (gameMouseEnabled || relativeMouseActive) {
    exitRelativeMouse(false);
  } else {
    gameMouseEnabled = true;
    pendingAutoLockOnClick = false;
    syncGameMouseHud();
    void lockRelativePointer(false);
  }
}

function isTextPopoverOpen(): boolean {
  return !dom.textPopover.classList.contains("hidden");
}

function closeTextPopover(focusCanvas = true): void {
  dom.textPopover.classList.add("hidden");
  dom.btnTextToggle.classList.remove("active");
  if (isAndroidMode) {
    dom.inputText.blur();
    blurOnTouch(dom.btnTextToggle);
  } else {
    schedulePlayerBarCollapse();
    if (focusCanvas && stream && isViewerActive()) {
      dom.canvas.focus();
    }
  }
  syncSyntheticCopyGuard();
}

function isEditableOrLocalUiNode(node: EventTarget | null): boolean {
  if (!(node instanceof HTMLElement)) return false;
  if (["INPUT", "TEXTAREA", "SELECT"].includes(node.tagName) || node.isContentEditable) {
    return true;
  }
  return Boolean(node.closest("#textPopover, #filePopover, .modal, [role='dialog']"));
}

function isLocalKeyboardTarget(event: KeyboardEvent): boolean {
  if (isTextPopoverOpen()) return true;
  return (
    isEditableOrLocalUiNode(event.target) ||
    isEditableOrLocalUiNode(document.activeElement)
  );
}

function flushMove(): void {
  moveScheduled = false;
  if (pendingMove && stream) {
    stream.sendInput({ kind: "mouse_move", x_ratio: pendingMove.x, y_ratio: pendingMove.y });
  }
  pendingMove = null;
}

function sendExactPosition(event: MouseEvent): void {
  if (!stream) return;
  const pos = toRatio(event);
  if (!pos) return;
  pendingMove = null;
  stream.sendInput({ kind: "mouse_move", x_ratio: pos.x, y_ratio: pos.y });
}

function bindInputHandlers(): void {
  const canvas = dom.canvas;

  const enqueueMouseMove = (event: MouseEvent): void => {
    if (!stream) return;
    const pos = toRatio(event);
    if (!pos) return;
    pendingMove = pos;
    if (!moveScheduled) {
      moveScheduled = true;
      window.requestAnimationFrame(flushMove);
    }
  };

  canvas.addEventListener("mousemove", (event) => {
    if (relativeMouseActive) {
      if (!nativeRelativeMouse && document.pointerLockElement === canvas) {
        enqueueRelativeMove(event.movementX, event.movementY);
      }
      return;
    }
    if (activeButtons !== 0) return;
    enqueueMouseMove(event);
  });

  // 按住鼠标拖拽时监听 window 级 mousemove，避免拖拽靠近画面边缘或标题栏时指针短暂出界导致拖动中断。
  window.addEventListener("mousemove", (event) => {
    if (relativeMouseActive) {
      if (!nativeRelativeMouse && document.pointerLockElement === canvas && event.target !== canvas) {
        enqueueRelativeMove(event.movementX, event.movementY);
      }
      return;
    }
    if (activeButtons === 0) return;
    if ((activeButtons & 1) !== 0 && !leftDragMoved) {
      if (Math.hypot(event.clientX - leftDragStartX, event.clientY - leftDragStartY) >= 4) {
        leftDragMoved = true;
      }
    }
    enqueueMouseMove(event);
  });

  document.addEventListener("pointerlockchange", () => {
    if (nativeRelativeMouse) return;
    const locked = document.pointerLockElement === canvas;
    if (locked && stream && isViewerActive()) {
      const firstEnable = !gameMouseEnabled;
      gameMouseEnabled = true;
      setRelativeMouseUi(true);
      if (firstEnable) {
        toast("已开启 3D 游戏鼠标（打开设置/背包自动显示指针，Esc / Ctrl+Alt+G 退出）");
      }
    } else if (!locked && relativeMouseActive) {
      // 若是被控端光标显示触发的自动暂停（remoteCursorVisible === true），保留 gameMouseEnabled 等待回游戏自动恢复；
      // 若是用户手动按 Esc 退出，则彻底退出游戏鼠标模式。
      if (remoteCursorVisible !== true) {
        gameMouseEnabled = false;
        pendingAutoLockOnClick = false;
        setRelativeMouseUi(false);
        toast("已退出 3D 游戏鼠标");
      } else {
        setRelativeMouseUi(false);
      }
    }
  });

  document.addEventListener("pointerlockerror", () => {
    if (!nativeRelativeMouse) {
      if (gameMouseEnabled && remoteCursorVisible === false) {
        pendingAutoLockOnClick = true;
        setRelativeMouseUi(false);
      } else {
        gameMouseEnabled = false;
        setRelativeMouseUi(false);
        toast("鼠标指针锁定失败，请先点击画面后再试", "error");
      }
    }
  });

  canvas.addEventListener("mousedown", (event) => {
    if (!stream) return;
    if (!dom.audioPopover.classList.contains("hidden")) {
      closeAllViewerPopovers(false);
    }
    if (!hasOpenViewerPopover()) {
      playerDockHovered = false;
      collapsePlayerBarNow();
    }
    audioPlayer?.resume();
    // 发送文字浮窗打开时允许点击远端画面定位光标，但不抢走输入框焦点，避免后续打字漏发到被控端。
    if (!isTextPopoverOpen()) {
      canvas.focus();
    }
    if (gameMouseEnabled && !relativeMouseActive && pendingAutoLockOnClick && remoteCursorVisible === false) {
      pendingAutoLockOnClick = false;
      void lockRelativePointer(true);
    }
    releaseSynthesizedModifiers(event);
    // 3D 游戏相对鼠标模式下不补发绝对坐标，避免开火/右键瞄准时视角瞬间跳变。
    if (!relativeMouseActive) {
      // 点击前先立即同步鼠标坐标，防止 rAF 节流导致点在上一帧位置。
      sendExactPosition(event);
    }
    if (event.button === 0) {
      leftDragStartX = event.clientX;
      leftDragStartY = event.clientY;
      leftDragMoved = false;
      leftMouseDownAt = performance.now();
    }
    activeButtons |= 1 << event.button;
    const button = event.button === 0 ? "left" : event.button === 1 ? "middle" : "right";
    stream.sendInput({ kind: "mouse_button", button, down: true });
    event.preventDefault();
  });

  // 绑在 window 上，避免按住左键拖拽移出画布后松开导致远程按键卡死。
  window.addEventListener("mouseup", (event) => {
    if (!stream) return;
    if ((activeButtons & (1 << event.button)) === 0) return;
    activeButtons &= ~(1 << event.button);
    if (event.button === 0) {
      const heldLongPress = leftMouseDownAt > 0 && performance.now() - leftMouseDownAt >= 180;
      if (leftDragMoved || event.detail >= 2 || heldLongPress) {
        lastMouseSelectionEndAt = performance.now();
      }
      leftDragMoved = false;
      leftMouseDownAt = 0;
    }
    if (!relativeMouseActive) {
      sendExactPosition(event);
    }
    const button = event.button === 0 ? "left" : event.button === 1 ? "middle" : "right";
    stream.sendInput({ kind: "mouse_button", button, down: false });
  });

  canvas.addEventListener("contextmenu", (event) => event.preventDefault());

  canvas.addEventListener(
    "wheel",
    (event) => {
      if (!stream) return;
      event.preventDefault();
      releaseSynthesizedModifiers(event);
      // 兼容像素 / 行 / 页三种滚动单位，并用小数累加器保留触控板微幅滑动。
      const unitScale = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? 400 : 1;
      wheelAccY += (-event.deltaY * unitScale) / 40;
      wheelAccX += (-event.deltaX * unitScale) / 40;
      const deltaY = Math.trunc(wheelAccY);
      const deltaX = Math.trunc(wheelAccX);
      if (deltaX !== 0 || deltaY !== 0) {
        wheelAccY -= deltaY;
        wheelAccX -= deltaX;
        stream.sendInput({ kind: "mouse_wheel", delta_x: deltaX, delta_y: deltaY });
      }
    },
    { passive: false },
  );

  window.addEventListener(
    "keydown",
    (event) => {
      if (!stream || !isViewerActive()) {
        if (
          event.key === "Escape" &&
          !event.isComposing &&
          event.keyCode !== 229 &&
          activeWorkspaceView !== "welcome" &&
          activeWorkspaceView !== "viewer"
        ) {
          event.preventDefault();
          switchWorkspaceView(baseWorkspaceView(), true);
        }
        return;
      }
      // 过滤输入法组合态按键，避免中文输入法敲拼音时漏发原始字母。
      if (event.isComposing || event.key === "Process" || event.keyCode === 229) return;
      if (isLocalKeyboardTarget(event)) {
        if (
          isTextPopoverOpen() &&
          event.key === "Escape" &&
          event.target !== dom.inputText
        ) {
          event.preventDefault();
          closeTextPopover(true);
        }
        return;
      }

      if (
        (event.metaKey || event.ctrlKey) &&
        event.altKey &&
        (event.code === "KeyF" || event.key.toLowerCase() === "f")
      ) {
        event.preventDefault();
        void toggleFullscreen();
        return;
      }
      if (
        (event.metaKey || event.ctrlKey) &&
        event.altKey &&
        (event.code === "KeyG" || event.key.toLowerCase() === "g")
      ) {
        event.preventDefault();
        toggleRelativeMouse();
        return;
      }
      if (event.key === "F5" || event.key === "F12") return;

      const keyId = event.code || event.key;
      // 兜底拦截（原生 macOS 守卫已在 AppKit 层按 source_pid 拦截，此处再加一层前端防护）：
      // 拦截左键按住拖动/长按期间或松开后 1.5s 内无物理 Meta keydown 的合成 Cmd+C。
      const mouseDraggingOrRecentlySelected =
        (activeButtons & 1) !== 0 || performance.now() - lastMouseSelectionEndAt < 1500;
      if (
        !isAndroidMode &&
        event.code === "KeyC" &&
        event.metaKey &&
        !event.ctrlKey &&
        !event.altKey &&
        !event.shiftKey &&
        !remoteKeysDown.has("MetaLeft") &&
        !remoteKeysDown.has("MetaRight") &&
        mouseDraggingOrRecentlySelected
      ) {
        event.preventDefault();
        return;
      }
      // 若组合键（如 Cmd+C）已随 Cmd 松开而被清理，丢弃后续孤立的 repeat 键入，避免误向远端输入法发残留字母。
      if (event.repeat && !remoteKeysDown.has(keyId)) {
        event.preventDefault();
        return;
      }
      if (!isModifierCode(event.code)) {
        // 防止 Cmd+Tab 切回窗口等场景下修饰键已在聚焦前按下、远端未收到修饰键按下导致误发裸字母。
        syncRemoteModifiersBeforeKeyDown(event);
      }
      remoteKeysDown.set(keyId, {
        code: event.code,
        key: event.key,
        withMeta: event.metaKey,
      });
      stream.sendInput({ kind: "key", code: event.code, key: event.key, down: true });
      if (
        !isModifierCode(event.code) &&
        event.metaKey &&
        (remoteKeysDown.get("MetaLeft")?.synthesized ||
          remoteKeysDown.get("MetaRight")?.synthesized)
      ) {
        // 合成 Meta 组合键（如剪贴板工具 Cmd+V）无物理 Meta keyup 且 WKWebView 会吞字母 keyup，
        // 定时先放字母再放 Meta 兜底，避免远端按键残留。
        scheduleSynthesizedMetaRelease();
      }
      event.preventDefault();
    },
    { capture: true },
  );

  window.addEventListener(
    "keyup",
    (event) => {
      if (!stream || !isViewerActive()) return;
      const keyId = event.code || event.key;
      // macOS WKWebView 在按住 Cmd（Meta）期间会吞掉字母键的 keyup（如 Cmd+C）；
      // 松开 Cmd 时必须先补发所有在 Meta 期间按下的普通键抬起，再释放 Cmd，避免远端卡键或漏入输入法。
      if (event.code === "MetaLeft" || event.code === "MetaRight") {
        releaseMetaHeldKeys();
      }
      if (remoteKeysDown.has(keyId)) {
        remoteKeysDown.delete(keyId);
        stream.sendInput({ kind: "key", code: event.code, key: event.key, down: false });
        // 若此前因合成组合键补发了修饰键（无物理修饰键 keyup），普通键抬起后立即清理，防止远端 Ctrl/Alt 卡住。
        if (!isModifierCode(event.code)) {
          releaseSynthesizedModifiers();
        }
        return;
      }
      // 兼容聚焦前按住右侧修饰键、syncRemoteModifiersBeforeKeyDown 补发左侧修饰键后的对称释放。
      const fallbackPairs: Array<[string, string, boolean]> = [
        ["MetaRight", "MetaLeft", event.metaKey],
        ["MetaLeft", "MetaRight", event.metaKey],
        ["ControlRight", "ControlLeft", event.ctrlKey],
        ["ControlLeft", "ControlRight", event.ctrlKey],
        ["AltRight", "AltLeft", event.altKey],
        ["AltLeft", "AltRight", event.altKey],
        ["ShiftRight", "ShiftLeft", event.shiftKey],
        ["ShiftLeft", "ShiftRight", event.shiftKey],
      ];
      for (const [releasedCode, peerCode, stillPressed] of fallbackPairs) {
        if (event.code === releasedCode && !stillPressed) {
          const peer = remoteKeysDown.get(peerCode);
          if (peer) {
            remoteKeysDown.delete(peerCode);
            stream.sendInput({ kind: "key", code: peer.code, key: peer.key, down: false });
          }
          break;
        }
      }
    },
    { capture: true },
  );

  // 窗口失焦（如 Cmd+Tab / Alt+Tab 切走）时释放远端修饰键与鼠标按钮，防止卡键。
  window.addEventListener("blur", () => {
    clearSynthesizedMetaReleaseTimer();
    exitRelativeMouse(true);
    activeButtons = 0;
    leftDragMoved = false;
    leftMouseDownAt = 0;
    wheelAccX = 0;
    wheelAccY = 0;
    remoteKeysDown.clear();
    playerVolumeDragging = false;
    playerDockHovered = false;
    collapsePlayerBarNow();
    stream?.releaseModifiers();
    syncSyntheticCopyGuard();
  });

  document.addEventListener("visibilitychange", () => {
    if (document.hidden) {
      clearSynthesizedMetaReleaseTimer();
      exitRelativeMouse(true);
      activeButtons = 0;
      leftDragMoved = false;
      leftMouseDownAt = 0;
      remoteKeysDown.clear();
      stream?.releaseModifiers();
    }
    syncSyntheticCopyGuard();
  });

  dom.textPopover.addEventListener("mousedown", (event) => {
    const target = event.target as HTMLElement | null;
    if (target === dom.inputText || target?.closest("#btnSendText")) return;
    event.preventDefault();
    dom.inputText.focus();
  });

  dom.inputText.addEventListener("compositionstart", () => {
    inputTextComposing = true;
  });

  dom.inputText.addEventListener("compositionend", () => {
    inputTextComposing = false;
    lastInputTextCompositionEndAt = performance.now();
  });

  dom.inputText.addEventListener("keydown", (event) => {
    const recentlyComposed = performance.now() - lastInputTextCompositionEndAt < 80;
    if (
      event.isComposing ||
      inputTextComposing ||
      event.key === "Process" ||
      event.keyCode === 229 ||
      (event.key === "Enter" && recentlyComposed)
    ) {
      return;
    }
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      closeTextPopover(true);
      return;
    }
    if (event.key === "Backspace" && dom.inputText.value.length === 0 && stream) {
      event.preventDefault();
      event.stopPropagation();
      sendTapKey("Backspace", "Backspace");
      return;
    }
    if (event.key !== "Enter") return;
    event.preventDefault();
    event.stopPropagation();
    if (dom.inputText.value.length === 0 && stream) {
      sendTapKey("Enter", "Enter");
      return;
    }
    sendCurrentText();
  });
}

function sendCurrentText(): void {
  const value = dom.inputText.value;
  if (!value || !stream) return;
  stream.sendText(value);
  dom.inputText.value = "";
  if (isTextPopoverOpen()) {
    dom.inputText.focus();
  }
  toast("已发送文本");
}

function setWindowFullscreenUi(active: boolean): void {
  isWindowFullscreen = active;
  dom.app.classList.toggle("is-window-fullscreen", active);
  dom.btnWindowFullscreen.classList.toggle("active", active);
  dom.iconWinFsEnter.classList.toggle("hidden", active);
  dom.iconWinFsExit.classList.toggle("hidden", !active);
  const label = active ? "退出窗口全屏（恢复右侧显示）" : "窗口全屏";
  dom.btnWindowFullscreen.title = label;
  dom.btnWindowFullscreen.setAttribute("aria-label", active ? "退出窗口全屏" : "窗口全屏");
  const size = readCanvasCssSize();
  canvasRectW = size.width;
  canvasRectH = size.height;
  canvasLayout.dirty = true;
  redrawLastFrameIfReady();
}

async function toggleWindowFullscreen(): Promise<void> {
  if (isFullscreenActive) {
    await exitFullscreenIfNeeded();
    setWindowFullscreenUi(true);
    return;
  }
  setWindowFullscreenUi(!isWindowFullscreen);
}

function setFullscreenUi(active: boolean): void {
  isFullscreenActive = active;
  dom.app.classList.toggle("is-fullscreen", active);
  dom.btnFullscreen.classList.toggle("active", active);
  dom.iconFsEnter.classList.toggle("hidden", active);
  dom.iconFsExit.classList.toggle("hidden", !active);
  const label = active ? "退出全屏 (⌘/Ctrl+Alt+F)" : "全屏 (⌘/Ctrl+Alt+F)";
  dom.btnFullscreen.title = label;
  dom.btnFullscreen.setAttribute("aria-label", active ? "退出全屏" : "全屏");
  const size = readCanvasCssSize();
  canvasRectW = size.width;
  canvasRectH = size.height;
  canvasLayout.dirty = true;
  redrawLastFrameIfReady();
}

async function exitFullscreenIfNeeded(): Promise<void> {
  fullscreenTransitionInFlight = true;
  try {
    try {
      if (document.fullscreenElement) {
        await document.exitFullscreen();
      }
    } catch {
      /* 忽略 DOM 退出异常 */
    }
    if (isTauri) {
      try {
        const win = getCurrentWindow();
        if (await win.isFullscreen()) {
          await win.setFullscreen(false);
        }
      } catch {
        /* 忽略窗口全屏退出异常 */
      }
    }
    setFullscreenUi(false);
  } finally {
    fullscreenTransitionInFlight = false;
  }
}

async function toggleFullscreen(): Promise<void> {
  if (isTauri) {
    fullscreenTransitionInFlight = true;
    try {
      const win = getCurrentWindow();
      const next = !(await win.isFullscreen());
      if (next) {
        // 先隐藏边栏与标题栏并同步等比缩放画布，再触发系统全屏，
        // 避免系统先带边栏扩到全屏、再隐藏边栏横向二次扩张的跳变。
        setFullscreenUi(true);
      }
      try {
        await win.setFullscreen(next);
      } catch (err) {
        if (next) {
          setFullscreenUi(false);
        }
        throw err;
      }
      if (!next) {
        setFullscreenUi(false);
      }
      return;
    } catch {
      /* 回退到 DOM 全屏 */
    } finally {
      fullscreenTransitionInFlight = false;
    }
  }

  try {
    if (document.fullscreenElement) {
      await document.exitFullscreen();
      setFullscreenUi(false);
    } else {
      setFullscreenUi(true);
      try {
        await dom.viewer.requestFullscreen();
      } catch (err) {
        setFullscreenUi(false);
        throw err;
      }
    }
  } catch {
    toast("当前窗口不支持全屏切换", "error");
  }
}

/* ----------------------------------------------------------- 窗口控制栏 */

function showWindowControls(osName: string): void {
  if (!isTauri) return;
  if (osName === "android") {
    document.documentElement.classList.remove("platform-macos");
    dom.winControlsMac.classList.add("hidden");
    dom.winControlsWin.classList.add("hidden");
    return;
  }
  const isMac = osName === "macos";
  document.documentElement.classList.toggle("platform-macos", isMac);
  dom.winControlsMac.classList.toggle("hidden", !isMac);
  dom.winControlsWin.classList.toggle("hidden", isMac);
}

function bindWindowControls(): void {
  if (!isTauri) return;
  document.documentElement.classList.add("is-tauri");
  if (isAndroidMode) {
    showWindowControls("android");
    return;
  }
  const initialOs = /mac/i.test(navigator.userAgent) ? "macos" : "windows";
  showWindowControls(initialOs);

  const win = getCurrentWindow();
  const syncWindowChromeState = async (): Promise<void> => {
    try {
      const [maximized, fullscreen] = await Promise.all([
        win.isMaximized(),
        win.isFullscreen(),
      ]);
      document.documentElement.classList.toggle("is-maximized", maximized);
      if (!fullscreenTransitionInFlight && fullscreen !== isFullscreenActive) {
        setFullscreenUi(fullscreen);
      }
    } catch {
      /* 忽略状态查询异常 */
    }
  };
  void syncWindowChromeState();
  void win.onResized(() => void syncWindowChromeState());
  const minimize = (): void => {
    void win.minimize();
  };
  const toggleMaximize = (): void => {
    void win.toggleMaximize();
  };
  const close = (): void => {
    void win.close();
  };

  dom.btnMacMin.addEventListener("click", minimize);
  dom.btnMacMax.addEventListener("click", toggleMaximize);
  dom.btnMacClose.addEventListener("click", close);

  dom.btnWinMin.addEventListener("click", minimize);
  dom.btnWinMax.addEventListener("click", toggleMaximize);
  dom.btnWinClose.addEventListener("click", close);

  bindReliableWindowDrag(dom.titlebar, { allowMaximize: true });
}

/* ------------------------------------------------------------- 被控开关 */

async function toggleHost(enabled: boolean): Promise<void> {
  dom.toggleHost.disabled = true;
  try {
    if (enabled) {
      snapshot = await startHost(toHostConfig(settings));
      toast("被控服务已开启");
    } else {
      snapshot = await stopHost();
      toast("被控服务已关闭");
    }
  } catch (error) {
    dom.toggleHost.checked = !enabled;
    toast(error instanceof Error ? error.message : String(error), "error");
    snapshot = await hostStatus().catch(() => snapshot);
  } finally {
    dom.toggleHost.disabled = !isTauri;
    renderHost();
  }
}

async function disconnectCurrentHostClient(): Promise<void> {
  if (hostDisconnecting || !snapshot?.connected) return;
  hostDisconnecting = true;
  renderHost();
  try {
    snapshot = await disconnectHostClient();
    toast("已断开主控端连接");
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error), "error");
  } finally {
    hostDisconnecting = false;
    snapshot = await hostStatus().catch(() => snapshot);
    renderHost();
  }
}

/* ---------------------------------------------------------------- 设置与主题 */

const THEME_CACHE_KEY = "neardesk.theme";
const systemColorScheme = window.matchMedia("(prefers-color-scheme: dark)");

function resolveEffectiveTheme(pref: ThemePreference): "light" | "dark" {
  if (pref === "light" || pref === "dark") return pref;
  if (nativeSystemTheme) return nativeSystemTheme;
  return systemColorScheme.matches ? "dark" : "light";
}

function activeThemePreference(): ThemePreference {
  return previewThemePref ?? settings.theme;
}

function applyTheme(pref: ThemePreference, persistCache = true, emitBroadcast = true): void {
  const effective = resolveEffectiveTheme(pref);
  document.documentElement.dataset.theme = effective;
  if (persistCache) {
    try {
      localStorage.setItem(THEME_CACHE_KEY, pref);
    } catch {
      /* 忽略隐私模式等存储限制 */
    }
  }
  if (isAndroidMode) {
    getAndroidBridge()?.setTheme?.(effective === "light");
  } else if (isTauri) {
    void getCurrentWindow()
      .setTheme(pref === "system" ? null : pref)
      .catch(() => undefined);
    if (emitBroadcast) {
      void broadcastTheme(pref).catch(() => undefined);
    }
  }
}

function confirmHostRestart(reasons: string[]): Promise<boolean> {
  const dialog = dom.restartConfirmDialog;
  const changed = reasons.join("、");
  const connectedClient = snapshot?.connected ? snapshot.client ?? "当前主控端" : null;
  dom.restartConfirmDesc.textContent = connectedClient
    ? `修改的「${changed}」不支持热更新，需要重启运行中的被控服务才能生效，将会断开「${connectedClient}」的当前连接。是否继续保存并重启？`
    : `修改的「${changed}」不支持热更新，需要重启运行中的被控服务才能生效。是否继续保存并重启？`;

  return new Promise<boolean>((resolve) => {
    let settled = false;
    const finish = (accepted: boolean): void => {
      if (settled) return;
      settled = true;
      dom.btnRestartCancel.removeEventListener("click", onCancel);
      dom.btnRestartConfirm.removeEventListener("click", onConfirm);
      dialog.removeEventListener("cancel", onNativeCancel);
      dialog.removeEventListener("click", onBackdropClick);
      if (dialog.open) {
        dialog.close();
      }
      resolve(accepted);
    };
    const onCancel = (): void => finish(false);
    const onConfirm = (): void => finish(true);
    const onNativeCancel = (event: Event): void => {
      event.preventDefault();
      finish(false);
    };
    const onBackdropClick = (event: MouseEvent): void => {
      if (event.target === dialog) {
        finish(false);
      }
    };

    dom.btnRestartCancel.addEventListener("click", onCancel);
    dom.btnRestartConfirm.addEventListener("click", onConfirm);
    dialog.addEventListener("cancel", onNativeCancel);
    dialog.addEventListener("click", onBackdropClick);
    dialog.showModal();
    dom.btnRestartConfirm.focus();
  });
}

async function applySavedSettings(next: Settings): Promise<void> {
  const prev = settings;
  const wasRunning = snapshot?.running ?? false;
  settings = { ...defaultSettings, ...next };
  previewThemePref = null;
  applyTheme(settings.theme, true, true);
  syncTouchModeUi();
  renderHost();
  if (wasRunning && !isControllerOnly() && hostConfigRequiresRestart(prev, settings)) {
    try {
      snapshot = await stopHost();
      snapshot = await startHost(toHostConfig(settings));
      renderHost();
    } catch (error) {
      snapshot = await hostStatus().catch(() => snapshot);
      renderHost();
      toast(
        `设置已保存，但重启被控服务失败：${error instanceof Error ? error.message : String(error)}`,
        "error",
      );
      return;
    }
  }
}

/* -------------------------------------------------------------- 启动 */

async function bootstrap(): Promise<void> {
  applyPlatformModeUi();
  bindWindowControls();
  bindInputHandlers();

  touchInput = createTouchInputController({
    canvas: dom.canvas,
    stage: dom.viewer,
    cursorEl: dom.virtualCursor,
    isActive: () => isViewerActive(),
    getStream: () => stream,
    getMode: () => activeTouchMode(),
    getSensitivity: () => settings.touch_sensitivity ?? 1.2,
    getCanvasLayout: () => canvasLayout,
    onBeforeTouchStart: () => {
      audioPlayer?.resume();
      if (hasOpenViewerPopover()) {
        closeAllViewerPopovers(false);
        return true;
      }
      return false;
    },
    onInteractionStart: () => {
      audioPlayer?.resume();
      if (!hasOpenViewerPopover()) {
        playerDockHovered = false;
        collapsePlayerBarNow();
      }
    },
    onZoomChange: (scale) => syncZoomButton(scale),
    onToggleToolbar: () => {
      if (dom.playerDock.classList.contains("is-expanded")) {
        closeAllViewerPopovers(false);
        collapsePlayerBarNow();
      } else {
        expandPlayerBar();
      }
    },
  });

  dom.btnTouchMode.addEventListener("click", () => {
    const nextMode: TouchControlMode = activeTouchMode() === "trackpad" ? "direct" : "trackpad";
    settings = { ...settings, touch_mode: nextMode };
    syncTouchModeUi();
    blurOnTouch(dom.btnTouchMode);
    void saveSettings(settings).catch(() => undefined);
    toast(nextMode === "trackpad" ? "已切换为触控板模式" : "已切换为直接触控模式");
  });

  dom.btnRightClick.addEventListener("click", () => {
    touchInput?.sendRightClick();
    blurOnTouch(dom.btnRightClick);
  });

  dom.btnResetZoom.addEventListener("click", () => {
    touchInput?.resetZoom();
    blurOnTouch(dom.btnResetZoom);
  });

  dom.btnRotateScreen.addEventListener("click", () => {
    landscapeLocked = !landscapeLocked;
    dom.btnRotateScreen.classList.toggle("active", landscapeLocked);
    blurOnTouch(dom.btnRotateScreen);
    const bridge = getAndroidBridge();
    if (bridge?.setOrientation) {
      bridge.setOrientation(landscapeLocked ? "landscape" : "auto");
      toast(landscapeLocked ? "已锁定横屏" : "已恢复自动旋转");
    } else {
      toast("请在 Android 设备上使用屏幕方向锁定");
    }
  });

  dom.btnShortcutBar.addEventListener("click", () => {
    toggleViewerPopover("shortcut");
  });

  dom.shortcutBar.addEventListener("click", (event) => {
    const target = (event.target as HTMLElement | null)?.closest("button") as HTMLButtonElement | null;
    if (!target || !stream) return;

    const modCode = target.dataset.modCode;
    const modKey = target.dataset.modKey;
    if (modCode && modKey) {
      if (stickyModifiers.has(modCode)) {
        stickyModifiers.delete(modCode);
        target.classList.remove("active");
        stream.sendInput({ kind: "key", code: modCode, key: modKey, down: false });
      } else {
        stickyModifiers.set(modCode, modKey);
        target.classList.add("active");
        stream.sendInput({ kind: "key", code: modCode, key: modKey, down: true });
      }
      blurOnTouch(target);
      return;
    }

    const keyCode = target.dataset.keyCode;
    const keyVal = target.dataset.keyVal;
    if (keyCode && keyVal) {
      sendTapKey(keyCode, keyVal);
      blurOnTouch(target);
      return;
    }

    const combo = target.dataset.combo;
    if (combo) {
      sendShortcutCombo(combo);
      blurOnTouch(target);
    }
  });

  const handleAndroidBack = (): boolean => {
    if (mobileSelects?.isOpen()) {
      mobileSelects.close();
      return true;
    }
    if (hasOpenViewerPopover()) {
      closeAllViewerPopovers(false);
      return true;
    }
    if (dom.playerDock.classList.contains("is-expanded") && isViewingSession) {
      collapsePlayerBarNow();
      return true;
    }
    if (activeWorkspaceView !== "welcome" && activeWorkspaceView !== "viewer") {
      switchWorkspaceView(baseWorkspaceView(), true);
      return true;
    }
    if (isViewingSession && stream) {
      const now = Date.now();
      if (now - lastAndroidBackAt < 2000) {
        lastAndroidBackAt = 0;
        disconnect();
      } else {
        lastAndroidBackAt = now;
        toast("再按一次返回键断开连接");
      }
      return true;
    }
    return false;
  };
  window.__NEARDESK_HANDLE_BACK__ = handleAndroidBack;
  window.addEventListener("neardesk-android-back", () => {
    handleAndroidBack();
  });

  dom.btnScan.addEventListener("click", () => {
    blurOnTouch(dom.btnScan);
    void refreshPeers();
  });
  dom.btnConnect.addEventListener("click", () => {
    blurOnTouch(dom.btnConnect);
    const parsed = parseAddress(dom.inputAddress.value, settings.port);
    if (!parsed) {
      toast("请填写形如 192.168.1.20:9527 的地址", "error");
      return;
    }
    void connectTo([parsed.host], parsed.port, dom.inputToken.value.trim(), parsed.host);
  });
  dom.playerDockHandle.addEventListener("mouseenter", () => {
    if (isAndroidMode || activeButtons !== 0) return;
    playerDockHovered = true;
    expandPlayerBar();
  });
  dom.playerDockHandle.addEventListener("click", () => {
    if (isAndroidMode && dom.playerDock.classList.contains("is-expanded")) {
      closeAllViewerPopovers(false);
      playerDockHovered = false;
      collapsePlayerBarNow();
    } else {
      expandPlayerBar();
    }
    blurOnTouch(dom.playerDockHandle);
  });
  dom.playerDock.addEventListener("mouseenter", () => {
    if (isAndroidMode || activeButtons !== 0) return;
    playerDockHovered = true;
    if (dom.playerDock.classList.contains("is-expanded")) {
      cancelPlayerBarCollapse();
    }
  });
  dom.playerDock.addEventListener("mouseleave", () => {
    if (isAndroidMode) return;
    playerDockHovered = false;
    schedulePlayerBarCollapse();
  });
  dom.playerBar.addEventListener("focusin", () => {
    if (isAndroidMode) return;
    expandPlayerBar();
  });
  dom.playerBar.addEventListener("focusout", (event) => {
    if (isAndroidMode) return;
    const next = event.relatedTarget as Node | null;
    if (!next || !dom.playerBar.contains(next)) {
      schedulePlayerBarCollapse();
    }
  });
  dom.audioVolume.addEventListener("pointerdown", () => {
    playerVolumeDragging = true;
    cancelPlayerBarCollapse();
  });
  const endVolumeDrag = (): void => {
    if (!playerVolumeDragging) return;
    playerVolumeDragging = false;
    schedulePlayerBarCollapse();
  };
  window.addEventListener("pointerup", endVolumeDrag);
  window.addEventListener("pointercancel", endVolumeDrag);
  dom.btnDisconnect.addEventListener("click", () => {
    blurOnTouch(dom.btnDisconnect);
    disconnect();
  });
  dom.btnAudio.addEventListener("click", () => {
    if (!stream) return;
    toggleViewerPopover("audio");
  });
  dom.audioPopover.addEventListener("click", (event) => {
    const target = (event.target as HTMLElement | null)?.closest(
      "[data-audio-route]",
    ) as HTMLButtonElement | null;
    if (!target || target.disabled || !stream) return;
    const mode = target.dataset.audioRoute as AudioRouteMode | undefined;
    if (!mode) return;
    userOverrodeAudioRoute = true;
    applyAudioRoute(mode, true, true);
    closeAllViewerPopovers(!isAndroidMode);
    if (!isAndroidMode) {
      schedulePlayerBarCollapse();
    }
  });
  dom.audioVolume.addEventListener("input", () => {
    const vol = clampNumber(dom.audioVolume.value, 100, 0, 100) / 100;
    if (vol > 0 && audioMuted && audioAvailable && stream) {
      userOverrodeAudioRoute = true;
      applyAudioRoute(hostAudioMuted ? "viewer_only" : "both", true, false);
    }
    audioPlayer?.setVolume(vol);
  });
  dom.btnKeyframe.addEventListener("click", () => {
    stream?.requestKeyframe();
    blurOnTouch(dom.btnKeyframe);
  });
  dom.btnRelMouse.addEventListener("click", () => toggleRelativeMouse());
  void onRelativeMouseDelta(({ dx, dy }) => {
    enqueueRelativeMove(dx, dy);
  });
  void onRelativeMouseState((active) => {
    if (nativeRelativeMouse || !active) {
      if (!active) nativeRelativeMouse = false;
      setRelativeMouseUi(active);
    }
  });
  dom.btnTextToggle.addEventListener("click", () => {
    toggleViewerPopover("text");
  });
  dom.btnFileToggle.addEventListener("click", () => {
    toggleViewerPopover("file");
  });
  dom.btnViewerOpenDir.addEventListener("click", () => {
    void openReceiveDir(settings.download_dir).catch((err) =>
      toast(err instanceof Error ? err.message : String(err), "error"),
    );
  });
  dom.btnViewerPickFiles.addEventListener("click", () => {
    blurOnTouch(dom.btnViewerPickFiles);
    dom.inputViewerFiles.click();
  });
  dom.btnViewerPickDir.addEventListener("click", () => dom.inputViewerDir.click());
  dom.inputViewerFiles.addEventListener("change", () => {
    if (dom.inputViewerFiles.files) {
      sendEntriesFromViewer(collectInputFiles(dom.inputViewerFiles.files));
      dom.inputViewerFiles.value = "";
    }
  });
  dom.inputViewerDir.addEventListener("change", () => {
    if (dom.inputViewerDir.files) {
      sendEntriesFromViewer(collectInputFiles(dom.inputViewerDir.files));
      dom.inputViewerDir.value = "";
    }
  });

  const isFileDrag = (event: DragEvent): boolean =>
    Boolean(event.dataTransfer?.types && Array.from(event.dataTransfer.types).includes("Files"));

  dom.viewer.addEventListener("dragenter", (event) => {
    if (!stream?.connected || !isFileDrag(event)) return;
    event.preventDefault();
    viewerDragDepth += 1;
    dom.viewerDropOverlay.classList.remove("hidden");
  });
  dom.viewer.addEventListener("dragover", (event) => {
    if (!stream?.connected || !isFileDrag(event)) return;
    event.preventDefault();
    if (event.dataTransfer) {
      event.dataTransfer.dropEffect = "copy";
    }
  });
  dom.viewer.addEventListener("dragleave", (event) => {
    if (!isFileDrag(event)) return;
    viewerDragDepth = Math.max(0, viewerDragDepth - 1);
    if (viewerDragDepth === 0) {
      dom.viewerDropOverlay.classList.add("hidden");
    }
  });
  dom.viewer.addEventListener("drop", (event) => {
    viewerDragDepth = 0;
    dom.viewerDropOverlay.classList.add("hidden");
    if (!stream?.connected || !event.dataTransfer) return;
    event.preventDefault();
    void collectDroppedEntries(event.dataTransfer)
      .then((entries) => sendEntriesFromViewer(entries))
      .catch((err) => toast(err instanceof Error ? err.message : String(err), "error"));
  });

  dom.btnHostDisconnect.addEventListener("click", () => void disconnectCurrentHostClient());
  dom.btnHostTransfers.addEventListener("click", () => {
    toggleWorkspaceSubpage("transfers");
  });
  dom.btnHostTransfers.addEventListener("dragover", (event) => {
    if (!snapshot?.connected || !isFileDrag(event)) return;
    event.preventDefault();
    dom.btnHostTransfers.classList.add("drag-over");
  });
  dom.btnHostTransfers.addEventListener("dragleave", () => {
    dom.btnHostTransfers.classList.remove("drag-over");
  });
  dom.btnHostTransfers.addEventListener("drop", (event) => {
    dom.btnHostTransfers.classList.remove("drag-over");
    if (!snapshot?.connected || !event.dataTransfer) return;
    event.preventDefault();
    void collectDroppedEntries(event.dataTransfer)
      .then((entries) => {
        sendEntriesFromHost(entries);
        if (entries.length > 0) {
          switchWorkspaceView("transfers", true);
        }
      })
      .catch((err) => toast(err instanceof Error ? err.message : String(err), "error"));
  });
  dom.btnSendText.addEventListener("mousedown", (event) => {
    event.preventDefault();
  });
  dom.btnSendText.addEventListener("click", () => {
    blurOnTouch(dom.btnSendText);
    sendCurrentText();
  });

  const markCanvasDirty = (entries?: ResizeObserverEntry[]): void => {
    const size = readCanvasCssSize(entries);
    canvasRectW = size.width;
    canvasRectH = size.height;
    canvasLayout.dirty = true;
    redrawLastFrameIfReady();
    touchInput?.syncCursorVisual();
    if (!stream || !isViewerActive()) return;
    if (resizeKeyframeTimer !== null) {
      window.clearTimeout(resizeKeyframeTimer);
    }
    resizeKeyframeTimer = window.setTimeout(() => {
      resizeKeyframeTimer = null;
      if (stream && isViewerActive()) {
        stream.requestKeyframe();
      }
    }, 120);
  };
  if (typeof ResizeObserver !== "undefined") {
    const canvasObserver = new ResizeObserver((entries) => markCanvasDirty(entries));
    canvasObserver.observe(dom.canvas);
  }
  window.addEventListener("resize", () => markCanvasDirty());
  window.visualViewport?.addEventListener("resize", () => markCanvasDirty());
  window.addEventListener("orientationchange", () => markCanvasDirty());
  dom.btnWindowFullscreen.addEventListener("click", () => void toggleWindowFullscreen());
  dom.btnFullscreen.addEventListener("click", () => void toggleFullscreen());
  document.addEventListener("fullscreenchange", () => {
    if (!isTauri) {
      setFullscreenUi(Boolean(document.fullscreenElement));
    }
  });
  dom.hostAddressBtn.addEventListener("click", () => {
    const text = dom.hostAddress.textContent;
    if (!text || text === "—") return;
    void navigator.clipboard
      ?.writeText(text)
      .then(() => toast(`已复制 ${text}`))
      .catch(() => toast("无法访问剪贴板", "error"));
  });
  dom.toggleHost.addEventListener("change", () => void toggleHost(dom.toggleHost.checked));
  dom.btnSettings.addEventListener("click", () => {
    blurOnTouch(dom.btnSettings);
    toggleWorkspaceSubpage("settings");
  });
  systemColorScheme.addEventListener("change", () => {
    nativeSystemTheme = null;
    if (activeThemePreference() === "system") {
      applyTheme("system", false, false);
    }
  });
  dom.btnMacPermissions.addEventListener("click", () => {
    toggleWorkspaceSubpage("permissions");
  });
  for (const backBtn of document.querySelectorAll<HTMLButtonElement>("[data-page-back]")) {
    backBtn.addEventListener("click", () => {
      blurOnTouch(backBtn);
      switchWorkspaceView(baseWorkspaceView(), true);
    });
  }

  settingsPanel = createSettingsPanel({
    getAppInfo: () => appInfo,
    getSettings: () => settings,
    onPreviewTheme: (pref) => {
      previewThemePref = pref;
      applyTheme(pref, false, true);
    },
    onRestoreTheme: () => {
      previewThemePref = null;
      applyTheme(settings.theme, false, true);
    },
    confirmBeforeSave: async (prev, next) => {
      if (!(snapshot?.running ?? false) || isControllerOnly()) {
        return true;
      }
      const reasons = getHostRestartReasons(prev, next);
      if (reasons.length === 0) {
        return true;
      }
      return confirmHostRestart(reasons);
    },
    onSaved: async (next) => {
      await applySavedSettings(next);
    },
    onClose: () => {
      switchWorkspaceView(baseWorkspaceView(), true);
    },
    toast,
  });

  transfersPanel = createTransfersPanel({
    getAppInfo: () => appInfo,
    getSettings: () => settings,
    getSnapshot: () => snapshot,
    getSendBatches: () => hostSendBatches,
    getReceiveItems: () => hostReceiveItems,
    getReceivedTexts: () => receivedTexts,
    onSendEntries: (entries) => sendEntriesFromHost(entries),
    onCancelSendBatch: (batchId) => hostSender?.cancelBatch(batchId),
    onClearReceivedTexts: () => {
      receivedTexts = [];
      renderHostTransfers();
    },
    toast,
  });

  permissionsPanel = createPermissionsPanel({
    onStatusChanged: (status) => {
      syncMacPermissionsState(status);
    },
    toast,
  });

  window.addEventListener("focus", () => {
    void refreshMacPermissions();
    syncSyntheticCopyGuard();
  });
  void onMacosPermissionsChanged((status) => {
    syncMacPermissionsState(status);
  });

  try {
    const [info, loaded] = await Promise.all([getAppInfo(), loadSettings()]);
    appInfo = info;
    settings = loaded;
    applyPlatformModeUi();
    showWindowControls(info.os);
    applyTheme(settings.theme, true);
  } catch (error) {
    toast(`读取本机信息失败：${String(error)}`, "error");
    applyTheme(settings.theme, false);
  }

  if (isTauri && !isAndroidMode) {
    if (settings.theme === "system") {
      void getCurrentWindow()
        .theme()
        .then((t) => {
          if (t && activeThemePreference() === "system") {
            nativeSystemTheme = t;
            applyTheme("system", false);
          }
        })
        .catch(() => undefined);
    }
    void getCurrentWindow()
      .onThemeChanged(({ payload }) => {
        if (activeThemePreference() === "system") {
          nativeSystemTheme = payload;
          applyTheme("system", false, false);
        }
      })
      .catch(() => undefined);
  }

  snapshot = isControllerOnly() ? null : await hostStatus().catch(() => null);
  renderHost();
  renderPeers();

  try {
    const self = await localInfo();
    dom.inputAddress.placeholder = `例如 ${self.address}:${self.port}`;
  } catch {
    /* 忽略：占位符不是关键信息 */
  }

  if (!isControllerOnly()) {
    await onSessionEvent((event) => {
    switch (event.type) {
      case "stats": {
        if (snapshot) snapshot.stats = event.stats;
        renderHost();
        break;
      }
      case "stream_started": {
        if (snapshot) {
          snapshot.stats.screen_width = event.width;
          snapshot.stats.screen_height = event.height;
        }
        if (appInfo && event.encoder && event.encoder !== "jpeg") {
          appInfo.hw_encoder = event.encoder;
        }
        renderHost();
        break;
      }
      case "client_connected": {
        if (snapshot) {
          snapshot.connected = true;
          snapshot.client = event.peer;
        }
        hostSender?.reset();
        hostSender = createHostSender();
        hostSendBatches = [];
        hostReceiveItems.clear();
        renderHostTransfers();
        renderHost();
        toast(`${event.peer} 已连接到本机`);
        break;
      }
      case "client_disconnected": {
        if (snapshot) {
          snapshot.connected = false;
          snapshot.client = null;
        }
        hostSender?.reset();
        hostSender = null;
        for (const item of hostReceiveItems.values()) {
          if (item.status === "active") {
            item.status = "cancelled";
          }
        }
        renderHostTransfers();
        renderHost();
        break;
      }
      case "text_received":
      case "clipboard": {
        pushReceivedText(event.text);
        toast("收到来自控制端的文本");
        break;
      }
      case "file_incoming": {
        hostReceiveItems.set(event.transfer_id, {
          id: -event.transfer_id,
          direction: "receive",
          name: event.path,
          totalFiles: 1,
          doneFiles: 0,
          totalBytes: event.size,
          doneBytes: 0,
          status: "active",
        });
        renderHostTransfers();
        break;
      }
      case "file_progress": {
        const item = hostReceiveItems.get(event.transfer_id);
        if (item) {
          item.doneBytes = event.received_bytes;
          renderHostTransfers();
        }
        break;
      }
      case "file_received": {
        const item = hostReceiveItems.get(event.transfer_id);
        if (item) {
          item.doneFiles = 1;
          item.doneBytes = event.size;
          item.status = "done";
          item.savedPath = event.saved_path;
        } else {
          hostReceiveItems.set(event.transfer_id, {
            id: -event.transfer_id,
            direction: "receive",
            name: event.path,
            totalFiles: 1,
            doneFiles: 1,
            totalBytes: event.size,
            doneBytes: event.size,
            status: "done",
            savedPath: event.saved_path,
          });
        }
        renderHostTransfers();
        break;
      }
      case "file_failed": {
        const item = hostReceiveItems.get(event.transfer_id);
        if (item) {
          item.status = "error";
          item.error = event.message;
          renderHostTransfers();
        }
        toast(`文件接收失败：${event.message}`, "error");
        break;
      }
      case "file_signal": {
        hostSender?.handleSignal(
          event.message as {
            t: string;
            transfer_id?: number;
            received_bytes?: number;
            message?: string;
          },
        );
        break;
      }
      case "error": {
        toast(event.message, "error");
        break;
      }
      default:
        break;
    }
    });
  }

  if (isControllerOnly() && isTauri) {
    void refreshPeers();
  } else if (settings.auto_start_host && isTauri && !isControllerOnly()) {
    dom.toggleHost.checked = true;
    void toggleHost(true);
  }
}

async function refreshPeers(): Promise<void> {
  dom.btnScan.disabled = true;
  dom.btnScanText.textContent = "扫描中…";
  try {
    peers = await scanPeers(1200);
    renderPeers();
    if (peers.length === 0) {
      toast(
        isControllerOnly()
          ? "没有发现设备，可确认对方已开启被控或在上方输入 IP 直连"
          : "没有发现设备，可尝试在左侧通过 IP 直连",
      );
    }
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error), "error");
  } finally {
    dom.btnScan.disabled = false;
    dom.btnScanText.textContent = "刷新列表";
  }
}

void bootstrap();
