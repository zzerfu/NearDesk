import {
  type AppInfo,
  type DisplayDto,
  type InputServiceStatus,
  type Settings,
  type ThemePreference,
  type TouchControlMode,
  type VideoCodecPreference,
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
import { parseThemePreference } from "./theme-sync";

function el<T extends Element>(id: string): T {
  const node = document.getElementById(id);
  if (!node) throw new Error(`页面缺少元素 #${id}`);
  return node as unknown as T;
}

export interface SettingsPanelOptions {
  getAppInfo: () => AppInfo | null;
  getSettings: () => Settings;
  onPreviewTheme: (pref: ThemePreference) => void;
  onRestoreTheme: () => void;
  confirmBeforeSave: (prev: Settings, next: Settings) => Promise<boolean>;
  onSaved: (next: Settings) => Promise<void>;
  onClose: () => void;
  toast: (message: string, kind?: "info" | "error") => void;
}

export interface SettingsPanelController {
  onEnter: () => Promise<void>;
  onLeave: () => void;
}

export function createSettingsPanel(options: SettingsPanelOptions): SettingsPanelController {
  const dom = {
    view: el<HTMLElement>("settingsView"),
    form: el<HTMLFormElement>("settingsForm"),
    btnCancel: el<HTMLButtonElement>("btnSettingsCancel"),
    btnSave: el<HTMLButtonElement>("btnSettingsSave"),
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
    setMuteHostAudio: el<HTMLInputElement>("setMuteHostAudio"),
    setLaunchOnStartup: el<HTMLInputElement>("setLaunchOnStartup"),
    setAutoStart: el<HTMLInputElement>("setAutoStart"),
    setTheme: el<HTMLSelectElement>("setTheme"),
    setScreensaverEnabled: el<HTMLInputElement>("setScreensaverEnabled"),
    setScreensaverTimeout: el<HTMLInputElement>("setScreensaverTimeout"),
    screensaverTimeoutField: el<HTMLLabelElement>("screensaverTimeoutField"),
    winServiceSetting: el<HTMLLabelElement>("winServiceSetting"),
    winServiceLabel: el<HTMLSpanElement>("winServiceLabel"),
    setWinService: el<HTMLInputElement>("setWinService"),
    setTouchMode: el<HTMLSelectElement>("setTouchMode"),
    setTouchSensitivity: el<HTMLInputElement>("setTouchSensitivity"),
    valTouchSensitivity: el<HTMLSpanElement>("valTouchSensitivity"),
    settingsTitle: el<HTMLHeadingElement>("settingsTitle"),
    settingsNetGroupLabel: el<HTMLDivElement>("settingsNetGroupLabel"),
    settingsControlGroupLabel: el<HTMLDivElement>("settingsControlGroupLabel"),
  };

  let displays: DisplayDto[] = [];
  let winServiceBusy = false;
  let saving = false;
  let themePreviewDirty = false;
  let enterToken = 0;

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
    syncSlider(dom.setTouchSensitivity, dom.valTouchSensitivity, (v) => `${v.toFixed(1)}×`);
  }

  function parseTouchMode(raw: string): TouchControlMode {
    return raw === "direct" ? "direct" : "trackpad";
  }

  function syncControllerOnlyLabels(): void {
    const info = options.getAppInfo();
    const controllerOnly = info ? !info.host_supported || info.os === "android" : false;
    const title = controllerOnly ? "控制端设置" : "被控端设置";
    dom.settingsTitle.textContent = title;
    dom.view.setAttribute("aria-label", title);
    dom.settingsNetGroupLabel.textContent = controllerOnly ? "文件接收" : "网络与显示";
    dom.settingsControlGroupLabel.textContent = controllerOnly ? "外观偏好" : "控制选项";
  }

  function renderWinServiceSetting(): void {
    const info = options.getAppInfo();
    const show = isTauri && info?.os === "windows";
    dom.winServiceSetting.classList.toggle("hidden", !show);
    if (!show || !info) return;

    const svc: InputServiceStatus = info.input_service;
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
    const info = options.getAppInfo();
    if (!isTauri || info?.os !== "windows") return;
    try {
      const status = await getInputServiceStatus();
      const latest = options.getAppInfo();
      if (latest) {
        latest.input_service = status;
        renderWinServiceSetting();
      }
    } catch {
      /* 忽略状态轮询错误 */
    }
  }

  async function handleWinServiceToggle(desired: boolean): Promise<void> {
    const info = options.getAppInfo();
    if (winServiceBusy || !info) {
      renderWinServiceSetting();
      return;
    }
    winServiceBusy = true;
    renderWinServiceSetting();
    try {
      let next: InputServiceStatus;
      if (desired) {
        next = await installInputService();
        options.toast(next.agent_ready ? "已开启管理员窗口支持" : "系统输入服务已更新并启动");
      } else {
        next = await stopInputService();
        options.toast("已关闭管理员窗口支持");
      }
      info.input_service = next;
    } catch (error) {
      options.toast(error instanceof Error ? error.message : String(error), "error");
      await refreshWinServiceStatus();
    } finally {
      winServiceBusy = false;
      renderWinServiceSetting();
    }
  }

  function parseCodecPreference(raw: string): VideoCodecPreference {
    if (raw === "h264" || raw === "jpeg") return raw;
    return "auto";
  }

  function applySettingsToForm(loaded: Settings): void {
    const info = options.getAppInfo();
    dom.setCodec.value = loaded.codec;
    dom.setBitrate.value = String(
      clampNumber(String(Math.round(loaded.bitrate_kbps / 1000)), 20, 2, 100),
    );
    dom.setFps.value = String(clampNumber(String(loaded.fps), 60, 15, 60));
    dom.setWidth.value = String(clampNumber(String(loaded.max_width), 2560, 640, 3840));
    dom.setQuality.value = String(clampNumber(String(loaded.jpeg_quality), 78, 30, 95));
    dom.setTouchMode.value = parseTouchMode(loaded.touch_mode);
    const sens = Number.isFinite(loaded.touch_sensitivity)
      ? Math.min(3, Math.max(0.5, loaded.touch_sensitivity))
      : 1.2;
    dom.setTouchSensitivity.value = sens.toFixed(1);
    syncAllSliders();
    syncControllerOnlyLabels();

    dom.setPort.value = String(loaded.port);
    dom.setToken.value = loaded.token;
    dom.setDownloadDir.value = loaded.download_dir;
    dom.setDownloadDir.placeholder = info?.default_download_dir
      ? `默认：${info.default_download_dir}`
      : "默认：下载/NearDesk";
    dom.setTheme.value = loaded.theme;
    dom.setSwap.checked = loaded.swap_cmd_ctrl;
    dom.setAllowInput.checked = loaded.allow_input;
    dom.setEnableAudio.checked = loaded.enable_audio;
    dom.setMuteHostAudio.checked = loaded.mute_host_audio;
    dom.setLaunchOnStartup.checked = loaded.launch_on_startup;
    dom.setAutoStart.checked = loaded.auto_start_host;
    dom.setScreensaverEnabled.checked = loaded.screensaver_enabled;
    dom.setScreensaverTimeout.value = String(
      clampNumber(String(loaded.screensaver_timeout_secs), 180, 5, 3600),
    );
    syncScreensaverFields();
    renderWinServiceSetting();
  }

  function renderDisplayOptions(selectedDisplayId: number | null): void {
    dom.setDisplay.replaceChildren();
    const auto = document.createElement("option");
    auto.value = "";
    auto.textContent = "跟随主显示器";
    dom.setDisplay.appendChild(auto);

    for (const display of displays) {
      const option = document.createElement("option");
      option.value = String(display.id);
      option.textContent = `${display.name}（${display.width}×${display.height}${display.is_primary ? " · 主屏" : ""}）`;
      dom.setDisplay.appendChild(option);
    }
    const targetValue = selectedDisplayId === null ? "" : String(selectedDisplayId);
    const hasOption =
      targetValue === "" || displays.some((display) => String(display.id) === targetValue);
    dom.setDisplay.value = hasOption ? targetValue : "";
  }

  async function onEnter(): Promise<void> {
    const token = ++enterToken;
    themePreviewDirty = false;

    const current = options.getSettings();
    applySettingsToForm(current);
    renderDisplayOptions(current.display_id);

    try {
      const info = options.getAppInfo();
      const hostSupported = info ? info.host_supported && info.os !== "android" : true;
      const [loaded, displayList] = await Promise.all([
        loadSettings().catch(() => current),
        hostSupported ? listDisplays().catch(() => displays) : Promise.resolve<DisplayDto[]>([]),
      ]);
      if (token !== enterToken) return;
      displays = displayList;
      applySettingsToForm(loaded);
      renderDisplayOptions(loaded.display_id);
      void refreshWinServiceStatus();
    } catch (error) {
      options.toast(error instanceof Error ? error.message : String(error), "error");
    }
  }

  function onLeave(): void {
    enterToken += 1;
    if (themePreviewDirty) {
      themePreviewDirty = false;
      options.onRestoreTheme();
    }
  }

  async function handleSave(): Promise<void> {
    if (saving) return;
    saving = true;
    dom.btnSave.disabled = true;
    const savedSettings = options.getSettings();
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
      mute_host_audio: dom.setMuteHostAudio.checked,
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
      touch_mode: parseTouchMode(dom.setTouchMode.value),
      touch_sensitivity: (() => {
        const parsed = Number(dom.setTouchSensitivity.value);
        if (!Number.isFinite(parsed)) return savedSettings.touch_sensitivity ?? 1.2;
        return Math.round(Math.min(3, Math.max(0.5, parsed)) * 10) / 10;
      })(),
    };

    try {
      const confirmed = await options.confirmBeforeSave(savedSettings, next);
      if (!confirmed) return;
      await saveSettings(next);
      themePreviewDirty = false;
      await options.onSaved(next);
      options.onClose();
    } catch (error) {
      options.toast(error instanceof Error ? error.message : String(error), "error");
    } finally {
      saving = false;
      dom.btnSave.disabled = false;
    }
  }

  dom.btnCancel.addEventListener("click", () => {
    if (themePreviewDirty) {
      themePreviewDirty = false;
      options.onRestoreTheme();
    }
    options.onClose();
  });

  dom.setTheme.addEventListener("change", () => {
    themePreviewDirty = true;
    options.onPreviewTheme(parseThemePreference(dom.setTheme.value));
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
  dom.setTouchSensitivity.addEventListener("input", () =>
    syncSlider(dom.setTouchSensitivity, dom.valTouchSensitivity, (v) => `${v.toFixed(1)}×`),
  );
  dom.setScreensaverEnabled.addEventListener("change", syncScreensaverFields);
  dom.setWinService.addEventListener("change", () => {
    void handleWinServiceToggle(dom.setWinService.checked);
  });
  dom.btnOpenSettingsDir.addEventListener("click", () => {
    void openReceiveDir(dom.setDownloadDir.value).catch((err) =>
      options.toast(err instanceof Error ? err.message : String(err), "error"),
    );
  });
  dom.form.addEventListener("submit", (event) => {
    event.preventDefault();
    void handleSave();
  });

  return {
    onEnter,
    onLeave,
  };
}
