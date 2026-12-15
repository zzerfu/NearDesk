import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import "./styles.css";
import {
  type MacosPermissionsStatus,
  getMacosPermissions,
  isTauri,
  onMacosPermissionsChanged,
  revealAppInFinder,
  startDragAppBundle,
} from "./api";
import { bindAuxWindowThemeSync } from "./theme-sync";
import { bindReliableWindowDrag } from "./window-drag";

function el<T extends Element>(id: string): T {
  const node = document.getElementById(id);
  if (!node) throw new Error(`缺少元素 #${id}`);
  return node as unknown as T;
}

const dom = {
  header: el<HTMLElement>("helperHeader"),
  title: el<HTMLSpanElement>("helperTitle"),
  btnClose: el<HTMLButtonElement>("btnHelperClose"),
  dragCard: el<HTMLDivElement>("dragAppCard"),
  appName: el<HTMLSpanElement>("helperAppName"),
  appPath: el<HTMLDivElement>("helperAppPath"),
  statusPill: el<HTMLSpanElement>("helperStatusPill"),
  btnCopy: el<HTMLButtonElement>("btnHelperCopy"),
  btnReveal: el<HTMLButtonElement>("btnHelperReveal"),
};

let currentKind: "screen" | "accessibility" =
  new URLSearchParams(window.location.search).get("kind") === "accessibility"
    ? "accessibility"
    : "screen";
let currentAppPath = "/Applications/NearDesk.app";
let lastStatus: MacosPermissionsStatus | null = null;

function renderHeader(): void {
  dom.title.textContent =
    currentKind === "accessibility"
      ? "将下方软件拖入上方「辅助功能」列表"
      : "将下方软件拖入上方「录屏与系统录音」列表";
}

function renderStatus(status: MacosPermissionsStatus): void {
  lastStatus = status;
  currentAppPath = status.app_path || "/Applications/NearDesk.app";
  dom.appName.textContent = status.app_name || "NearDesk.app";
  dom.appPath.textContent = currentAppPath;
  dom.appPath.title = currentAppPath;

  const granted =
    currentKind === "accessibility" ? status.accessibility : status.screen_recording;
  const label = currentKind === "accessibility" ? "辅助功能" : "录屏权限";
  dom.statusPill.textContent = granted
    ? `${label}：已授权`
    : currentKind === "screen"
      ? `${label}：未授权（拖入并勾选后重启生效）`
      : `${label}：未授权（拖入并勾选即可生效）`;
  dom.statusPill.className = `helper-status ${granted ? "ok" : "warn"}`;
}

async function pollPermissions(): Promise<void> {
  try {
    const status = await getMacosPermissions();
    renderStatus(status);
  } catch {
    /* 忽略轮询失败 */
  }
}

function bindAppBundleDrag(): void {
  let dragState: { startX: number; startY: number; retried: boolean } | null = null;

  const reset = (): void => {
    dragState = null;
    dom.dragCard.classList.remove("is-dragging");
  };

  dom.dragCard.addEventListener("mousedown", (event) => {
    if (event.button !== 0) return;
    event.preventDefault();
    event.stopPropagation();
    dom.dragCard.classList.add("is-dragging");
    dragState = {
      startX: event.clientX,
      startY: event.clientY,
      retried: false,
    };
    if (isTauri) {
      void startDragAppBundle().catch(() => undefined);
    }
  });

  window.addEventListener("mousemove", (event) => {
    if (!dragState) return;
    if ((event.buttons & 1) === 0) {
      reset();
      return;
    }
    const dx = event.clientX - dragState.startX;
    const dy = event.clientY - dragState.startY;
    if (!dragState.retried && dx * dx + dy * dy >= 9) {
      dragState.retried = true;
      if (isTauri) {
        void startDragAppBundle().catch(() => undefined);
      }
    }
  });

  window.addEventListener("mouseup", reset);
  window.addEventListener("blur", reset);
}

async function bootstrap(): Promise<void> {
  if (isTauri) {
    document.documentElement.classList.add("is-tauri");
    if (/mac/i.test(navigator.userAgent)) {
      document.documentElement.classList.add("platform-macos");
    }
  }
  bindAuxWindowThemeSync();
  bindReliableWindowDrag(dom.header, { allowMaximize: false });
  bindAppBundleDrag();
  renderHeader();

  dom.btnClose.addEventListener("click", () => {
    if (isTauri) {
      void getCurrentWindow().close();
    } else {
      window.close();
    }
  });

  dom.btnCopy.addEventListener("click", () => {
    const original = dom.btnCopy.textContent;
    void navigator.clipboard
      ?.writeText(currentAppPath)
      .then(() => {
        dom.btnCopy.textContent = "已复制";
        window.setTimeout(() => {
          dom.btnCopy.textContent = original;
        }, 1400);
      })
      .catch(() => undefined);
  });

  dom.btnReveal.addEventListener("click", () => {
    void revealAppInFinder().catch(() => undefined);
  });

  if (isTauri) {
    await listen<string>("permission-helper-kind", (event) => {
      currentKind = event.payload === "accessibility" ? "accessibility" : "screen";
      renderHeader();
      if (lastStatus) {
        renderStatus(lastStatus);
      }
    });
  }

  await onMacosPermissionsChanged((status) => {
    renderStatus(status);
  });

  await pollPermissions();
  window.setInterval(() => {
    void pollPermissions();
  }, 1200);
}

void bootstrap();
