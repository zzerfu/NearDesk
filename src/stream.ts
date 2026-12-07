/**
 * 主控端 WebSocket 客户端。
 *
 * 协议见 crates/neardesk-protocol：
 * - 文本帧：JSON 控制消息（握手 / 输入 / 心跳 / 统计）
 * - 二进制帧：28 字节头 + JPEG 载荷
 *
 * 这个文件只负责收发与解码，UI 与输入采集在 main.ts。
 */

const FRAME_MAGIC = 0x4e44;
const FRAME_HEADER_LEN = 28;
const PROTOCOL_VERSION = 1;
const HANDSHAKE_TIMEOUT_MS = 6000;
const PING_INTERVAL_MS = 3000;

export interface WelcomeInfo {
  host: string;
  os: string;
  screen: { width: number; height: number; scale_factor: number };
  fps: number;
  format: string;
}

export interface WireStats {
  fps: number;
  kbps: number;
  frames: number;
  dropped: number;
}

export interface FrameInfo {
  bitmap: ImageBitmap;
  width: number;
  height: number;
  keyframe: boolean;
}

export interface StreamHandlers {
  onWelcome?: (info: WelcomeInfo) => void;
  onFrame?: (frame: FrameInfo) => void;
  onStats?: (stats: WireStats) => void;
  onLatency?: (ms: number) => void;
  onClosed?: (reason: string) => void;
}

const REJECT_TEXT: Record<string, string> = {
  bad_token: "连接密码不正确",
  busy: "对方正在被其它设备控制",
  version_mismatch: "两端协议版本不兼容，请使用同一版本",
  shutting_down: "对方正在关闭被控服务",
  unavailable: "对方无法采集画面，请检查录屏权限",
};

function rejectText(reason: string): string {
  return REJECT_TEXT[reason] ?? `对方拒绝了连接（${reason}）`;
}

export class StreamClient {
  private socket: WebSocket | null = null;
  private handlers: StreamHandlers;
  private pendingFrame: ArrayBuffer | null = null;
  private decoding = false;
  private pingTimer: number | null = null;
  private handshakeTimer: number | null = null;
  private pendingConnect: { resolve: () => void; reject: (error: Error) => void } | null = null;
  private closed = false;

  constructor(handlers: StreamHandlers) {
    this.handlers = handlers;
  }

  /** 建立连接并在收到 Welcome 后 resolve。 */
  connect(url: string, token: string, clientName: string): Promise<void> {
    this.closed = false;
    return new Promise<void>((resolve, reject) => {
      this.pendingConnect = { resolve, reject };

      let socket: WebSocket;
      try {
        socket = new WebSocket(url);
      } catch (error) {
        this.pendingConnect = null;
        reject(new Error(`无法创建 WebSocket：${String(error)}`));
        return;
      }
      socket.binaryType = "arraybuffer";
      this.socket = socket;

      this.handshakeTimer = window.setTimeout(() => {
        this.closed = true;
        this.fail(new Error("连接超时，对方没有响应握手"), false);
      }, HANDSHAKE_TIMEOUT_MS);

      socket.onopen = () => {
        socket.send(
          JSON.stringify({
            t: "hello",
            version: PROTOCOL_VERSION,
            client: clientName,
            token,
          }),
        );
      };

      socket.onmessage = (event) => {
        if (typeof event.data === "string") {
          this.handleText(event.data);
        } else if (event.data instanceof ArrayBuffer) {
          this.queueFrame(event.data);
        }
      };

      socket.onerror = () => {
        const wasConnecting = this.pendingConnect !== null;
        if (wasConnecting) {
          this.closed = true;
        }
        this.fail(
          new Error("网络连接异常，请确认对方开启了被控服务且防火墙已放行"),
          !wasConnecting,
        );
      };

      socket.onclose = (event) => {
        this.handleClose(event.reason || "连接已关闭");
      };
    });
  }

  get connected(): boolean {
    return this.socket?.readyState === WebSocket.OPEN;
  }

  requestKeyframe(): void {
    this.sendJson({ t: "request_keyframe" });
  }

  sendText(content: string): void {
    if (!content) return;
    this.sendJson({ t: "input", event: { kind: "text", content } });
  }

  sendClipboard(text: string): void {
    this.sendJson({ t: "clipboard", text });
  }

  releaseModifiers(): void {
    this.sendJson({ t: "input", event: { kind: "release_modifiers" } });
  }

  sendInput(event: Record<string, unknown>): void {
    this.sendJson({ t: "input", event });
  }

  disconnect(reason = "用户主动断开"): void {
    if (this.socket?.readyState === WebSocket.OPEN) {
      this.releaseModifiers();
      this.sendJson({ t: "bye", reason });
      this.socket.close();
    }
    this.fail(new Error(reason), false);
    this.handleClose(reason);
  }

  private sendJson(payload: Record<string, unknown>): void {
    if (this.socket?.readyState !== WebSocket.OPEN) return;
    this.socket.send(JSON.stringify(payload));
  }

  private handleText(raw: string): void {
    let message: Record<string, unknown>;
    try {
      message = JSON.parse(raw) as Record<string, unknown>;
    } catch {
      return;
    }

    switch (message.t) {
      case "welcome": {
        if (this.handshakeTimer !== null) {
          window.clearTimeout(this.handshakeTimer);
          this.handshakeTimer = null;
        }
        this.pendingConnect?.resolve();
        this.pendingConnect = null;
        this.startPing();
        this.handlers.onWelcome?.({
          host: String(message.host ?? "未知设备"),
          os: String(message.os ?? ""),
          screen: message.screen as WelcomeInfo["screen"],
          fps: Number(message.fps ?? 30),
          format: String(message.format ?? "jpeg"),
        });
        break;
      }
      case "reject": {
        const reason = String(message.reason ?? "unknown");
        const text = rejectText(reason);
        const wasConnecting = this.pendingConnect !== null;
        if (wasConnecting) {
          this.closed = true;
        }
        this.fail(new Error(text), !wasConnecting);
        break;
      }
      case "stats": {
        this.handlers.onStats?.({
          fps: Number(message.fps ?? 0),
          kbps: Number(message.kbps ?? 0),
          frames: Number(message.frames ?? 0),
          dropped: Number(message.dropped ?? 0),
        });
        break;
      }
      case "pong": {
        const sentAt = Number(message.ts_ms ?? 0);
        if (sentAt > 0) {
          this.handlers.onLatency?.(Math.max(0, Date.now() - sentAt));
        }
        break;
      }
      case "bye": {
        this.handleClose(String(message.reason ?? "对方主动断开"));
        break;
      }
      default:
        break;
    }
  }

  private startPing(): void {
    if (this.pingTimer !== null) return;
    this.pingTimer = window.setInterval(() => {
      this.sendJson({ t: "ping", ts_ms: Date.now() });
    }, PING_INTERVAL_MS);
    this.sendJson({ t: "ping", ts_ms: Date.now() });
  }

  /** 只保留最新一帧，解码跟不上时丢旧帧，宁可降低帧率也不要积压延迟。 */
  private queueFrame(buffer: ArrayBuffer): void {
    if (this.decoding) {
      this.pendingFrame = buffer;
      return;
    }
    void this.decode(buffer);
  }

  private async decode(buffer: ArrayBuffer): Promise<void> {
    this.decoding = true;
    try {
      if (buffer.byteLength <= FRAME_HEADER_LEN) return;
      const view = new DataView(buffer);
      if (view.getUint16(0) !== FRAME_MAGIC) return;
      if (view.getUint16(2) !== PROTOCOL_VERSION) return;

      const keyframe = (view.getUint8(5) & 0b1) === 1;
      const width = view.getUint32(8);
      const height = view.getUint32(12);
      const payload = new Uint8Array(buffer, FRAME_HEADER_LEN);
      const blob = new Blob([payload], { type: "image/jpeg" });

      let bitmap: ImageBitmap;
      try {
        bitmap = await createImageBitmap(blob);
      } catch {
        return;
      }
      this.handlers.onFrame?.({ bitmap, width, height, keyframe });
    } finally {
      this.decoding = false;
      const next = this.pendingFrame;
      this.pendingFrame = null;
      if (next) void this.decode(next);
    }
  }

  private fail(error: Error, notify = true): void {
    const pending = this.pendingConnect;
    this.pendingConnect = null;
    if (pending) pending.reject(error);
    else if (notify) this.handlers.onClosed?.(error.message);
    this.cleanupTimers();
    try {
      this.socket?.close();
    } catch {
      /* 已经关闭 */
    }
    this.socket = null;
  }

  private handleClose(reason: string): void {
    if (this.closed) return;
    this.closed = true;
    this.cleanupTimers();
    this.handlers.onClosed?.(reason);
  }

  private cleanupTimers(): void {
    if (this.pingTimer !== null) {
      window.clearInterval(this.pingTimer);
      this.pingTimer = null;
    }
    if (this.handshakeTimer !== null) {
      window.clearTimeout(this.handshakeTimer);
      this.handshakeTimer = null;
    }
  }
}
