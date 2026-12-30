import {
  type MacosPermissionsStatus,
  closePermissionDragHelper,
  getMacosPermissions,
  openSystemSettings,
  relaunchApp,
  resetMacosPermissions,
  revealAppInFinder,
  showPermissionDragHelper,
} from "./api";

function el<T extends Element>(id: string): T {
  const node = document.getElementById(id);
  if (!node) throw new Error(`页面缺少元素 #${id}`);
  return node as unknown as T;
}

export interface PermissionsPanelOptions {
  onStatusChanged: (status: MacosPermissionsStatus) => void;
  toast: (message: string, kind?: "info" | "error") => void;
}

export interface PermissionsPanelController {
  onEnter: () => void;
  onLeave: () => void;
  applyStatus: (status: MacosPermissionsStatus) => void;
  refresh: (notify?: "screen" | "accessibility" | "all") => Promise<void>;
}

export function createPermissionsPanel(
  options: PermissionsPanelOptions,
): PermissionsPanelController {
  const dom = {
    summaryBadge: el<HTMLSpanElement>("permSummaryBadge"),
    kpiRatio: el<HTMLSpanElement>("permKpiRatio"),
    cardScreen: el<HTMLElement>("cardScreen"),
    statusScreen: el<HTMLSpanElement>("statusScreen"),
    noteScreen: el<HTMLSpanElement>("noteScreen"),
    btnCheckScreen: el<HTMLButtonElement>("btnCheckScreen"),
    btnGrantScreen: el<HTMLButtonElement>("btnGrantScreen"),
    cardAccess: el<HTMLElement>("cardAccess"),
    statusAccess: el<HTMLSpanElement>("statusAccess"),
    noteAccess: el<HTMLSpanElement>("noteAccess"),
    btnCheckAccess: el<HTMLButtonElement>("btnCheckAccess"),
    btnGrantAccess: el<HTMLButtonElement>("btnGrantAccess"),
    appPath: el<HTMLElement>("permAppPath"),
    btnRevealApp: el<HTMLButtonElement>("btnRevealApp"),
    btnShowHelper: el<HTMLButtonElement>("btnShowHelper"),
    btnResetPerms: el<HTMLButtonElement>("btnResetPerms"),
    btnCheckAll: el<HTMLButtonElement>("btnCheckAll"),
    btnRelaunch: el<HTMLButtonElement>("btnRelaunch"),
  };

  let currentStatus: MacosPermissionsStatus | null = null;
  let lastTargetKind: "screen" | "accessibility" = "screen";
  let requestedScreenGrant = false;
  let requestedAccessGrant = false;
  let pollTimer: number | null = null;

  function applyStatus(status: MacosPermissionsStatus): void {
    currentStatus = status;

    const grantedCount = Number(status.screen_recording) + Number(status.accessibility);
    dom.kpiRatio.textContent = `${grantedCount} / 2`;
    if (grantedCount === 2) {
      dom.summaryBadge.textContent = "已全部授权";
      dom.summaryBadge.className = "badge on";
    } else {
      dom.summaryBadge.textContent = `已授权 ${grantedCount}/2`;
      dom.summaryBadge.className = "badge error";
    }

    dom.cardScreen.classList.toggle("is-granted", status.screen_recording);
    dom.statusScreen.textContent = status.screen_recording ? "已授权" : "未授权";
    dom.statusScreen.className = `perm-pill ${status.screen_recording ? "ok" : "warn"}`;
    dom.noteScreen.textContent = status.screen_recording
      ? "屏幕采集与系统音频录制均已就绪"
      : requestedScreenGrant
        ? "若已在系统设置中勾选，请点击下方「重启应用生效」"
        : "授权后通常需要重启 NearDesk 生效";
    dom.btnGrantScreen.textContent = status.screen_recording ? "打开设置" : "前往授权";
    dom.btnGrantScreen.className = `btn mini ${status.screen_recording ? "" : "primary"}`;

    dom.cardAccess.classList.toggle("is-granted", status.accessibility);
    dom.statusAccess.textContent = status.accessibility ? "已授权" : "未授权";
    dom.statusAccess.className = `perm-pill ${status.accessibility ? "ok" : "warn"}`;
    dom.noteAccess.textContent = status.accessibility
      ? "远程鼠标与键盘注入控制已就绪"
      : requestedAccessGrant
        ? "若已在系统设置中勾选仍未生效，请点击下方「重启应用生效」"
        : "未授权时仅可观看画面；在系统设置勾选后若未立即生效请重启应用";
    dom.btnGrantAccess.textContent = status.accessibility ? "打开设置" : "前往授权";
    dom.btnGrantAccess.className = `btn mini ${status.accessibility ? "" : "primary"}`;

    const displayPath = status.app_path || "/Applications/NearDesk.app";
    dom.appPath.textContent = displayPath;
    dom.appPath.title = displayPath;

    dom.btnRelaunch.classList.toggle(
      "hidden",
      status.screen_recording && status.accessibility,
    );
  }

  async function refresh(notify?: "screen" | "accessibility" | "all"): Promise<void> {
    try {
      const status = await getMacosPermissions();
      applyStatus(status);
      options.onStatusChanged(status);
      if (notify === "screen") {
        options.toast(
          status.screen_recording
            ? "录屏与系统音频权限：已授权"
            : "录屏与系统音频权限：尚未检测到授权（勾选后需重启生效）",
          status.screen_recording ? "info" : "error",
        );
      } else if (notify === "accessibility") {
        options.toast(
          status.accessibility ? "辅助功能权限：已授权" : "辅助功能权限：尚未检测到授权",
          status.accessibility ? "info" : "error",
        );
      } else if (notify === "all") {
        const done = status.screen_recording && status.accessibility;
        options.toast(done ? "两项系统权限均已就绪" : "已完成检测，请按状态完成剩余授权");
      }
    } catch (err) {
      if (notify) {
        options.toast(err instanceof Error ? err.message : String(err), "error");
      }
    }
  }

  async function grantPermission(kind: "screen" | "accessibility"): Promise<void> {
    lastTargetKind = kind;
    if (kind === "screen") {
      requestedScreenGrant = true;
    } else {
      requestedAccessGrant = true;
    }
    try {
      await openSystemSettings(kind);
      await refresh();
      options.toast(
        kind === "screen"
          ? "已打开「录屏与系统录音」设置，并在下方弹出拖拽浮窗"
          : "已打开「辅助功能」设置，并在下方弹出拖拽浮窗",
      );
    } catch (err) {
      options.toast(err instanceof Error ? err.message : String(err), "error");
    }
  }

  function stopPolling(): void {
    if (pollTimer !== null) {
      window.clearInterval(pollTimer);
      pollTimer = null;
    }
  }

  function onEnter(): void {
    void refresh();
    stopPolling();
    pollTimer = window.setInterval(() => {
      void refresh();
    }, 1500);
  }

  function onLeave(): void {
    stopPolling();
    void closePermissionDragHelper().catch(() => undefined);
  }

  dom.btnCheckScreen.addEventListener("click", () => void refresh("screen"));
  dom.btnCheckAccess.addEventListener("click", () => void refresh("accessibility"));
  dom.btnCheckAll.addEventListener("click", () => void refresh("all"));
  dom.btnGrantScreen.addEventListener("click", () => void grantPermission("screen"));
  dom.btnGrantAccess.addEventListener("click", () => void grantPermission("accessibility"));

  dom.btnShowHelper.addEventListener("click", () => {
    const kind: "screen" | "accessibility" =
      currentStatus && !currentStatus.screen_recording
        ? "screen"
        : currentStatus && !currentStatus.accessibility
          ? "accessibility"
          : lastTargetKind;
    void showPermissionDragHelper(kind).catch((err) =>
      options.toast(err instanceof Error ? err.message : String(err), "error"),
    );
  });

  dom.btnResetPerms.addEventListener("click", () => {
    dom.btnResetPerms.disabled = true;
    void resetMacosPermissions("all")
      .then((status) => {
        requestedScreenGrant = false;
        requestedAccessGrant = false;
        applyStatus(status);
        options.onStatusChanged(status);
        options.toast("已清理旧授权记录，请点击「前往授权」重新添加 NearDesk");
      })
      .catch((err) => options.toast(err instanceof Error ? err.message : String(err), "error"))
      .finally(() => {
        dom.btnResetPerms.disabled = false;
      });
  });

  dom.btnRevealApp.addEventListener("click", () => {
    void revealAppInFinder().catch((err) =>
      options.toast(err instanceof Error ? err.message : String(err), "error"),
    );
  });

  dom.btnRelaunch.addEventListener("click", () => {
    void relaunchApp();
  });

  return {
    onEnter,
    onLeave,
    applyStatus,
    refresh,
  };
}
