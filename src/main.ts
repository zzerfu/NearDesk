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
  type DisplayDto,
  type HostSnapshot,
  type InputServiceStatus,
  type MacosPermissionsStatus,
  type PeerView,
  type Settings,
  type ThemePreference,
  type VideoCodecPreference,
  broadcastTheme,
  defaultSettings,
  disconnectHostClient,
  getAppInfo,
  getInputServiceStatus,
  getMacosPermissions,
  hostStatus,
  hostSendFileChunk,
  hostSendFileControl,
  installInputService,
  isTauri,
  listDisplays,
  loadSettings,
  localInfo,
  onMacosPermissionsChanged,
  onSessionEvent,
  openPermissionsWindow,
  openReceiveDir,
  saveSettings,
  scanPeers,
  startHost,
  stopHost,
  stopInputService,
  toHostConfig,
  viewerFileCancel,
  viewerFileChunk,
  viewerFileOffer,
  viewerFileReset,
} from "./api";
import { PcmAudioPlayer } from "./audio";
import { bindReliableWindowDrag } from "./window-drag";
import {
  QUALITY_PRESETS,
  clampNumber,
  compactCodecLabel,
  encoderLabel,
  osLabel,
  parseAddress,
  resolveQualityPreset,
} from "./format";
import { StreamClient, type WelcomeInfo } from "./stream";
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
  toggleHost: el<HTMLInputElement>("toggleHost"),
  hostState: el<HTMLParagraphElement>("hostState"),
  btnHostDisconnect: el<HTMLButtonElement>("btnHostDisconnect"),
  hostAddressBtn: el<HTMLButtonElement>("hostAddressBtn"),
  hostAddress: el<HTMLElement>("hostAddress"),
  hostPort: el<HTMLElement>("hostPort"),
  hostEncoder: el<HTMLElement>("hostEncoder"),
  hostToken: el<HTMLElement>("hostToken"),
  hostScreen: el<HTMLElement>("hostScreen"),
  hostTextBox: el<HTMLDivElement>("hostTextBox"),
  hostTextList: el<HTMLDivElement>("hostTextList"),
  btnCopyReceivedText: el<HTMLButtonElement>("btnCopyReceivedText"),
  btnClearReceivedText: el<HTMLButtonElement>("btnClearReceivedText"),
  btnHostTransfers: el<HTMLButtonElement>("btnHostTransfers"),
  hostTransferBadge: el<HTMLSpanElement>("hostTransferBadge"),
  hostTransferActiveDot: el<HTMLSpanElement>("hostTransferActiveDot"),
  transferDialog: el<HTMLDialogElement>("transferDialog"),
  btnTransferClose: el<HTMLButtonElement>("btnTransferClose"),
  hostFileBox: el<HTMLDivElement>("hostFileBox"),
  btnHostOpenDir: el<HTMLButtonElement>("btnHostOpenDir"),
  btnHostPickFiles: el<HTMLButtonElement>("btnHostPickFiles"),
  btnHostPickDir: el<HTMLButtonElement>("btnHostPickDir"),
  hostFileHint: el<HTMLDivElement>("hostFileHint"),
  hostTransferEmpty: el<HTMLDivElement>("hostTransferEmpty"),
  hostTransferList: el<HTMLDivElement>("hostTransferList"),
  inputHostFiles: el<HTMLInputElement>("inputHostFiles"),
  inputHostDir: el<HTMLInputElement>("inputHostDir"),
  btnMacPermissions: el<HTMLButtonElement>("btnMacPermissions"),
  macPermBadge: el<HTMLSpanElement>("macPermBadge"),
  winServiceSetting: el<HTMLLabelElement>("winServiceSetting"),
  winServiceLabel: el<HTMLSpanElement>("winServiceLabel"),
  setWinService: el<HTMLInputElement>("setWinService"),
  peerCount: el<HTMLSpanElement>("peerCount"),
  peerList: el<HTMLDivElement>("peerList"),
  btnScan: el<HTMLButtonElement>("btnScan"),
  btnScanText: el<HTMLSpanElement>("btnScanText"),
  inputAddress: el<HTMLInputElement>("inputAddress"),
  inputToken: el<HTMLInputElement>("inputToken"),
  btnConnect: el<HTMLButtonElement>("btnConnect"),
  welcome: el<HTMLDivElement>("welcome"),
  viewer: el<HTMLDivElement>("viewer"),
  canvas: el<HTMLCanvasElement>("screen"),
  hudPeer: el<HTMLSpanElement>("hudPeer"),
  hudCodec: el<HTMLSpanElement>("hudCodec"),
  hudFps: el<HTMLSpanElement>("hudFps"),
  hudKbps: el<HTMLSpanElement>("hudKbps"),
  hudLatency: el<HTMLSpanElement>("hudLatency"),
  hudResolution: el<HTMLSpanElement>("hudResolution"),
  hudReadonly: el<HTMLSpanElement>("hudReadonly"),
  hudSwap: el<HTMLSpanElement>("hudSwap"),
  playerDock: el<HTMLDivElement>("playerDock"),
  playerBar: el<HTMLDivElement>("playerBar"),
  playerDockHandle: el<HTMLButtonElement>("playerDockHandle"),
  btnAudio: el<HTMLButtonElement>("btnAudio"),
  iconAudioOn: el<SVGSVGElement>("iconAudioOn"),
  iconAudioOff: el<SVGSVGElement>("iconAudioOff"),
  audioVolume: el<HTMLInputElement>("audioVolume"),
  btnKeyframe: el<HTMLButtonElement>("btnKeyframe"),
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
  dialog: el<HTMLDialogElement>("settingsDialog"),
  form: el<HTMLFormElement>("settingsForm"),
  btnSettings: el<HTMLButtonElement>("btnSettings"),
  btnSettingsClose: el<HTMLButtonElement>("btnSettingsClose"),
  btnSettingsCancel: el<HTMLButtonElement>("btnSettingsCancel"),
  setCodec: el<HTMLSelectElement>("setCodec"),
  setBitrate: el<HTMLInputElement>("setBitrate"),
  valBitrate: el<HTMLSpanElement>("valBitrate"),
  setFps: el<HTMLInputElement>("setFps"),
  valFps: el<HTMLSpanElement>("valFps"),
  setWidth: el<HTMLInputElement>("setWidth"),
  valWidth: el<HTMLSpanElement>("valWidth"),
  setQuality: el<HTMLInputElement>("setQuality"),
  valQuality: el<HTMLSpanElement>("valQuality"),
  setPort: el<HTMLInputElement>("setPort"),
  setDisplay: el<HTMLSelectElement>("setDisplay"),
  setToken: el<HTMLInputElement>("setToken"),
  setDownloadDir: el<HTMLInputElement>("setDownloadDir"),
  btnOpenSettingsDir: el<HTMLButtonElement>("btnOpenSettingsDir"),
  setSwap: el<HTMLInputElement>("setSwap"),
  setAllowInput: el<HTMLInputElement>("setAllowInput"),
  setEnableAudio: el<HTMLInputElement>("setEnableAudio"),
  setLaunchOnStartup: el<HTMLInputElement>("setLaunchOnStartup"),
  setAutoStart: el<HTMLInputElement>("setAutoStart"),
  setTheme: el<HTMLSelectElement>("setTheme"),
  setScreensaverEnabled: el<HTMLInputElement>("setScreensaverEnabled"),
  setScreensaverTimeout: el<HTMLInputElement>("setScreensaverTimeout"),
  screensaverTimeoutField: el<HTMLLabelElement>("screensaverTimeoutField"),
};

let settings: Settings = { ...defaultSettings };
let appInfo: AppInfo | null = null;
let snapshot: HostSnapshot | null = null;
let peers: PeerView[] = [];
let stream: StreamClient | null = null;
let audioPlayer: PcmAudioPlayer | null = null;
let audioAvailable = false;
let audioMuted = false;
let displays: DisplayDto[] = [];
let canvasCtx: CanvasRenderingContext2D | null = null;
let isWindowFullscreen = false;
let isFullscreenActive = false;
let hostDisconnecting = false;
let winServiceBusy = false;
let nativeSystemTheme: "light" | "dark" | null = null;
let receivedTexts: string[] = [];
let resizeKeyframeTimer: number | null = null;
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

/** 打开模态弹窗时将焦点落在 dialog 容器本身，避免 macOS WKWebView 自动聚焦右上角关闭按钮并出现蓝色焦点环。 */
function openModalDialog(dialog: HTMLDialogElement): void {
  if (!dialog.open) {
    dialog.showModal();
  }
  const active = document.activeElement;
  if (active instanceof HTMLElement && dialog.contains(active)) {
    active.blur();
  }
  dialog.focus({ preventScroll: true });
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
  dom.hostEncoder.textContent =
    settings.codec === "jpeg"
      ? "JPEG（已强制）"
      : appInfo?.hw_encoder
        ? encoderLabel(appInfo.hw_encoder, "h264")
        : "JPEG（未检测到 H.264）";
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
  dom.btnHostPickFiles.classList.toggle("hidden", !showHostSend);
  dom.btnHostPickDir.classList.toggle("hidden", !showHostSend);
  const receiveDir =
    settings.download_dir.trim() || appInfo?.default_download_dir || "下载/NearDesk";
  dom.hostFileHint.textContent = showHostSend
    ? `可点上方按钮或拖拽文件/文件夹到此窗口发送 · 接收目录：${receiveDir}`
    : `接收目录：${receiveDir}`;
  dom.hostFileHint.title = receiveDir;
  if (dom.dialog.open) {
    renderWinServiceSetting();
  }
}

function renderWinServiceSetting(): void {
  const show = isTauri && appInfo?.os === "windows";
  dom.winServiceSetting.classList.toggle("hidden", !show);
  if (!show || !appInfo) return;

  const svc: InputServiceStatus = appInfo.input_service;
  const enabled = svc.agent_ready;
  dom.setWinService.checked = enabled;
  dom.setWinService.disabled = winServiceBusy;

  if (winServiceBusy) {
    dom.winServiceLabel.textContent = "正在切换管理员窗口支持…";
    dom.winServiceSetting.title = "正在切换系统输入服务状态…";
    return;
  }

  dom.winServiceLabel.textContent = "支持管理员窗口（系统输入服务）";
  if (svc.agent_ready) {
    dom.winServiceSetting.title = "系统服务运行中，可远程控制管理员窗口与 UAC 界面";
  } else if (svc.installed && svc.running) {
    dom.winServiceSetting.title = "检测到旧版或未就绪的系统输入服务，重新勾选可更新并启动";
  } else if (svc.installed && !svc.running) {
    dom.winServiceSetting.title = "服务已安装但未启动，勾选后将通过 UAC 更新并启动";
  } else if (svc.process_elevated) {
    dom.winServiceSetting.title = "当前以管理员权限运行，勾选可安装常驻系统服务";
  } else {
    dom.winServiceSetting.title = "勾选后将通过 UAC 安装并启动系统服务，以控制管理员窗口";
  }
}

async function refreshWinServiceStatus(): Promise<void> {
  if (!isTauri || appInfo?.os !== "windows") return;
  try {
    const status = await getInputServiceStatus();
    if (appInfo) {
      appInfo.input_service = status;
      renderWinServiceSetting();
    }
  } catch {
    /* 忽略状态轮询错误 */
  }
}

async function handleWinServiceToggle(desired: boolean): Promise<void> {
  if (winServiceBusy || !appInfo) {
    renderWinServiceSetting();
    return;
  }
  winServiceBusy = true;
  renderWinServiceSetting();
  try {
    let next: InputServiceStatus;
    if (desired) {
      next = await installInputService();
      toast(next.agent_ready ? "已开启管理员窗口支持" : "系统输入服务已更新并启动");
    } else {
      next = await stopInputService();
      toast("已关闭管理员窗口支持");
    }
    appInfo.input_service = next;
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error), "error");
    await refreshWinServiceStatus();
  } finally {
    winServiceBusy = false;
    renderWinServiceSetting();
  }
}

function renderPeers(): void {
  dom.peerList.replaceChildren();
  const onlineCount = peers.filter((p) => p.serving).length;
  dom.peerCount.textContent = `${onlineCount} 台在线`;

  if (peers.length === 0) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = isTauri
      ? "没有发现设备。确认对方已开启被控，并与本机在同一局域网。"
      : "浏览器预览模式不支持 UDP 发现，可在左侧通过 IP 直连测试。";
    dom.peerList.appendChild(empty);
    return;
  }

  for (const peer of peers) {
    const card = document.createElement("div");
    card.className = "peer";

    const info = document.createElement("div");
    info.className = "peer-info";

    const name = document.createElement("div");
    name.className = "peer-name";
    name.textContent = peer.name;

    const meta = document.createElement("div");
    meta.className = "peer-meta";
    const badges = [`${osLabel(peer.os)}`, `${peer.address}:${peer.port}`];
    if (!peer.serving) badges.push("未开启被控");
    if (peer.requires_token) badges.push("需要密码");
    meta.textContent = badges.join(" · ");

    info.append(name, meta);

    const action = document.createElement("button");
    action.className = "btn mini primary";
    action.type = "button";
    action.textContent = "连接";
    action.disabled = !peer.serving;
    action.addEventListener("click", () => {
      if (peer.requires_token) {
        showTokenPrompt(card, peer);
        return;
      }
      void connectTo(connectionAddresses(peer), peer.port, "", peer.name);
    });

    card.append(info, action);
    dom.peerList.appendChild(card);
  }
}

/** 需要密码时在卡片内就地展开输入框，避免依赖 WebView 不支持的原生 prompt。 */
function showTokenPrompt(card: HTMLElement, peer: PeerView): void {
  if (card.querySelector(".peer-token")) return;
  const row = document.createElement("div");
  row.className = "peer-token";

  const input = document.createElement("input");
  input.type = "password";
  input.placeholder = "输入连接密码";
  input.autocomplete = "off";

  const confirm = document.createElement("button");
  confirm.className = "btn mini";
  confirm.type = "button";
  confirm.textContent = "确认";

  const submit = (): void => {
    void connectTo(connectionAddresses(peer), peer.port, input.value, peer.name);
  };
  confirm.addEventListener("click", submit);
  input.addEventListener("keydown", (event) => {
    if (event.key === "Enter") submit();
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

function renderReceivedTexts(): void {
  dom.hostTextBox.classList.toggle("hidden", receivedTexts.length === 0);
  dom.hostTextList.replaceChildren();
  for (const text of receivedTexts) {
    const item = document.createElement("button");
    item.type = "button";
    item.className = "received-text-item";
    item.textContent = text;
    item.title = "点击复制该文本";
    item.addEventListener("click", () => {
      void navigator.clipboard
        ?.writeText(text)
        .then(() => toast("已复制收到的文本"))
        .catch(() => toast("无法访问剪贴板", "error"));
    });
    dom.hostTextList.appendChild(item);
  }
}

function pushReceivedText(text: string): void {
  if (!text) return;
  receivedTexts.unshift(text);
  if (receivedTexts.length > 20) {
    receivedTexts.length = 20;
  }
  renderReceivedTexts();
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

function hasOpenViewerPopover(): boolean {
  return (
    !dom.textPopover.classList.contains("hidden") ||
    !dom.filePopover.classList.contains("hidden")
  );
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

function renderHostTransfers(): void {
  const hasActive = renderTransferList(
    dom.hostTransferList,
    hostSendBatches,
    hostReceiveItems,
    (batchId) => hostSender?.cancelBatch(batchId),
  );
  const totalCount = hostSendBatches.length + hostReceiveItems.size;
  dom.hostTransferEmpty.classList.toggle("hidden", totalCount > 0);
  dom.hostTransferBadge.textContent = String(totalCount);
  dom.hostTransferBadge.classList.toggle("hidden", totalCount === 0);
  dom.hostTransferActiveDot.classList.toggle("hidden", !hasActive);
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
    dom.filePopover.classList.remove("hidden");
    dom.btnFileToggle.classList.add("active");
    dom.textPopover.classList.add("hidden");
    dom.btnTextToggle.classList.remove("active");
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
  dom.app.classList.add("is-viewing");
  setWindowFullscreenUi(false);
  dom.welcome.classList.add("hidden");
  dom.viewer.classList.remove("hidden");
  dom.textPopover.classList.add("hidden");
  dom.btnTextToggle.classList.remove("active");
  dom.filePopover.classList.add("hidden");
  dom.btnFileToggle.classList.remove("active");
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
  const rect = dom.canvas.getBoundingClientRect();
  canvasRectW = rect.width;
  canvasRectH = rect.height;
  canvasLayout.dirty = true;
  renderAudioControls();
}

function renderAudioControls(): void {
  const mutedOrOff = !audioAvailable || audioMuted;
  dom.btnAudio.disabled = !audioAvailable;
  dom.audioVolume.disabled = !audioAvailable;
  dom.btnAudio.classList.toggle("muted", mutedOrOff);
  dom.iconAudioOn.classList.toggle("hidden", mutedOrOff);
  dom.iconAudioOff.classList.toggle("hidden", !mutedOrOff);
  const label = !audioAvailable
    ? "被控端未开启声音共享"
    : audioMuted
      ? "取消静音"
      : "静音";
  dom.btnAudio.title = label;
  dom.btnAudio.setAttribute("aria-label", label);
}

function leaveViewer(): void {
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
  renderAudioControls();
  viewerSender?.reset();
  viewerSender = null;
  viewerSendBatches = [];
  viewerReceiveItems.clear();
  renderViewerTransfers();
  void viewerFileReset();
  dom.app.classList.remove("is-viewing");
  dom.viewer.classList.add("hidden");
  dom.hudReadonly.classList.add("hidden");
  dom.hudSwap.classList.add("hidden");
  dom.viewerDisplay.classList.add("hidden");
  dom.textPopover.classList.add("hidden");
  dom.btnTextToggle.classList.remove("active");
  dom.filePopover.classList.add("hidden");
  dom.btnFileToggle.classList.remove("active");
  dom.dockFileActiveDot.classList.add("hidden");
  dom.viewerDropOverlay.classList.add("hidden");
  viewerDragDepth = 0;
  cancelPlayerBarCollapse();
  playerDockHovered = false;
  playerVolumeDragging = false;
  setPlayerBarExpanded(false);
  dom.welcome.classList.remove("hidden");
  hideOverlay();
  canvasLayout.srcW = 0;
  canvasLayout.srcH = 0;
  canvasLayout.cssWidth = 0;
  canvasLayout.cssHeight = 0;
  canvasLayout.dirty = true;
  canvasRectW = 0;
  canvasRectH = 0;
  const canvas = dom.canvas;
  canvas.width = 0;
  canvas.height = 0;
  canvasCtx?.clearRect(0, 0, canvas.width, canvas.height);
}

function connectionAddresses(peer: PeerView): string[] {
  const candidates = [peer.address, ...(peer.alt_addresses ?? [])]
    .map((address) => address.trim())
    .filter((address) => address.length > 0);
  return Array.from(new Set(candidates));
}

async function connectTo(addresses: string[], port: number, token: string, name: string): Promise<void> {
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
    onWelcome: (info: WelcomeInfo) => {
      hideOverlay();
      dom.hudPeer.textContent = info.host;
      dom.hudCodec.textContent = compactCodecLabel(info.encoder, info.format);
      dom.hudCodec.title = encoderLabel(info.encoder, info.format);
      remote.format = info.format;
      remote.bitrateKbps = info.bitrate_kbps ?? 0;
      remote.screenWidth = info.screen.width;
      remote.screenHeight = info.screen.height;
      audioAvailable = Boolean(info.audio);
      renderAudioControls();
      if (audioAvailable) {
        audioPlayer?.resume();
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
        if (!Number.isFinite(value)) return;
        client.setDisplay(value);
        toast("正在切换被控端显示器…");
      };
      const initialPreset = resolveQualityPreset(info.fps, info.bitrate_kbps);
      dom.viewerQuality.value = initialPreset.id;
      dom.viewerQuality.onchange = () => {
        if (stream !== client) return;
        const preset = QUALITY_PRESETS.find((p) => p.id === dom.viewerQuality.value);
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
      const captureFps = Math.max(sentFps, stats.capture_fps ?? 0);
      dom.hudFps.textContent =
        captureFps > sentFps + 0.5
          ? `${Math.round(sentFps)} / ${Math.round(captureFps)} fps`
          : `${Math.round(sentFps)} fps`;
      dom.hudFps.title = "编码发送帧率 / 采集循环帧率（静止画面会跳帧）";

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
    onClosed: (reason) => {
      if (stream !== client) return;
      stream = null;
      leaveViewer();
      toast(reason);
    },
  });
  stream = client;

  try {
    await client.connect(`ws://${address}:${port}`, token, `NearDesk Viewer · ${appInfo?.hostname ?? ""}`);
    toast(`已连接到 ${name}`);
  } catch (error) {
    if (stream === client) {
      stream = null;
    }
    client.disconnect("尝试备用地址");
    if (fallbackAddresses.length > 0) {
      await connectTo(fallbackAddresses, port, token, name);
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
  if (dom.viewer.classList.contains("hidden")) {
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

function drawFrame(source: ImageBitmap | VideoFrame, width: number, height: number): void {
  try {
    if (width <= 0 || height <= 0) return;
    const canvas = dom.canvas;
    if (canvasRectW <= 0 || canvasRectH <= 0) {
      const rect = canvas.getBoundingClientRect();
      canvasRectW = rect.width;
      canvasRectH = rect.height;
    }
    if (canvasRectW <= 0 || canvasRectH <= 0) return;

    const dpr = Math.max(1, window.devicePixelRatio || 1);
    const backingW = Math.max(1, Math.round(canvasRectW * dpr));
    const backingH = Math.max(1, Math.round(canvasRectH * dpr));

    const layoutChanged =
      canvasLayout.dirty ||
      canvasLayout.srcW !== width ||
      canvasLayout.srcH !== height ||
      canvasLayout.backingW !== backingW ||
      canvasLayout.backingH !== backingH ||
      canvas.width !== backingW ||
      canvas.height !== backingH;

    if (canvas.width !== backingW || canvas.height !== backingH) {
      canvas.width = backingW;
      canvas.height = backingH;
    }

    if (layoutChanged) {
      const scale = Math.min(backingW / width, backingH / height);
      const dw = Math.max(1, Math.round(width * scale));
      const dh = Math.max(1, Math.round(height * scale));
      const dx = Math.floor((backingW - dw) / 2);
      const dy = Math.floor((backingH - dh) / 2);

      canvasLayout.srcW = width;
      canvasLayout.srcH = height;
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
        canvasCtx.imageSmoothingQuality = "medium";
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
  const canvas = dom.canvas;
  if (canvasLayout.cssWidth <= 0 || canvasLayout.cssHeight <= 0) return null;
  const rect = canvas.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return null;
  const left = rect.left + canvasLayout.cssLeft;
  const top = rect.top + canvasLayout.cssTop;
  return {
    x: Math.min(1, Math.max(0, (event.clientX - left) / canvasLayout.cssWidth)),
    y: Math.min(1, Math.max(0, (event.clientY - top) / canvasLayout.cssHeight)),
  };
}

/* ---------------------------------------------------------------- 输入 */

let pendingMove: { x: number; y: number } | null = null;
let moveScheduled = false;
let activeButtons = 0;
let wheelAccX = 0;
let wheelAccY = 0;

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

  canvas.addEventListener("mousemove", (event) => {
    if (!stream) return;
    const pos = toRatio(event);
    if (!pos) return;
    pendingMove = pos;
    if (!moveScheduled) {
      moveScheduled = true;
      window.requestAnimationFrame(flushMove);
    }
  });

  canvas.addEventListener("mousedown", (event) => {
    if (!stream) return;
    if (!hasOpenViewerPopover()) {
      playerDockHovered = false;
      collapsePlayerBarNow();
    }
    audioPlayer?.resume();
    canvas.focus();
    // 点击前先立即同步鼠标坐标，防止 rAF 节流导致点在上一帧位置。
    sendExactPosition(event);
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
    sendExactPosition(event);
    const button = event.button === 0 ? "left" : event.button === 1 ? "middle" : "right";
    stream.sendInput({ kind: "mouse_button", button, down: false });
  });

  canvas.addEventListener("contextmenu", (event) => event.preventDefault());

  canvas.addEventListener(
    "wheel",
    (event) => {
      if (!stream) return;
      event.preventDefault();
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
      if (!stream) return;
      // 过滤输入法组合态按键，避免中文输入法敲拼音时漏发原始字母。
      if (event.isComposing || event.key === "Process" || event.keyCode === 229) return;
      if (dom.dialog.open || dom.transferDialog.open) return;
      const target = event.target as HTMLElement | null;
      if (target && ["INPUT", "TEXTAREA", "SELECT"].includes(target.tagName)) return;

      if ((event.metaKey || event.ctrlKey) && event.altKey && event.key.toLowerCase() === "f") {
        event.preventDefault();
        void toggleFullscreen();
        return;
      }
      if (event.key === "F5" || event.key === "F12") return;

      stream.sendInput({ kind: "key", code: event.code, key: event.key, down: true });
      event.preventDefault();
    },
    { capture: true },
  );

  window.addEventListener(
    "keyup",
    (event) => {
      if (!stream) return;
      if (event.isComposing || event.key === "Process" || event.keyCode === 229) return;
      if (dom.dialog.open || dom.transferDialog.open) return;
      const target = event.target as HTMLElement | null;
      if (target && ["INPUT", "TEXTAREA", "SELECT"].includes(target.tagName)) return;
      stream.sendInput({ kind: "key", code: event.code, key: event.key, down: false });
    },
    { capture: true },
  );

  // 窗口失焦（如 Cmd+Tab / Alt+Tab 切走）时释放远端修饰键与鼠标按钮，防止卡键。
  window.addEventListener("blur", () => {
    activeButtons = 0;
    wheelAccX = 0;
    wheelAccY = 0;
    playerVolumeDragging = false;
    playerDockHovered = false;
    collapsePlayerBarNow();
    stream?.releaseModifiers();
  });

  document.addEventListener("visibilitychange", () => {
    if (document.hidden) {
      activeButtons = 0;
      stream?.releaseModifiers();
    }
  });

  dom.inputText.addEventListener("keydown", (event) => {
    if (event.isComposing) return;
    if (event.key === "Escape") {
      dom.textPopover.classList.add("hidden");
      dom.btnTextToggle.classList.remove("active");
      schedulePlayerBarCollapse();
      dom.canvas.focus();
      return;
    }
    if (event.key !== "Enter") return;
    sendCurrentText();
  });
}

function sendCurrentText(): void {
  const value = dom.inputText.value;
  if (!value || !stream) return;
  stream.sendText(value);
  dom.inputText.value = "";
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
  canvasLayout.dirty = true;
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
  canvasLayout.dirty = true;
}

async function exitFullscreenIfNeeded(): Promise<void> {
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
}

async function toggleFullscreen(): Promise<void> {
  if (isTauri) {
    try {
      const win = getCurrentWindow();
      const next = !(await win.isFullscreen());
      await win.setFullscreen(next);
      setFullscreenUi(next);
      return;
    } catch {
      /* 回退到 DOM 全屏 */
    }
  }

  try {
    if (document.fullscreenElement) {
      await document.exitFullscreen();
      setFullscreenUi(false);
    } else {
      await dom.viewer.requestFullscreen();
      setFullscreenUi(true);
    }
  } catch {
    toast("当前窗口不支持全屏切换", "error");
  }
}

/* ----------------------------------------------------------- 窗口控制栏 */

function showWindowControls(osName: string): void {
  if (!isTauri) return;
  const isMac = osName === "macos";
  document.documentElement.classList.toggle("platform-macos", isMac);
  dom.winControlsMac.classList.toggle("hidden", !isMac);
  dom.winControlsWin.classList.toggle("hidden", isMac);
}

function bindWindowControls(): void {
  if (!isTauri) return;
  document.documentElement.classList.add("is-tauri");
  const initialOs = /mac/i.test(navigator.userAgent) ? "macos" : "windows";
  showWindowControls(initialOs);

  const win = getCurrentWindow();
  const syncMaximized = async (): Promise<void> => {
    try {
      document.documentElement.classList.toggle("is-maximized", await win.isMaximized());
    } catch {
      /* 忽略状态查询异常 */
    }
  };
  void syncMaximized();
  void win.onResized(() => void syncMaximized());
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
    void refreshWinServiceStatus();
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

/* ---------------------------------------------------------------- 设置 */

function syncScreensaverFields(): void {
  const enabled = dom.setScreensaverEnabled.checked;
  dom.setScreensaverTimeout.disabled = !enabled;
  dom.screensaverTimeoutField.classList.toggle("is-disabled", !enabled);
}

function syncSlider(
  input: HTMLInputElement,
  label: HTMLElement,
  format: (value: number) => string,
): void {
  const min = Number(input.min || "0");
  const max = Number(input.max || "100");
  const val = Number(input.value || min);
  const pct = max > min ? ((val - min) / (max - min)) * 100 : 0;
  input.style.setProperty("--pct", `${Math.min(100, Math.max(0, pct))}%`);
  label.textContent = format(val);
}

function syncAllSliders(): void {
  syncSlider(dom.setBitrate, dom.valBitrate, (v) => `${v} Mbps`);
  syncSlider(dom.setFps, dom.valFps, (v) => `${v} fps`);
  syncSlider(dom.setWidth, dom.valWidth, (v) => `${v} px`);
  syncSlider(dom.setQuality, dom.valQuality, (v) => `${v}%`);
}

const THEME_CACHE_KEY = "neardesk.theme";
const systemColorScheme = window.matchMedia("(prefers-color-scheme: dark)");

function parseThemePreference(raw: string): ThemePreference {
  if (raw === "light" || raw === "dark") return raw;
  return "system";
}

function resolveEffectiveTheme(pref: ThemePreference): "light" | "dark" {
  if (pref === "light" || pref === "dark") return pref;
  if (nativeSystemTheme) return nativeSystemTheme;
  return systemColorScheme.matches ? "dark" : "light";
}

function activeThemePreference(): ThemePreference {
  return dom.dialog.open ? parseThemePreference(dom.setTheme.value) : settings.theme;
}

function applyTheme(pref: ThemePreference, persistCache = true): void {
  document.documentElement.dataset.theme = resolveEffectiveTheme(pref);
  if (persistCache) {
    try {
      localStorage.setItem(THEME_CACHE_KEY, pref);
    } catch {
      /* 忽略隐私模式等存储限制 */
    }
  }
  if (isTauri) {
    void getCurrentWindow()
      .setTheme(pref === "system" ? null : pref)
      .catch(() => undefined);
    void broadcastTheme(pref).catch(() => undefined);
  }
}

function closeSettingsDialog(): void {
  if (dom.dialog.open) {
    dom.dialog.close();
  }
  applyTheme(settings.theme, false);
}

async function openSettings(): Promise<void> {
  dom.setCodec.value = settings.codec;
  dom.setBitrate.value = String(clampNumber(String(Math.round(settings.bitrate_kbps / 1000)), 20, 2, 100));
  dom.setFps.value = String(clampNumber(String(settings.fps), 60, 15, 60));
  dom.setWidth.value = String(clampNumber(String(settings.max_width), 2560, 640, 3840));
  dom.setQuality.value = String(clampNumber(String(settings.jpeg_quality), 78, 30, 95));
  syncAllSliders();
  dom.setPort.value = String(settings.port);
  dom.setToken.value = settings.token;
  dom.setDownloadDir.value = settings.download_dir;
  dom.setDownloadDir.placeholder = appInfo?.default_download_dir
    ? `默认：${appInfo.default_download_dir}`
    : "默认：下载/NearDesk";
  dom.setTheme.value = settings.theme;
  dom.setSwap.checked = settings.swap_cmd_ctrl;
  dom.setAllowInput.checked = settings.allow_input;
  dom.setEnableAudio.checked = settings.enable_audio;
  dom.setLaunchOnStartup.checked = settings.launch_on_startup;
  dom.setAutoStart.checked = settings.auto_start_host;
  dom.setScreensaverEnabled.checked = settings.screensaver_enabled;
  dom.setScreensaverTimeout.value = String(
    clampNumber(String(settings.screensaver_timeout_secs), 180, 5, 3600),
  );
  syncScreensaverFields();
  renderWinServiceSetting();
  void refreshWinServiceStatus();

  dom.setDisplay.replaceChildren();
  const auto = document.createElement("option");
  auto.value = "";
  auto.textContent = "跟随主显示器";
  dom.setDisplay.appendChild(auto);

  try {
    displays = await listDisplays();
  } catch {
    displays = [];
  }
  for (const display of displays) {
    const option = document.createElement("option");
    option.value = String(display.id);
    option.textContent = `${display.name}（${display.width}×${display.height}）`;
    dom.setDisplay.appendChild(option);
  }
  dom.setDisplay.value = settings.display_id === null ? "" : String(settings.display_id);

  openModalDialog(dom.dialog);
}

function parseCodecPreference(raw: string): VideoCodecPreference {
  if (raw === "h264" || raw === "jpeg") return raw;
  return "auto";
}

async function saveSettingsFromForm(): Promise<void> {
  const wasRunning = snapshot?.running ?? false;
  const bitrateMbps = clampNumber(
    dom.setBitrate.value,
    Math.round(settings.bitrate_kbps / 1000),
    2,
    100,
  );
  settings = {
    codec: parseCodecPreference(dom.setCodec.value),
    bitrate_kbps: bitrateMbps * 1000,
    port: clampNumber(dom.setPort.value, settings.port, 1024, 65535),
    fps: clampNumber(dom.setFps.value, settings.fps, 15, 60),
    max_width: clampNumber(dom.setWidth.value, settings.max_width, 640, 3840),
    jpeg_quality: clampNumber(dom.setQuality.value, settings.jpeg_quality, 30, 95),
    token: dom.setToken.value.trim(),
    download_dir: dom.setDownloadDir.value.trim(),
    swap_cmd_ctrl: dom.setSwap.checked,
    allow_input: dom.setAllowInput.checked,
    enable_audio: dom.setEnableAudio.checked,
    display_id: dom.setDisplay.value ? Number(dom.setDisplay.value) : null,
    auto_start_host: dom.setAutoStart.checked,
    launch_on_startup: dom.setLaunchOnStartup.checked,
    theme: parseThemePreference(dom.setTheme.value),
    screensaver_enabled: dom.setScreensaverEnabled.checked,
    screensaver_timeout_secs: clampNumber(
      dom.setScreensaverTimeout.value,
      settings.screensaver_timeout_secs,
      5,
      3600,
    ),
  };

  applyTheme(settings.theme, true);

  try {
    await saveSettings(settings);
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error), "error");
    return;
  }

  renderHost();
  if (wasRunning) {
    try {
      snapshot = await stopHost();
      snapshot = await startHost(toHostConfig(settings));
      renderHost();
    } catch (error) {
      snapshot = await hostStatus().catch(() => snapshot);
      renderHost();
      toast(`设置已保存，但重启被控服务失败：${error instanceof Error ? error.message : String(error)}`, "error");
      dom.dialog.close();
      return;
    }
  }
  toast("设置已保存");
  dom.dialog.close();
}

/* -------------------------------------------------------------- 启动 */

async function bootstrap(): Promise<void> {
  bindWindowControls();
  bindInputHandlers();

  dom.btnScan.addEventListener("click", () => void refreshPeers());
  dom.btnConnect.addEventListener("click", () => {
    const parsed = parseAddress(dom.inputAddress.value, settings.port);
    if (!parsed) {
      toast("请填写形如 192.168.1.20:9527 的地址", "error");
      return;
    }
    void connectTo([parsed.host], parsed.port, dom.inputToken.value.trim(), parsed.host);
  });
  dom.playerDockHandle.addEventListener("mouseenter", () => {
    if (activeButtons !== 0) return;
    playerDockHovered = true;
    expandPlayerBar();
  });
  dom.playerDockHandle.addEventListener("click", () => {
    expandPlayerBar();
  });
  dom.playerDock.addEventListener("mouseenter", () => {
    if (activeButtons !== 0) return;
    playerDockHovered = true;
    if (dom.playerDock.classList.contains("is-expanded")) {
      cancelPlayerBarCollapse();
    }
  });
  dom.playerDock.addEventListener("mouseleave", () => {
    playerDockHovered = false;
    schedulePlayerBarCollapse();
  });
  dom.playerBar.addEventListener("focusin", () => {
    expandPlayerBar();
  });
  dom.playerBar.addEventListener("focusout", (event) => {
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
  dom.btnDisconnect.addEventListener("click", () => disconnect());
  dom.btnAudio.addEventListener("click", () => {
    if (!audioAvailable || !stream) return;
    audioMuted = !audioMuted;
    audioPlayer?.setMuted(audioMuted);
    if (!audioMuted) {
      audioPlayer?.resume();
    }
    stream.setAudioEnabled(!audioMuted);
    renderAudioControls();
  });
  dom.audioVolume.addEventListener("input", () => {
    const vol = clampNumber(dom.audioVolume.value, 100, 0, 100) / 100;
    if (vol > 0 && audioMuted && audioAvailable && stream) {
      audioMuted = false;
      audioPlayer?.setMuted(false);
      audioPlayer?.resume();
      stream.setAudioEnabled(true);
      renderAudioControls();
    }
    audioPlayer?.setVolume(vol);
  });
  dom.btnKeyframe.addEventListener("click", () => stream?.requestKeyframe());
  dom.btnTextToggle.addEventListener("click", () => {
    const hidden = dom.textPopover.classList.toggle("hidden");
    dom.btnTextToggle.classList.toggle("active", !hidden);
    if (!hidden) {
      dom.filePopover.classList.add("hidden");
      dom.btnFileToggle.classList.remove("active");
      expandPlayerBar();
      dom.inputText.focus();
    } else {
      schedulePlayerBarCollapse();
    }
  });
  dom.btnFileToggle.addEventListener("click", () => {
    const hidden = dom.filePopover.classList.toggle("hidden");
    dom.btnFileToggle.classList.toggle("active", !hidden);
    if (!hidden) {
      dom.textPopover.classList.add("hidden");
      dom.btnTextToggle.classList.remove("active");
      expandPlayerBar();
    } else {
      schedulePlayerBarCollapse();
    }
  });
  dom.btnViewerOpenDir.addEventListener("click", () => {
    void openReceiveDir(settings.download_dir).catch((err) =>
      toast(err instanceof Error ? err.message : String(err), "error"),
    );
  });
  dom.btnViewerPickFiles.addEventListener("click", () => dom.inputViewerFiles.click());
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
    renderHostTransfers();
    openModalDialog(dom.transferDialog);
  });
  dom.btnTransferClose.addEventListener("click", () => {
    if (dom.transferDialog.open) {
      dom.transferDialog.close();
    }
  });
  dom.transferDialog.addEventListener("click", (event) => {
    if (event.target === dom.transferDialog) {
      dom.transferDialog.close();
    }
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
        if (entries.length > 0 && !dom.transferDialog.open) {
          openModalDialog(dom.transferDialog);
        }
      })
      .catch((err) => toast(err instanceof Error ? err.message : String(err), "error"));
  });

  dom.btnHostOpenDir.addEventListener("click", () => {
    void openReceiveDir(settings.download_dir).catch((err) =>
      toast(err instanceof Error ? err.message : String(err), "error"),
    );
  });
  dom.btnHostPickFiles.addEventListener("click", () => dom.inputHostFiles.click());
  dom.btnHostPickDir.addEventListener("click", () => dom.inputHostDir.click());
  dom.inputHostFiles.addEventListener("change", () => {
    if (dom.inputHostFiles.files) {
      sendEntriesFromHost(collectInputFiles(dom.inputHostFiles.files));
      dom.inputHostFiles.value = "";
    }
  });
  dom.inputHostDir.addEventListener("change", () => {
    if (dom.inputHostDir.files) {
      sendEntriesFromHost(collectInputFiles(dom.inputHostDir.files));
      dom.inputHostDir.value = "";
    }
  });
  dom.hostFileBox.addEventListener("dragover", (event) => {
    if (!snapshot?.connected || !isFileDrag(event)) return;
    event.preventDefault();
    dom.hostFileBox.classList.add("drag-over");
  });
  dom.hostFileBox.addEventListener("dragleave", () => {
    dom.hostFileBox.classList.remove("drag-over");
  });
  dom.hostFileBox.addEventListener("drop", (event) => {
    dom.hostFileBox.classList.remove("drag-over");
    if (!snapshot?.connected || !event.dataTransfer) return;
    event.preventDefault();
    void collectDroppedEntries(event.dataTransfer)
      .then((entries) => sendEntriesFromHost(entries))
      .catch((err) => toast(err instanceof Error ? err.message : String(err), "error"));
  });
  dom.btnOpenSettingsDir.addEventListener("click", () => {
    void openReceiveDir(dom.setDownloadDir.value).catch((err) =>
      toast(err instanceof Error ? err.message : String(err), "error"),
    );
  });
  dom.btnSendText.addEventListener("click", () => sendCurrentText());
  dom.btnCopyReceivedText.addEventListener("click", () => {
    const latest = receivedTexts[0];
    if (!latest) return;
    void navigator.clipboard
      ?.writeText(latest)
      .then(() => toast("已复制最新文本"))
      .catch(() => toast("无法访问剪贴板", "error"));
  });
  dom.btnClearReceivedText.addEventListener("click", () => {
    receivedTexts = [];
    renderReceivedTexts();
  });

  const markCanvasDirty = (entries?: ResizeObserverEntry[]): void => {
    if (entries && entries.length > 0) {
      const rect = entries[0].contentRect;
      canvasRectW = rect.width;
      canvasRectH = rect.height;
    } else {
      canvasRectW = 0;
      canvasRectH = 0;
    }
    canvasLayout.dirty = true;
    if (!stream || dom.viewer.classList.contains("hidden")) return;
    if (resizeKeyframeTimer !== null) {
      window.clearTimeout(resizeKeyframeTimer);
    }
    resizeKeyframeTimer = window.setTimeout(() => {
      resizeKeyframeTimer = null;
      if (stream && !dom.viewer.classList.contains("hidden")) {
        stream.requestKeyframe();
      }
    }, 120);
  };
  if (typeof ResizeObserver !== "undefined") {
    const canvasObserver = new ResizeObserver((entries) => markCanvasDirty(entries));
    canvasObserver.observe(dom.canvas);
  }
  window.addEventListener("resize", () => markCanvasDirty());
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
  dom.btnSettings.addEventListener("click", () => void openSettings());
  dom.btnSettingsClose.addEventListener("click", closeSettingsDialog);
  dom.btnSettingsCancel.addEventListener("click", closeSettingsDialog);
  dom.dialog.addEventListener("cancel", (event) => {
    event.preventDefault();
    closeSettingsDialog();
  });
  dom.setTheme.addEventListener("change", () => {
    applyTheme(parseThemePreference(dom.setTheme.value), false);
  });
  systemColorScheme.addEventListener("change", () => {
    nativeSystemTheme = null;
    if (activeThemePreference() === "system") {
      applyTheme("system", false);
    }
  });
  dom.setBitrate.addEventListener("input", () =>
    syncSlider(dom.setBitrate, dom.valBitrate, (v) => `${v} Mbps`),
  );
  dom.setFps.addEventListener("input", () =>
    syncSlider(dom.setFps, dom.valFps, (v) => `${v} fps`),
  );
  dom.setWidth.addEventListener("input", () =>
    syncSlider(dom.setWidth, dom.valWidth, (v) => `${v} px`),
  );
  dom.setQuality.addEventListener("input", () =>
    syncSlider(dom.setQuality, dom.valQuality, (v) => `${v}%`),
  );
  dom.form.addEventListener("submit", (event) => {
    event.preventDefault();
    void saveSettingsFromForm();
  });
  dom.btnMacPermissions.addEventListener("click", () => {
    void openPermissionsWindow().catch((err) =>
      toast(err instanceof Error ? err.message : String(err), "error"),
    );
  });
  window.addEventListener("focus", () => {
    void refreshMacPermissions();
  });
  void onMacosPermissionsChanged((status) => {
    syncMacPermissionsState(status);
  });
  dom.setWinService.addEventListener("change", () => {
    void handleWinServiceToggle(dom.setWinService.checked);
  });
  dom.setScreensaverEnabled.addEventListener("change", syncScreensaverFields);

  try {
    const [info, loaded] = await Promise.all([getAppInfo(), loadSettings()]);
    appInfo = info;
    settings = loaded;
    showWindowControls(info.os);
    applyTheme(settings.theme, true);
  } catch (error) {
    toast(`读取本机信息失败：${String(error)}`, "error");
    applyTheme(settings.theme, false);
  }

  if (isTauri) {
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
        if (settings.theme === "system" && (!dom.dialog.open || dom.setTheme.value === "system")) {
          nativeSystemTheme = payload;
          applyTheme("system", false);
        }
      })
      .catch(() => undefined);
  }

  snapshot = await hostStatus().catch(() => null);
  renderHost();
  renderPeers();

  try {
    const self = await localInfo();
    dom.inputAddress.placeholder = `例如 ${self.address}:${self.port}`;
  } catch {
    /* 忽略：占位符不是关键信息 */
  }

  await onSessionEvent((event) => {
    switch (event.type) {
      case "stats": {
        if (snapshot) snapshot.stats = event.stats;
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

  if (settings.auto_start_host && isTauri) {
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
    if (peers.length === 0) toast("没有发现设备，可尝试在左侧通过 IP 直连");
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error), "error");
  } finally {
    dom.btnScan.disabled = false;
    dom.btnScanText.textContent = "刷新列表";
  }
}

void bootstrap();
