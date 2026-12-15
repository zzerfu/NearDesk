import { getCurrentWindow } from "@tauri-apps/api/window";
import { isTauri, startWindowDrag } from "./api";

const INTERACTIVE_SELECTOR = "button, a, input, select, textarea, label, [data-no-drag]";

export interface WindowDragOptions {
  allowMaximize?: boolean;
}

/**
 * 统一的可靠窗口拖动绑定。
 *
 * 相比 Tauri 默认的 `data-tauri-drag-region`：
 * 1. 覆盖整个标题栏/拖动区（含图标、状态徽章与内边距），自动排除按钮与输入控件；
 * 2. 在 macOS 走自定义 `start_window_drag`，即使 WKWebView IPC 晚于 AppKit 事件分发也会合成合法事件；
 * 3. 如果因双击后立刻拖动或首次聚焦瞬间未进入系统拖动，检测到左键按住移动 >= 4px 时自动补发一次拖动。
 */
export function bindReliableWindowDrag(
  root: HTMLElement,
  options: WindowDragOptions = {},
): void {
  if (!isTauri) return;

  const allowMaximize = options.allowMaximize ?? false;
  let state: {
    startX: number;
    startY: number;
    detail: number;
    retried: boolean;
    moved: boolean;
  } | null = null;

  const clearState = (): void => {
    state = null;
  };

  root.addEventListener("mousedown", (event) => {
    if (event.button !== 0) return;
    const target = event.target as HTMLElement | null;
    if (!target || target.closest(INTERACTIVE_SELECTOR)) return;

    event.preventDefault();
    state = {
      startX: event.clientX,
      startY: event.clientY,
      detail: event.detail,
      retried: false,
      moved: false,
    };

    // 单击（以及三击以上）立即发起原生拖动；双击先等待看用户是松手最大化还是按住拖动。
    if (event.detail !== 2 || !allowMaximize) {
      void startWindowDrag().catch(() => undefined);
    }
  });

  window.addEventListener("mousemove", (event) => {
    if (!state) return;
    if ((event.buttons & 1) === 0) {
      clearState();
      return;
    }
    const dx = event.clientX - state.startX;
    const dy = event.clientY - state.startY;
    if (dx * dx + dy * dy < 16) return;

    state.moved = true;
    if (!state.retried) {
      state.retried = true;
      void startWindowDrag().catch(() => undefined);
    }
  });

  window.addEventListener("mouseup", (event) => {
    if (!state || event.button !== 0) return;
    const current = state;
    clearState();
    if (allowMaximize && current.detail === 2 && !current.moved) {
      void getCurrentWindow().toggleMaximize().catch(() => undefined);
    }
  });

  window.addEventListener("blur", clearState);
}
