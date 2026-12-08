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
  type PeerView,
  type Settings,
  type VideoCodecPreference,
  defaultSettings,
  getAppInfo,
  getInputServiceStatus,
  hostStatus,
  installInputService,
  isTauri,
  listDisplays,
  loadSettings,
  localInfo,
  onSessionEvent,
  openSystemSettings,
  saveSettings,
  scanPeers,
  startHost,
  startInputService,
  stopHost,
  toHostConfig,
  uninstallInputService,
} from "./api";
import { PcmAudioPlayer } from "./audio";
import { StreamClient, type WelcomeInfo } from "./stream";

function el<T extends HTMLElement>(id: string): T {
  const node = document.getElementById(id);
  if (!node) throw new Error(`页面缺少元素 #${id}`);
  return node as T;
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
  hostAddressBtn: el<HTMLButtonElement>("hostAddressBtn"),
  hostAddress: el<HTMLElement>("hostAddress"),
  hostPort: el<HTMLElement>("hostPort"),
  hostEncoder: el<HTMLElement>("hostEncoder"),
  hostToken: el<HTMLElement>("hostToken"),
  hostScreen: el<HTMLElement>("hostScreen"),
  permissionHint: el<HTMLParagraphElement>("permissionHint"),
  linkScreen: el<HTMLAnchorElement>("linkScreen"),
  linkAccess: el<HTMLAnchorElement>("linkAccess"),
  winServiceHint: el<HTMLParagraphElement>("winServiceHint"),
  winServiceText: el<HTMLSpanElement>("winServiceText"),
  linkWinServiceAction: el<HTMLAnchorElement>("linkWinServiceAction"),
  winServiceSep: el<HTMLSpanElement>("winServiceSep"),
  linkWinServiceUninstall: el<HTMLAnchorElement>("linkWinServiceUninstall"),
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
  btnAudio: el<HTMLButtonElement>("btnAudio"),
  audioVolume: el<HTMLInputElement>("audioVolume"),
  btnKeyframe: el<HTMLButtonElement>("btnKeyframe"),
  btnTextToggle: el<HTMLButtonElement>("btnTextToggle"),
  textPopover: el<HTMLDivElement>("textPopover"),
  btnFullscreen: el<HTMLButtonElement>("btnFullscreen"),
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
  setSwap: el<HTMLInputElement>("setSwap"),
  setAllowInput: el<HTMLInputElement>("setAllowInput"),
  setEnableAudio: el<HTMLInputElement>("setEnableAudio"),
  setAutoStart: el<HTMLInputElement>("setAutoStart"),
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
let isFullscreenActive = false;
let winServiceBusy = false;
let winServiceMode: "install" | "start" = "install";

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

function osLabel(os: string): string {
  switch (os) {
    case "macos":
      return "macOS";
    case "windows":
      return "Windows";
    case "linux":
      return "Linux";
    default:
      return os || "未知系统";
  }
}

function encoderLabel(encoder: string | null | undefined, format?: string): string {
  switch (encoder) {
    case "h264_videotoolbox":
      return "H.264 (VideoToolbox)";
    case "h264_amf":
      return "H.264 (AMD AMF)";
    case "h264_nvenc":
      return "H.264 (NVENC)";
    case "h264_qsv":
      return "H.264 (Intel QSV)";
    case "h264_mf":
      return "H.264 (MediaFoundation)";
    case "libx264":
      return "H.264 (x264)";
    case "jpeg":
      return "JPEG";
    default:
      return format === "h264" ? "H.264" : "JPEG";
  }
}

function parseAddress(raw: string): { host: string; port: number } | null {
  const trimmed = raw.trim().replace(/^wss?:\/\//i, "").replace(/\/+$/, "");
  if (!trimmed) return null;
  const [host, portText] = trimmed.split(":");
  if (!host) return null;
  const port = portText ? Number(portText) : settings.port;
  if (!Number.isInteger(port) || port <= 0 || port > 65535) return null;
  return { host, port };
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

  const mac = (appInfo?.os ?? "") === "macos";
  const missingScreenPerm = mac && appInfo !== null && !appInfo.screen_capture_granted;
  dom.permissionHint.classList.toggle("hidden", !(mac && (running || missingScreenPerm)));
  if (dom.permissionHint.firstChild?.nodeType === Node.TEXT_NODE) {
    dom.permissionHint.firstChild.textContent = missingScreenPerm
      ? "未授予录屏权限（仅能看到 NearDesk 自身窗口），请授权后重启应用："
      : "首次被控需要系统授权：";
  }
  dom.toggleHost.disabled = !isTauri;
  if (!isTauri) {
    dom.hostState.textContent = "浏览器预览模式，请在 Tauri 窗口中运行被控";
  }
  renderWinServiceHint();
}

function renderWinServiceHint(): void {
  const show = isTauri && appInfo?.os === "windows";
  dom.winServiceHint.classList.toggle("hidden", !show);
  if (!show || !appInfo) return;

  const svc: InputServiceStatus = appInfo.input_service;
  dom.winServiceHint.classList.toggle("ok", svc.agent_ready);
  dom.linkWinServiceAction.classList.toggle("disabled", winServiceBusy);
  dom.linkWinServiceUninstall.classList.toggle("disabled", winServiceBusy);

  if (svc.agent_ready) {
    dom.winServiceText.textContent = "系统服务运行中（支持管理员窗口）· ";
    dom.linkWinServiceAction.classList.add("hidden");
    dom.winServiceSep.classList.add("hidden");
    dom.linkWinServiceUninstall.classList.remove("hidden");
  } else if (svc.installed && !svc.running) {
    winServiceMode = "start";
    dom.winServiceText.textContent = "系统服务未启动（无法控制管理员窗口）：";
    dom.linkWinServiceAction.textContent = "启动服务";
    dom.linkWinServiceAction.classList.remove("hidden");
    dom.winServiceSep.classList.remove("hidden");
    dom.linkWinServiceUninstall.classList.remove("hidden");
  } else if (svc.installed && svc.running) {
    winServiceMode = "install";
    dom.winServiceText.textContent = "系统服务正在启动输入代理，如持续不可用可尝试：";
    dom.linkWinServiceAction.textContent = "修复安装";
    dom.linkWinServiceAction.classList.remove("hidden");
    dom.winServiceSep.classList.remove("hidden");
    dom.linkWinServiceUninstall.classList.remove("hidden");
  } else if (svc.process_elevated) {
    winServiceMode = "install";
    dom.winServiceText.textContent = "当前以管理员权限运行：";
    dom.linkWinServiceAction.textContent = "安装系统服务";
    dom.linkWinServiceAction.classList.remove("hidden");
    dom.winServiceSep.classList.add("hidden");
    dom.linkWinServiceUninstall.classList.add("hidden");
  } else {
    winServiceMode = "install";
    dom.winServiceText.textContent = "未安装系统服务（管理员窗口下键鼠无效）：";
    dom.linkWinServiceAction.textContent = "安装系统服务";
    dom.linkWinServiceAction.classList.remove("hidden");
    dom.winServiceSep.classList.add("hidden");
    dom.linkWinServiceUninstall.classList.add("hidden");
  }
}

async function refreshWinServiceStatus(): Promise<void> {
  if (!isTauri || appInfo?.os !== "windows") return;
  try {
    const status = await getInputServiceStatus();
    if (appInfo) {
      appInfo.input_service = status;
      renderWinServiceHint();
    }
  } catch {
    /* 忽略状态轮询错误 */
  }
}

async function handleWinServiceAction(kind: "action" | "uninstall"): Promise<void> {
  if (winServiceBusy) return;
  winServiceBusy = true;
  renderWinServiceHint();
  try {
    let next: InputServiceStatus;
    if (kind === "uninstall") {
      next = await uninstallInputService();
      toast("已卸载系统输入服务");
    } else if (winServiceMode === "start") {
      next = await startInputService();
      toast(next.agent_ready ? "系统输入服务已启动" : "已发送启动指令，代理准备中");
    } else {
      next = await installInputService();
      toast(next.agent_ready ? "系统输入服务已安装并启动" : "系统输入服务已安装");
    }
    if (appInfo) {
      appInfo.input_service = next;
    }
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error), "error");
    await refreshWinServiceStatus();
  } finally {
    winServiceBusy = false;
    renderWinServiceHint();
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
      void connectTo(peer.address, peer.port, "", peer.name);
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
    void connectTo(peer.address, peer.port, input.value, peer.name);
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

function enterViewer(peerName: string): void {
  dom.welcome.classList.add("hidden");
  dom.viewer.classList.remove("hidden");
  dom.textPopover.classList.add("hidden");
  dom.hudPeer.textContent = peerName;
  dom.hudCodec.textContent = "—";
  dom.hudFps.textContent = "0 fps";
  dom.hudFps.title = "编码发送帧率 / 采集帧率";
  dom.hudKbps.textContent = "0 kbps";
  dom.hudKbps.title = "实际码率 / 目标码率";
  dom.hudLatency.textContent = "— ms";
  dom.hudResolution.textContent = "—";
  audioAvailable = false;
  audioMuted = false;
  renderAudioControls();
}

function renderAudioControls(): void {
  dom.btnAudio.disabled = !audioAvailable;
  dom.audioVolume.disabled = !audioAvailable;
  dom.btnAudio.classList.toggle("muted", !audioAvailable || audioMuted);
  dom.btnAudio.textContent = !audioAvailable ? "无声音" : audioMuted ? "已静音" : "声音";
  dom.btnAudio.title = !audioAvailable
    ? "被控端未开启声音共享"
    : audioMuted
      ? "点击取消静音"
      : "点击静音";
}

function leaveViewer(): void {
  void exitFullscreenIfNeeded();
  audioPlayer?.close();
  audioPlayer = null;
  audioAvailable = false;
  audioMuted = false;
  renderAudioControls();
  dom.viewer.classList.add("hidden");
  dom.textPopover.classList.add("hidden");
  dom.welcome.classList.remove("hidden");
  hideOverlay();
  const canvas = dom.canvas;
  canvas.width = 0;
  canvas.height = 0;
  canvasCtx?.clearRect(0, 0, canvas.width, canvas.height);
}

async function connectTo(address: string, port: number, token: string, name: string): Promise<void> {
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
  const renderResolution = (): void => {
    if (remote.screenWidth <= 0 || remote.screenHeight <= 0) return;
    const source = `${remote.screenWidth} × ${remote.screenHeight}`;
    dom.hudResolution.textContent =
      remote.encodedWidth > 0 &&
      (remote.encodedWidth !== remote.screenWidth || remote.encodedHeight !== remote.screenHeight)
        ? `${source} → ${remote.encodedWidth} × ${remote.encodedHeight}`
        : source;
  };

  const client = new StreamClient({
    onWelcome: (info: WelcomeInfo) => {
      hideOverlay();
      dom.hudPeer.textContent = info.host;
      dom.hudCodec.textContent = encoderLabel(info.encoder, info.format);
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
    },
    onFrame: ({ source, width, height }) => {
      if (width > 0 && height > 0) {
        remote.encodedWidth = width;
        remote.encodedHeight = height;
        renderResolution();
      }
      drawFrame(source, width, height);
    },
    onAudio: (frame) => {
      if (!audioMuted) {
        audioPlayer?.feed(frame.pcm, frame.sampleRate, frame.channels);
      }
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

function drawFrame(source: ImageBitmap | VideoFrame, width: number, height: number): void {
  try {
    const canvas = dom.canvas;
    if (width > 0 && height > 0 && (canvas.width !== width || canvas.height !== height)) {
      canvas.width = width;
      canvas.height = height;
    }
    canvasCtx ??= canvas.getContext("2d", { alpha: false, desynchronized: true });
    if (canvasCtx && canvas.width > 0 && canvas.height > 0) {
      canvasCtx.drawImage(source, 0, 0, canvas.width, canvas.height);
    }
  } finally {
    source.close();
  }
}

/** 画面按 contain 铺在 canvas 里，这里把鼠标坐标还原成相对画面的比例。 */
function toRatio(event: MouseEvent): { x: number; y: number } | null {
  const canvas = dom.canvas;
  if (canvas.width === 0 || canvas.height === 0) return null;
  const rect = canvas.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return null;
  const scale = Math.min(rect.width / canvas.width, rect.height / canvas.height);
  const displayWidth = canvas.width * scale;
  const displayHeight = canvas.height * scale;
  const left = rect.left + (rect.width - displayWidth) / 2;
  const top = rect.top + (rect.height - displayHeight) / 2;
  return {
    x: Math.min(1, Math.max(0, (event.clientX - left) / displayWidth)),
    y: Math.min(1, Math.max(0, (event.clientY - top) / displayHeight)),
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
    if (event.key !== "Enter") return;
    const value = dom.inputText.value;
    if (value && stream) {
      stream.sendText(value);
      dom.inputText.value = "";
    }
  });
}

function setFullscreenUi(active: boolean): void {
  isFullscreenActive = active;
  dom.app.classList.toggle("is-fullscreen", active);
  dom.btnFullscreen.textContent = active ? "退出全屏" : "全屏";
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
  dom.winControlsMac.classList.toggle("hidden", !isMac);
  dom.winControlsWin.classList.toggle("hidden", isMac);
}

function bindWindowControls(): void {
  if (!isTauri) return;
  const initialOs = /mac/i.test(navigator.userAgent) ? "macos" : "windows";
  showWindowControls(initialOs);

  const win = getCurrentWindow();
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

  dom.titlebar.addEventListener("dblclick", (event) => {
    const target = event.target as HTMLElement | null;
    if (!target || target.closest("button, input, select, a")) return;
    void win.toggleMaximize();
  });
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

/* ---------------------------------------------------------------- 设置 */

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

async function openSettings(): Promise<void> {
  dom.setCodec.value = settings.codec;
  dom.setBitrate.value = String(clampNumber(String(Math.round(settings.bitrate_kbps / 1000)), 20, 2, 100));
  dom.setFps.value = String(clampNumber(String(settings.fps), 60, 15, 60));
  dom.setWidth.value = String(clampNumber(String(settings.max_width), 2560, 640, 3840));
  dom.setQuality.value = String(clampNumber(String(settings.jpeg_quality), 78, 30, 95));
  syncAllSliders();
  dom.setPort.value = String(settings.port);
  dom.setToken.value = settings.token;
  dom.setSwap.checked = settings.swap_cmd_ctrl;
  dom.setAllowInput.checked = settings.allow_input;
  dom.setEnableAudio.checked = settings.enable_audio;
  dom.setAutoStart.checked = settings.auto_start_host;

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

  dom.dialog.showModal();
}

function clampNumber(value: string, fallback: number, min: number, max: number): number {
  const parsed = Number(value);
  if (!Number.isFinite(parsed)) return fallback;
  return Math.min(max, Math.max(min, Math.round(parsed)));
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
    swap_cmd_ctrl: dom.setSwap.checked,
    allow_input: dom.setAllowInput.checked,
    enable_audio: dom.setEnableAudio.checked,
    display_id: dom.setDisplay.value ? Number(dom.setDisplay.value) : null,
    auto_start_host: dom.setAutoStart.checked,
  };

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
    const parsed = parseAddress(dom.inputAddress.value);
    if (!parsed) {
      toast("请填写形如 192.168.1.20:9527 的地址", "error");
      return;
    }
    void connectTo(parsed.host, parsed.port, dom.inputToken.value.trim(), parsed.host);
  });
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
    if (!hidden) dom.inputText.focus();
  });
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
  dom.btnSettingsClose.addEventListener("click", () => dom.dialog.close());
  dom.btnSettingsCancel.addEventListener("click", () => dom.dialog.close());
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
  dom.linkScreen.addEventListener("click", (event) => {
    event.preventDefault();
    void openSystemSettings("screen");
  });
  dom.linkAccess.addEventListener("click", (event) => {
    event.preventDefault();
    void openSystemSettings("accessibility");
  });
  dom.linkWinServiceAction.addEventListener("click", (event) => {
    event.preventDefault();
    void handleWinServiceAction("action");
  });
  dom.linkWinServiceUninstall.addEventListener("click", (event) => {
    event.preventDefault();
    void handleWinServiceAction("uninstall");
  });

  try {
    const [info, loaded] = await Promise.all([getAppInfo(), loadSettings()]);
    appInfo = info;
    settings = loaded;
    showWindowControls(info.os);
  } catch (error) {
    toast(`读取本机信息失败：${String(error)}`, "error");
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
        renderHost();
        toast(`${event.peer} 已连接到本机`);
        break;
      }
      case "client_disconnected": {
        if (snapshot) {
          snapshot.connected = false;
          snapshot.client = null;
        }
        renderHost();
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
