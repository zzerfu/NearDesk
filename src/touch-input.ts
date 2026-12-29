/**
 * 移动端触控输入与画布缩放/平移引擎（Android 控制端核心交互）。
 *
 * 支持两种操控模式，可在远控工具栏与设置中随时切换：
 * 1. 触控板模式（默认）：单指滑动相对移动虚拟光标、轻点左键、双击按住拖拽、双指轻点右键、双指滑动滚轮、双指捏合缩放画面；
 * 2. 直接触控模式：点击位置即落点左键、长按右键、单指拖动左键拖拽、双指滑动滚轮、双指捏合缩放画面。
 *
 * 所有坐标最终换算为归一化比例 (0.0 ~ 1.0)，与桌面端协议完全一致。
 */

import type { TouchControlMode } from "./api";
import type { StreamClient } from "./stream";

export interface CanvasLayoutMetrics {
  backingW: number;
  backingH: number;
  dx: number;
  dy: number;
  dw: number;
  dh: number;
  cssLeft: number;
  cssTop: number;
  cssWidth: number;
  cssHeight: number;
}

export interface RenderedVideoRect {
  left: number;
  top: number;
  width: number;
  height: number;
}

/**
 * 计算远端画面在视口（client 坐标系）中的真实绘制矩形。
 *
 * 画布使用 `width: 100%; height: 100%; object-fit: contain`，并且可能带有缩放平移变换。
 * 直接把后备缓冲区内的 `(dx, dy, dw, dh)` 按 `object-fit: contain` 等比投影到实时
 * `canvas.getBoundingClientRect()` 上，避免入场缩放动画、沉浸式状态栏切换、屏幕旋转或
 * 非整数 DPR 期间缓存的 `cssLeft/cssWidth` 与实际渲染区域产生线性偏移。
 */
export function resolveRenderedVideoRect(
  canvas: HTMLCanvasElement,
  layout: CanvasLayoutMetrics,
): RenderedVideoRect | null {
  const rect = canvas.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return null;

  if (layout.backingW > 0 && layout.backingH > 0 && layout.dw > 0 && layout.dh > 0) {
    const fitScale = Math.min(rect.width / layout.backingW, rect.height / layout.backingH);
    const padX = (rect.width - layout.backingW * fitScale) * 0.5;
    const padY = (rect.height - layout.backingH * fitScale) * 0.5;
    return {
      left: rect.left + padX + layout.dx * fitScale,
      top: rect.top + padY + layout.dy * fitScale,
      width: layout.dw * fitScale,
      height: layout.dh * fitScale,
    };
  }

  if (layout.cssWidth <= 0 || layout.cssHeight <= 0) return null;
  return {
    left: rect.left + layout.cssLeft,
    top: rect.top + layout.cssTop,
    width: layout.cssWidth,
    height: layout.cssHeight,
  };
}

export interface TouchInputOptions {
  canvas: HTMLCanvasElement;
  stage: HTMLElement;
  cursorEl: HTMLElement;
  isActive: () => boolean;
  getStream: () => StreamClient | null;
  getMode: () => TouchControlMode;
  getSensitivity: () => number;
  getCanvasLayout: () => CanvasLayoutMetrics;
  /** 返回 true 表示本次触摸仅用于关闭浮层，不向远端发送点击/移动。 */
  onBeforeTouchStart?: () => boolean;
  onInteractionStart: () => void;
  onZoomChange: (scale: number) => void;
  onToggleToolbar: () => void;
}

export interface TouchInputController {
  reset: () => void;
  resetZoom: () => void;
  getZoom: () => number;
  sendRightClick: () => void;
  syncCursorVisual: () => void;
}

const MIN_ZOOM = 1;
const MAX_ZOOM = 4;
const TAP_MAX_MS = 240;
const DIRECT_TAP_MAX_MS = 380;
const LONG_PRESS_MS = 430;
const DOUBLE_TAP_WINDOW_MS = 280;
const MOVE_SLOP_PX = 10;
const PINCH_THRESHOLD_PX = 16;

function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value));
}

function touchDistance(a: Touch, b: Touch): number {
  return Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY);
}

function touchMidpoint(a: Touch, b: Touch): { x: number; y: number } {
  return {
    x: (a.clientX + b.clientX) * 0.5,
    y: (a.clientY + b.clientY) * 0.5,
  };
}

export function createTouchInputController(options: TouchInputOptions): TouchInputController {
  const { canvas, stage, cursorEl } = options;

  let cursorX = 0.5;
  let cursorY = 0.5;
  let hasTouchSession = false;

  // 本地画布缩放与平移（GPU 加速 transform，origin 固定为 0 0 便于坐标精确换算）。
  let zoomScale = 1;
  let panX = 0;
  let panY = 0;

  let pendingMove: { x: number; y: number } | null = null;
  let moveRafId: number | null = null;

  let leftButtonDown = false;
  let wheelAccX = 0;
  let wheelAccY = 0;

  // 手势状态
  let gestureMode:
    | "none"
    | "dismissed"
    | "single"
    | "two-pending"
    | "two-scroll"
    | "two-zoom"
    | "three" = "none";
  let maxTouchCount = 0;
  let gestureStartAt = 0;
  let lastSingleTapEndAt = 0;
  let doubleTapArmed = false;

  // 单指追踪
  let singleStartX = 0;
  let singleStartY = 0;
  let singleLastX = 0;
  let singleLastY = 0;
  let singleTotalTravel = 0;
  let longPressTimer: number | null = null;
  let longPressFired = false;

  // 双指追踪
  let twoStartDist = 0;
  let twoStartScale = 1;
  let twoStartPanX = 0;
  let twoStartPanY = 0;
  let twoStartMidX = 0;
  let twoStartMidY = 0;
  let twoLastMidX = 0;
  let twoLastMidY = 0;
  let twoMaxMove = 0;

  function clearLongPressTimer(): void {
    if (longPressTimer !== null) {
      window.clearTimeout(longPressTimer);
      longPressTimer = null;
    }
  }

  function flushMove(): void {
    moveRafId = null;
    const stream = options.getStream();
    if (pendingMove && stream) {
      stream.sendInput({ kind: "mouse_move", x_ratio: pendingMove.x, y_ratio: pendingMove.y });
    }
    pendingMove = null;
  }

  function scheduleMove(x: number, y: number): void {
    pendingMove = { x, y };
    if (moveRafId === null) {
      moveRafId = window.requestAnimationFrame(flushMove);
    }
  }

  function sendMoveImmediate(x: number, y: number): void {
    pendingMove = null;
    const stream = options.getStream();
    if (!stream) return;
    stream.sendInput({ kind: "mouse_move", x_ratio: x, y_ratio: y });
  }

  function setLeftButton(down: boolean): void {
    const stream = options.getStream();
    if (down === leftButtonDown) return;
    leftButtonDown = down;
    stream?.sendInput({ kind: "mouse_button", button: "left", down });
    cursorEl.classList.toggle("is-dragging", down);
  }

  function sendClick(button: "left" | "right", x: number, y: number): void {
    const stream = options.getStream();
    if (!stream) return;
    sendMoveImmediate(x, y);
    stream.sendInput({ kind: "mouse_button", button, down: true });
    stream.sendInput({ kind: "mouse_button", button, down: false });
  }

  /** 将屏幕触控点映射到远端画面归一化比例（自动计入画布缩放、平移与 object-fit 居中）。 */
  function clientPointToRatio(clientX: number, clientY: number): { x: number; y: number } | null {
    const videoRect = resolveRenderedVideoRect(canvas, options.getCanvasLayout());
    if (!videoRect || videoRect.width <= 0 || videoRect.height <= 0) return null;
    return {
      x: clamp((clientX - videoRect.left) / videoRect.width, 0, 1),
      y: clamp((clientY - videoRect.top) / videoRect.height, 0, 1),
    };
  }

  /** 将远端比例坐标转为相对 stage 容器的 CSS 坐标（用于虚拟光标和点击波纹）。 */
  function ratioToStagePoint(rx: number, ry: number): { x: number; y: number } | null {
    const videoRect = resolveRenderedVideoRect(canvas, options.getCanvasLayout());
    if (!videoRect || videoRect.width <= 0 || videoRect.height <= 0) return null;
    const stageRect = stage.getBoundingClientRect();
    const stageClientW = stage.clientWidth;
    const stageClientH = stage.clientHeight;
    // 若 stage 自身正处于入场/退场 scale 动画中，将视口偏移还原到 stage 本地坐标系。
    const stageScaleX =
      stageClientW > 0 && Math.abs(stageRect.width - stageClientW) > 2
        ? stageRect.width / stageClientW
        : 1;
    const stageScaleY =
      stageClientH > 0 && Math.abs(stageRect.height - stageClientH) > 2
        ? stageRect.height / stageClientH
        : 1;
    return {
      x: (videoRect.left - stageRect.left + rx * videoRect.width) / stageScaleX,
      y: (videoRect.top - stageRect.top + ry * videoRect.height) / stageScaleY,
    };
  }

  function showRipple(stageX: number, stageY: number, kind: "left" | "right"): void {
    const ripple = document.createElement("span");
    ripple.className = `touch-ripple ${kind}`;
    ripple.style.left = `${stageX}px`;
    ripple.style.top = `${stageY}px`;
    stage.appendChild(ripple);
    window.setTimeout(() => ripple.remove(), 420);
  }

  function showRippleAtRatio(rx: number, ry: number, kind: "left" | "right"): void {
    const pt = ratioToStagePoint(rx, ry);
    if (pt) showRipple(pt.x, pt.y, kind);
  }

  function clampPan(nextPanX: number, nextPanY: number, scale: number): { x: number; y: number } {
    if (scale <= 1.001) return { x: 0, y: 0 };
    const stageRect = stage.getBoundingClientRect();
    const minX = stageRect.width * (1 - scale);
    const minY = stageRect.height * (1 - scale);
    return {
      x: clamp(nextPanX, minX, 0),
      y: clamp(nextPanY, minY, 0),
    };
  }

  function applyTransform(): void {
    if (zoomScale <= 1.001) {
      zoomScale = 1;
      panX = 0;
      panY = 0;
      canvas.style.transform = "";
    } else {
      const clamped = clampPan(panX, panY, zoomScale);
      panX = clamped.x;
      panY = clamped.y;
      canvas.style.transform = `translate3d(${panX.toFixed(1)}px, ${panY.toFixed(1)}px, 0) scale(${zoomScale.toFixed(4)})`;
    }
    options.onZoomChange(zoomScale);
    syncCursorVisual();
  }

  function syncCursorVisual(): void {
    const visible =
      options.isActive() &&
      Boolean(options.getStream()) &&
      hasTouchSession &&
      options.getMode() === "trackpad";
    cursorEl.classList.toggle("hidden", !visible);
    if (!visible) return;
    const pt = ratioToStagePoint(cursorX, cursorY);
    if (!pt) {
      cursorEl.classList.add("hidden");
      return;
    }
    cursorEl.style.transform = `translate3d(${pt.x.toFixed(1)}px, ${pt.y.toFixed(1)}px, 0)`;
  }

  function resetZoom(): void {
    zoomScale = 1;
    panX = 0;
    panY = 0;
    applyTransform();
  }

  function reset(): void {
    clearLongPressTimer();
    if (moveRafId !== null) {
      window.cancelAnimationFrame(moveRafId);
      moveRafId = null;
    }
    pendingMove = null;
    if (leftButtonDown) {
      leftButtonDown = false;
      cursorEl.classList.remove("is-dragging");
    }
    wheelAccX = 0;
    wheelAccY = 0;
    gestureMode = "none";
    maxTouchCount = 0;
    doubleTapArmed = false;
    longPressFired = false;
    hasTouchSession = false;
    cursorX = 0.5;
    cursorY = 0.5;
    resetZoom();
    cursorEl.classList.add("hidden");
  }

  function sendRightClick(): void {
    if (!options.isActive() || !options.getStream()) return;
    sendClick("right", cursorX, cursorY);
    showRippleAtRatio(cursorX, cursorY, "right");
  }

  function beginTwoFinger(t0: Touch, t1: Touch): void {
    clearLongPressTimer();
    if (leftButtonDown) {
      setLeftButton(false);
    }
    const mid = touchMidpoint(t0, t1);
    twoStartDist = Math.max(1, touchDistance(t0, t1));
    twoStartScale = zoomScale;
    twoStartPanX = panX;
    twoStartPanY = panY;
    twoStartMidX = mid.x;
    twoStartMidY = mid.y;
    twoLastMidX = mid.x;
    twoLastMidY = mid.y;
    twoMaxMove = 0;
    wheelAccX = 0;
    wheelAccY = 0;
    gestureMode = "two-pending";
  }

  canvas.addEventListener(
    "touchstart",
    (event) => {
      if (!options.isActive() || !options.getStream()) return;
      event.preventDefault();
      hasTouchSession = true;

      if (gestureMode === "none" && options.onBeforeTouchStart?.()) {
        gestureMode = "dismissed";
        return;
      }
      if (gestureMode === "dismissed") return;

      options.onInteractionStart();

      const count = event.touches.length;
      if (count > maxTouchCount) maxTouchCount = count;

      if (count === 1 && gestureMode === "none") {
        const touch = event.touches[0];
        const now = performance.now();
        gestureMode = "single";
        gestureStartAt = now;
        singleStartX = touch.clientX;
        singleStartY = touch.clientY;
        singleLastX = touch.clientX;
        singleLastY = touch.clientY;
        singleTotalTravel = 0;
        longPressFired = false;
        doubleTapArmed =
          options.getMode() === "trackpad" && now - lastSingleTapEndAt <= DOUBLE_TAP_WINDOW_MS;

        if (options.getMode() === "direct") {
          const ratio = clientPointToRatio(touch.clientX, touch.clientY);
          if (ratio) {
            cursorX = ratio.x;
            cursorY = ratio.y;
            sendMoveImmediate(cursorX, cursorY);
          }
          clearLongPressTimer();
          longPressTimer = window.setTimeout(() => {
            longPressTimer = null;
            if (gestureMode !== "single" || singleTotalTravel > MOVE_SLOP_PX) return;
            longPressFired = true;
            sendClick("right", cursorX, cursorY);
            showRippleAtRatio(cursorX, cursorY, "right");
          }, LONG_PRESS_MS);
        } else {
          syncCursorVisual();
        }
        return;
      }

      if (count === 2) {
        gestureStartAt = performance.now();
        beginTwoFinger(event.touches[0], event.touches[1]);
        return;
      }

      if (count >= 3) {
        clearLongPressTimer();
        if (leftButtonDown) setLeftButton(false);
        gestureMode = "three";
        gestureStartAt = performance.now();
      }
    },
    { passive: false },
  );

  canvas.addEventListener(
    "touchmove",
    (event) => {
      if (!options.isActive() || !options.getStream()) return;
      event.preventDefault();
      if (gestureMode === "dismissed") return;

      if (gestureMode === "single" && event.touches.length === 1) {
        const touch = event.touches[0];
        const dx = touch.clientX - singleLastX;
        const dy = touch.clientY - singleLastY;
        singleLastX = touch.clientX;
        singleLastY = touch.clientY;
        singleTotalTravel += Math.hypot(dx, dy);

        if (options.getMode() === "trackpad") {
          if (doubleTapArmed && !leftButtonDown && singleTotalTravel > 6) {
            // 双击按住后拖动 = 左键拖拽（类似笔记本触控板拖拽窗口/框选）。
            sendMoveImmediate(cursorX, cursorY);
            setLeftButton(true);
          }
          const layout = options.getCanvasLayout();
          const videoRect = resolveRenderedVideoRect(canvas, layout);
          const baseW = Math.max(240, videoRect ? videoRect.width : layout.cssWidth * zoomScale);
          const baseH = Math.max(180, videoRect ? videoRect.height : layout.cssHeight * zoomScale);
          const sens = clamp(options.getSensitivity(), 0.4, 3.5);
          cursorX = clamp(cursorX + (dx * sens) / baseW, 0, 1);
          cursorY = clamp(cursorY + (dy * sens) / baseH, 0, 1);
          scheduleMove(cursorX, cursorY);
          syncCursorVisual();
        } else {
          if (longPressFired) return;
          const distFromStart = Math.hypot(
            touch.clientX - singleStartX,
            touch.clientY - singleStartY,
          );
          if (distFromStart > MOVE_SLOP_PX) {
            clearLongPressTimer();
            if (!leftButtonDown) {
              setLeftButton(true);
            }
          }
          const ratio = clientPointToRatio(touch.clientX, touch.clientY);
          if (ratio) {
            cursorX = ratio.x;
            cursorY = ratio.y;
            scheduleMove(cursorX, cursorY);
          }
        }
        return;
      }

      if (
        (gestureMode === "two-pending" ||
          gestureMode === "two-scroll" ||
          gestureMode === "two-zoom") &&
        event.touches.length === 2
      ) {
        const t0 = event.touches[0];
        const t1 = event.touches[1];
        const dist = Math.max(1, touchDistance(t0, t1));
        const mid = touchMidpoint(t0, t1);
        const moveFromStart = Math.hypot(mid.x - twoStartMidX, mid.y - twoStartMidY);
        twoMaxMove = Math.max(twoMaxMove, moveFromStart);

        if (gestureMode === "two-pending") {
          const pinchDelta = Math.abs(dist - twoStartDist);
          if (pinchDelta >= PINCH_THRESHOLD_PX || zoomScale > 1.05) {
            gestureMode = "two-zoom";
          } else if (moveFromStart >= 10) {
            gestureMode = "two-scroll";
          }
        }

        if (gestureMode === "two-zoom") {
          const nextScale = clamp(twoStartScale * (dist / twoStartDist), MIN_ZOOM, MAX_ZOOM);
          const stageRect = stage.getBoundingClientRect();
          const anchorX = twoStartMidX - stageRect.left;
          const anchorY = twoStartMidY - stageRect.top;
          const curMidX = mid.x - stageRect.left;
          const curMidY = mid.y - stageRect.top;
          const ratio = nextScale / twoStartScale;
          zoomScale = nextScale;
          panX = curMidX - (anchorX - twoStartPanX) * ratio;
          panY = curMidY - (anchorY - twoStartPanY) * ratio;
          applyTransform();
        } else if (gestureMode === "two-scroll") {
          const stepX = mid.x - twoLastMidX;
          const stepY = mid.y - twoLastMidY;
          // 移动端自然滚动方向：双指向上滑动页面向下滚动（delta_y 为负）。
          wheelAccY += stepY / 18;
          wheelAccX += stepX / 18;
          const deltaY = Math.trunc(wheelAccY);
          const deltaX = Math.trunc(wheelAccX);
          if (deltaX !== 0 || deltaY !== 0) {
            wheelAccY -= deltaY;
            wheelAccX -= deltaX;
            options.getStream()?.sendInput({
              kind: "mouse_wheel",
              delta_x: deltaX,
              delta_y: deltaY,
            });
          }
        }

        twoLastMidX = mid.x;
        twoLastMidY = mid.y;
      }
    },
    { passive: false },
  );

  const finishTouches = (event: TouchEvent): void => {
    if (!options.isActive()) return;
    event.preventDefault();
    const remaining = event.touches.length;
    const elapsed = performance.now() - gestureStartAt;

    if (remaining === 0) {
      if (gestureMode === "dismissed") {
        gestureMode = "none";
        maxTouchCount = 0;
        return;
      }
      clearLongPressTimer();
      if (gestureMode === "single") {
        if (leftButtonDown) {
          sendMoveImmediate(cursorX, cursorY);
          setLeftButton(false);
          lastSingleTapEndAt = 0;
        } else if (
          !longPressFired &&
          singleTotalTravel <= MOVE_SLOP_PX &&
          elapsed <= (options.getMode() === "trackpad" ? TAP_MAX_MS : DIRECT_TAP_MAX_MS)
        ) {
          sendClick("left", cursorX, cursorY);
          showRippleAtRatio(cursorX, cursorY, "left");
          lastSingleTapEndAt = performance.now();
        } else {
          lastSingleTapEndAt = 0;
        }
      } else if (
        gestureMode === "two-pending" &&
        maxTouchCount === 2 &&
        twoMaxMove <= 16 &&
        elapsed <= 280
      ) {
        if (options.getMode() === "direct") {
          const ratio = clientPointToRatio(twoStartMidX, twoStartMidY);
          if (ratio) {
            cursorX = ratio.x;
            cursorY = ratio.y;
          }
        }
        sendClick("right", cursorX, cursorY);
        showRippleAtRatio(cursorX, cursorY, "right");
      } else if (gestureMode === "three" && maxTouchCount >= 3 && elapsed <= 320) {
        options.onToggleToolbar();
      }

      if (leftButtonDown) {
        setLeftButton(false);
      }
      gestureMode = "none";
      maxTouchCount = 0;
      doubleTapArmed = false;
      longPressFired = false;
      wheelAccX = 0;
      wheelAccY = 0;
    } else if (remaining === 1 && (gestureMode === "two-zoom" || gestureMode === "two-scroll")) {
      // 双指抬起一只手指时不误触单指点击，保持等待全部抬起。
      clearLongPressTimer();
    }
  };

  canvas.addEventListener("touchend", finishTouches, { passive: false });
  canvas.addEventListener("touchcancel", () => {
    clearLongPressTimer();
    if (leftButtonDown) setLeftButton(false);
    gestureMode = "none";
    maxTouchCount = 0;
    doubleTapArmed = false;
    longPressFired = false;
  });

  return {
    reset,
    resetZoom,
    getZoom: () => zoomScale,
    sendRightClick,
    syncCursorVisual,
  };
}
