import { getCurrentWindow } from "@tauri-apps/api/window";
import "./styles.css";
import {
  type AppInfo,
  type DisplayDto,
  type InputServiceStatus,
  type Settings,
  type ThemePreference,
  type VideoCodecPreference,
  broadcastSettingsSaved,
  broadcastTheme,
  defaultSettings,
  getAppInfo,
  getInputServiceStatus,
  installInputService,
  isTauri,
  listDisplays,
  loadSettings,
  openReceiveDir,
  saveSettings,
  stopInputService,
} from "./api";
import { clampNumber } from "./format";
import { THEME_CACHE_KEY, bindAuxWindowThemeSync, parseThemePreference } from "./theme-sync";
import { bindReliableWindowDrag } from "./window-drag";

function el<T extends Element>(id: string): T {
  const node = document.getElementById(id);
  if (!node) throw new Error(`缺少元素 #${id}`);
  return node as unknown as T;
}

const dom = {
  titlebar: el<HTMLElement>("settingsTitlebar"),
  winControlsMac: el<HTMLDivElement>("winControlsMac"),
  btnMacClose: el<HTMLButtonElement>("btnMacClose"),
  winControlsWin: el<HTMLDivElement>("winControlsWin"),
  btnWinClose: el<HTMLButtonElement>("btnWinClose"),
  form: el<HTMLFormElement>("settingsForm"),
  btnCancel: el<HTMLButtonElement>("btnSettingsCancel"),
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
  winServiceSetting: el<HTMLLabelElement>("winServiceSetting"),
  winServiceLabel: el<HTMLSpanElement>("winServiceLabel"),
  setWinService: el<HTMLInputElement>("setWinService"),
};

let savedSettings: Settings = { ...defaultSettings };
let appInfo: AppInfo | null = null;
let displays: DisplayDto[] = [];
let winServiceBusy = false;
let didSave = false;

function toast(message: string, kind: "info" | "error" = "info"): void {
  const node = document.createElement("div");
  node.className = `toast ${kind}`;
  node.textContent = message;
  document.body.appendChild(node);
  window.setTimeout(() => node.classList.add("show"), 16);
  window.setTimeout(() => {
    node.classList.remove("show");
    window.setTimeout(() => node.remove(), 220);
  }, kind === "error" ? 4200 : 2400);
}

function showWindowControls(osName: string): void {
  if (!isTauri) return;
  const isMac = osName === "macos";
  document.documentElement.classList.toggle("platform-macos", isMac);
  dom.winControlsMac.classList.toggle("hidden", !isMac);
  dom.winControlsWin.classList.toggle("hidden", isMac);
}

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

function renderWinServiceSetting(): void {
  const show = isTauri && appInfo?.os === "windows";
  dom.winServiceSetting.classList.toggle("hidden", !show);
  if (!show || !appInfo) return;

  const svc: InputServiceStatus = appInfo.input_service;
  dom.setWinService.checked = svc.agent_ready;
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

function previewTheme(pref: ThemePreference): void {
  const effective =
    pref === "light" || pref === "dark"
      ? pref
      : window.matchMedia("(prefers-color-scheme: dark)").matches
        ? "dark"
        : "light";
  document.documentElement.dataset.theme = effective;
  if (isTauri) {
    void broadcastTheme(pref).catch(() => undefined);
  }
}

function closeWindow(restoreTheme: boolean): void {
  if (restoreTheme && !didSave) {
    previewTheme(savedSettings.theme);
    try {
      localStorage.setItem(THEME_CACHE_KEY, savedSettings.theme);
    } catch {
      /* 忽略存储受限 */
    }
  }
  if (isTauri) {
    void getCurrentWindow().close();
  } else {
    window.close();
  }
}

function parseCodecPreference(raw: string): VideoCodecPreference {
  if (raw === "h264" || raw === "jpeg") return raw;
  return "auto";
}

async function populateForm(): Promise<void> {
  const [info, loaded] = await Promise.all([getAppInfo(), loadSettings()]);
  appInfo = info;
  savedSettings = loaded;
  showWindowControls(info.os);

  dom.setCodec.value = loaded.codec;
  dom.setBitrate.value = String(
    clampNumber(String(Math.round(loaded.bitrate_kbps / 1000)), 20, 2, 100),
  );
  dom.setFps.value = String(clampNumber(String(loaded.fps), 60, 15, 60));
  dom.setWidth.value = String(clampNumber(String(loaded.max_width), 2560, 640, 3840));
  dom.setQuality.value = String(clampNumber(String(loaded.jpeg_quality), 78, 30, 95));
  syncAllSliders();

  dom.setPort.value = String(loaded.port);
  dom.setToken.value = loaded.token;
  dom.setDownloadDir.value = loaded.download_dir;
  dom.setDownloadDir.placeholder = info.default_download_dir
    ? `默认：${info.default_download_dir}`
    : "默认：下载/NearDesk";
  dom.setTheme.value = loaded.theme;
  dom.setSwap.checked = loaded.swap_cmd_ctrl;
  dom.setAllowInput.checked = loaded.allow_input;
  dom.setEnableAudio.checked = loaded.enable_audio;
  dom.setLaunchOnStartup.checked = loaded.launch_on_startup;
  dom.setAutoStart.checked = loaded.auto_start_host;
  dom.setScreensaverEnabled.checked = loaded.screensaver_enabled;
  dom.setScreensaverTimeout.value = String(
    clampNumber(String(loaded.screensaver_timeout_secs), 180, 5, 3600),
  );
  syncScreensaverFields();
  renderWinServiceSetting();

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
  dom.setDisplay.value = loaded.display_id === null ? "" : String(loaded.display_id);
}

async function handleSave(): Promise<void> {
  const bitrateMbps = clampNumber(
    dom.setBitrate.value,
    Math.round(savedSettings.bitrate_kbps / 1000),
    2,
    100,
  );
  const next: Settings = {
    codec: parseCodecPreference(dom.setCodec.value),
    bitrate_kbps: bitrateMbps * 1000,
    port: clampNumber(dom.setPort.value, savedSettings.port, 1024, 65535),
    fps: clampNumber(dom.setFps.value, savedSettings.fps, 15, 60),
    max_width: clampNumber(dom.setWidth.value, savedSettings.max_width, 640, 3840),
    jpeg_quality: clampNumber(dom.setQuality.value, savedSettings.jpeg_quality, 30, 95),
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
      savedSettings.screensaver_timeout_secs,
      5,
      3600,
    ),
  };

  try {
    await saveSettings(next);
    savedSettings = next;
    didSave = true;
    try {
      localStorage.setItem(THEME_CACHE_KEY, next.theme);
    } catch {
      /* 忽略存储受限 */
    }
    await broadcastTheme(next.theme);
    await broadcastSettingsSaved(next);
    closeWindow(false);
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error), "error");
  }
}

async function bootstrap(): Promise<void> {
  if (isTauri) {
    document.documentElement.classList.add("is-tauri");
    const initialOs = /mac/i.test(navigator.userAgent) ? "macos" : "windows";
    showWindowControls(initialOs);
  }
  bindAuxWindowThemeSync();
  bindReliableWindowDrag(dom.titlebar, { allowMaximize: false });

  dom.btnMacClose.addEventListener("click", () => closeWindow(true));
  dom.btnWinClose.addEventListener("click", () => closeWindow(true));
  dom.btnCancel.addEventListener("click", () => closeWindow(true));

  window.addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      closeWindow(true);
    }
  });

  dom.setTheme.addEventListener("change", () => {
    previewTheme(parseThemePreference(dom.setTheme.value));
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
  dom.setScreensaverEnabled.addEventListener("change", syncScreensaverFields);
  dom.setWinService.addEventListener("change", () => {
    void handleWinServiceToggle(dom.setWinService.checked);
  });
  dom.btnOpenSettingsDir.addEventListener("click", () => {
    void openReceiveDir(dom.setDownloadDir.value).catch((err) =>
      toast(err instanceof Error ? err.message : String(err), "error"),
    );
  });
  dom.form.addEventListener("submit", (event) => {
    event.preventDefault();
    void handleSave();
  });

  try {
    await populateForm();
    void refreshWinServiceStatus();
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error), "error");
  }
}

void bootstrap();
