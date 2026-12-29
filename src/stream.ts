/**
 * 主控端 WebSocket 客户端。
 *
 * 协议见 crates/neardesk-protocol：
 * - 文本帧：JSON 控制消息（握手 / 输入 / 心跳 / 统计）
 * - 二进制帧：28 字节头 + H.264 (Annex-B) 或 JPEG 载荷；24 字节头 + PCM 音频或文件分片
 *
 * H.264 帧直接交由 WebCodecs `VideoDecoder` 硬解，JPEG 帧走 `createImageBitmap`。
 * 已建立的会话遇到短暂网络波动时自动按指数退避重连（500ms / 1.5s / 3s），无需立刻踢回大厅。
 */

import { authProof } from "./auth";
import { H264WebCodecsDecoder, supportsWebCodecsH264 } from "./h264";

const FRAME_MAGIC = 0x4e44;
const FRAME_HEADER_LEN = 28;
const AUDIO_FRAME_MAGIC = 0x4e41;
const AUDIO_FRAME_HEADER_LEN = 24;
const FILE_FRAME_MAGIC = 0x4e46;
const FILE_FRAME_HEADER_LEN = 24;
const FILE_FLAG_EOF = 1;
const PROTOCOL_VERSION = 2;
const FORMAT_JPEG = 1;
const FORMAT_H264 = 2;
const AUDIO_FORMAT_PCM_S16LE = 1;
const HANDSHAKE_TIMEOUT_MS = 6000;
/** 收到对端 Challenge 并发出 Hello 后，等待被控端完成密码校验、采集源与硬件编码器冷探测的上限。 */
const WELCOME_TIMEOUT_MS = 15_000;
const PING_INTERVAL_MS = 3000;
const CLIENT_IDLE_TIMEOUT_MS = 10_000;
const RECONNECT_DELAYS_MS = [500, 1500, 3000];

const NON_RETRYABLE_REJECTS = new Set([
  "bad_token",
  "version_mismatch",
  "shutting_down",
  "unavailable",
]);

export interface AudioStreamInfo {
  format: string;
  sample_rate: number;
  channels: number;
}

export interface AudioFrameInfo {
  sampleRate: number;
  channels: number;
  pcm: Uint8Array;
  ptsMs: number;
}

export interface DisplayOptionInfo {
  id: number;
  name: string;
  width: number;
  height: number;
  is_primary: boolean;
}

export interface WelcomeInfo {
  host: string;
  os: string;
  screen: { width: number; height: number; scale_factor: number };
  fps: number;
  bitrate_kbps?: number;
  max_width?: number;
  format: string;
  encoder: string;
  audio?: AudioStreamInfo | null;
  displays: DisplayOptionInfo[];
  active_display_id: number | null;
  swap_cmd_ctrl: boolean;
  allow_input: boolean;
  host_audio_muted: boolean;
}

export interface WireStats {
  fps: number;
  capture_fps?: number;
  kbps: number;
  frames: number;
  dropped: number;
  max_frame_gap_ms?: number;
}

export interface FrameInfo {
  source: ImageBitmap | VideoFrame;
  width: number;
  height: number;
  keyframe: boolean;
}

export type FileControlMessage =
  | { t: "file_offer"; transfer_id: number; path: string; size: number; is_dir?: boolean }
  | { t: "file_accept"; transfer_id: number }
  | { t: "file_ack"; transfer_id: number; received_bytes: number }
  | { t: "file_complete"; transfer_id: number; saved_path: string }
  | { t: "file_error"; transfer_id: number; message: string }
  | { t: "file_cancel"; transfer_id: number };

export interface IncomingFileChunk {
  transferId: number;
  offset: number;
  eof: boolean;
  data: Uint8Array;
}

export interface StreamHandlers {
  onStatus?: (message: string) => void;
  onWelcome?: (info: WelcomeInfo) => void;
  onFrame?: (frame: FrameInfo) => void;
  onAudio?: (frame: AudioFrameInfo) => void;
  onFileControl?: (msg: FileControlMessage) => void;
  onFileChunk?: (chunk: IncomingFileChunk) => void;
  onStats?: (stats: WireStats) => void;
  onLatency?: (ms: number) => void;
  onCursorState?: (visible: boolean) => void;
  onReconnecting?: (attempt: number, maxAttempts: number, reason: string) => void;
  onReconnected?: () => void;
  onClosed?: (reason: string) => void;
}

const REJECT_TEXT: Record<string, string> = {
  bad_token: "连接密码不正确",
  busy: "对方正在被其它设备控制",
  version_mismatch: "两端协议版本不兼容，请使用同一版本",
  shutting_down: "对方正在关闭被控服务",
  unavailable: "对方无法采集画面，请检查录屏权限",
  too_many_attempts: "密码错误次数过多，请稍后再试",
};

function rejectText(reason: string): string {
  return REJECT_TEXT[reason] ?? `对方拒绝了连接（${reason}）`;
}

/** 协议层明确拒绝连接（如密码错误、正被占用等）；上层不应将其当作网络不可达继续切备用 IP。 */
export class StreamRejectError extends Error {
  readonly reason: string;

  constructor(reason: string, message: string) {
    super(message);
    this.name = "StreamRejectError";
    this.reason = reason;
  }
}

export class StreamClient {
  private socket: WebSocket | null = null;
  private handlers: StreamHandlers;
  private pendingJpegFrame: { buffer: ArrayBuffer; sequence: number } | null = null;
  private decodingJpeg = false;
  private h264Decoder: H264WebCodecsDecoder | null = null;
  private pingTimer: number | null = null;
  private handshakeTimer: number | null = null;
  private reconnectTimer: number | null = null;
  private pendingConnect: { resolve: () => void; reject: (error: Error) => void } | null = null;
  private savedParams: {
    url: string;
    token: string;
    clientName: string;
    codecs: string[];
  } | null = null;
  private hasEstablished = false;
  private manualDisconnect = false;
  private reconnectAttempt = 0;
  private lastActivityAt = 0;
  private closed = false;

  constructor(handlers: StreamHandlers) {
    this.handlers = handlers;
  }

  /** 建立连接并在收到 Welcome 后 resolve。 */
  async connect(url: string, token: string, clientName: string): Promise<void> {
    this.closed = false;
    this.manualDisconnect = false;
    this.hasEstablished = false;
    this.reconnectAttempt = 0;
    const canH264 = await supportsWebCodecsH264();
    const codecs = canH264 ? ["h264", "jpeg"] : ["jpeg"];
    this.savedParams = { url, token, clientName, codecs };

    return new Promise<void>((resolve, reject) => {
      this.pendingConnect = { resolve, reject };
      this.openSocket();
    });
  }

  private openSocket(): void {
    const params = this.savedParams;
    if (!params || this.closed || this.manualDisconnect) return;

    this.cleanupTransport();

    let socket: WebSocket;
    try {
      socket = new WebSocket(params.url);
    } catch (error) {
      this.handleTransportDrop(`无法创建 WebSocket：${String(error)}`, false);
      return;
    }
    socket.binaryType = "arraybuffer";
    this.socket = socket;
    this.lastActivityAt = Date.now();

    this.armHandshakeTimer(socket, HANDSHAKE_TIMEOUT_MS, "连接超时，对方没有响应握手");

    socket.onopen = () => {
      if (this.socket !== socket) return;
      this.lastActivityAt = Date.now();
    };

    socket.onmessage = (event) => {
      if (this.socket !== socket) return;
      this.lastActivityAt = Date.now();
      if (typeof event.data === "string") {
        this.handleText(event.data);
      } else if (event.data instanceof ArrayBuffer) {
        this.handleBinaryFrame(event.data);
      }
    };

    socket.onerror = () => {
      if (this.socket !== socket) return;
      this.handleTransportDrop(
        "网络连接异常，请确认对方开启了被控服务且防火墙已放行",
        this.hasEstablished,
      );
    };

    socket.onclose = (event) => {
      if (this.socket !== socket) return;
      this.handleTransportDrop(event.reason || "连接已关闭", this.hasEstablished);
    };
  }

  get connected(): boolean {
    return this.socket?.readyState === WebSocket.OPEN;
  }

  get bufferedAmount(): number {
    return this.socket?.bufferedAmount ?? 0;
  }

  sendFileControl(payload: FileControlMessage): void {
    this.sendJson(payload as unknown as Record<string, unknown>);
  }

  sendFileChunk(transferId: number, offset: number, eof: boolean, chunk: Uint8Array): void {
    if (this.socket?.readyState !== WebSocket.OPEN) {
      throw new Error("连接已关闭，无法发送文件分片");
    }
    const packet = new Uint8Array(FILE_FRAME_HEADER_LEN + chunk.byteLength);
    const view = new DataView(packet.buffer);
    view.setUint16(0, FILE_FRAME_MAGIC, false);
    view.setUint16(2, PROTOCOL_VERSION, false);
    view.setUint32(4, transferId, false);
    view.setBigUint64(8, BigInt(offset), false);
    view.setUint32(16, chunk.byteLength, false);
    view.setUint32(20, eof ? FILE_FLAG_EOF : 0, false);
    packet.set(chunk, FILE_FRAME_HEADER_LEN);
    this.socket.send(packet);
  }

  requestKeyframe(): void {
    this.sendJson({ t: "request_keyframe" });
  }

  setAudioEnabled(enabled: boolean, hostMuted?: boolean): void {
    const payload: Record<string, unknown> = { t: "set_audio", enabled };
    if (hostMuted !== undefined) {
      payload.host_muted = hostMuted;
    }
    this.sendJson(payload);
  }

  setQuality(quality: {
    fps: number;
    bitrate_kbps: number;
    max_width: number;
    jpeg_quality: number;
  }): void {
    this.sendJson({ t: "set_quality", ...quality });
  }

  setDisplay(displayId: number | null): void {
    this.sendJson({ t: "set_display", display_id: displayId });
  }

  private sendFrameAck(sequence: number): void {
    if (sequence > 0) {
      this.sendJson({ t: "frame_ack", sequence });
    }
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
    this.manualDisconnect = true;
    this.clearReconnectTimer();
    if (this.socket?.readyState === WebSocket.OPEN) {
      this.releaseModifiers();
      this.sendJson({ t: "bye", reason });
    }
    const pending = this.pendingConnect;
    this.pendingConnect = null;
    if (pending) {
      pending.reject(new Error(reason));
    }
    this.terminate(reason, false);
  }

  private sendJson(payload: Record<string, unknown>): void {
    if (this.socket?.readyState !== WebSocket.OPEN) return;
    this.socket.send(JSON.stringify(payload));
  }

  private armHandshakeTimer(socket: WebSocket, timeoutMs: number, message: string): void {
    if (this.handshakeTimer !== null) {
      window.clearTimeout(this.handshakeTimer);
    }
    this.handshakeTimer = window.setTimeout(() => {
      if (this.socket !== socket) return;
      this.handleTransportDrop(message, this.hasEstablished);
    }, timeoutMs);
  }

  private handleText(raw: string): void {
    let message: Record<string, unknown>;
    try {
      message = JSON.parse(raw) as Record<string, unknown>;
    } catch {
      return;
    }

    switch (message.t) {
      case "challenge": {
        const nonce = String(message.nonce ?? "");
        const params = this.savedParams;
        const socket = this.socket;
        if (!params || !socket || socket.readyState !== WebSocket.OPEN) return;
        try {
          const proof = authProof(params.token, nonce);
          socket.send(
            JSON.stringify({
              t: "hello",
              version: PROTOCOL_VERSION,
              client: params.clientName,
              proof,
              codecs: params.codecs,
              audio: true,
            }),
          );
          this.handlers.onStatus?.("正在验证并初始化画面…");
          // TCP 与 WebSocket 已连通且已发出 Hello；延长等待 Welcome 的超时窗口，
          // 避免被控端首次冷探测硬件编码器 / 初始化采集源超过 6 秒被误判连接超时。
          this.armHandshakeTimer(
            socket,
            WELCOME_TIMEOUT_MS,
            "连接超时，对方正在初始化画面但未及时响应",
          );
        } catch (error) {
          this.handleTransportDrop(
            `握手鉴权失败：${error instanceof Error ? error.message : String(error)}`,
            false,
          );
        }
        break;
      }
      case "welcome": {
        if (this.handshakeTimer !== null) {
          window.clearTimeout(this.handshakeTimer);
          this.handshakeTimer = null;
        }
        const wasReconnecting = this.hasEstablished && this.reconnectAttempt > 0;
        this.hasEstablished = true;
        this.reconnectAttempt = 0;
        this.lastActivityAt = Date.now();

        const format = String(message.format ?? "jpeg");
        const encoder = String(message.encoder ?? format);
        if (format === "h264") {
          this.initH264Decoder();
        }
        const pending = this.pendingConnect;
        this.pendingConnect = null;
        pending?.resolve();

        this.startPing();
        this.handlers.onWelcome?.({
          host: String(message.host ?? "未知设备"),
          os: String(message.os ?? ""),
          screen: message.screen as WelcomeInfo["screen"],
          fps: Number(message.fps ?? 30),
          bitrate_kbps: Number(message.bitrate_kbps ?? 0),
          max_width: Number(message.max_width ?? 0),
          format,
          encoder,
          audio: (message.audio as AudioStreamInfo | null | undefined) ?? null,
          displays: Array.isArray(message.displays)
            ? (message.displays as DisplayOptionInfo[])
            : [],
          active_display_id:
            typeof message.active_display_id === "number" ? message.active_display_id : null,
          swap_cmd_ctrl: Boolean(message.swap_cmd_ctrl),
          allow_input: Boolean(message.allow_input),
          host_audio_muted: Boolean(message.host_audio_muted),
        });
        if (wasReconnecting) {
          this.handlers.onReconnected?.();
        }
        break;
      }
      case "reject": {
        const reason = String(message.reason ?? "unknown");
        const text = rejectText(reason);
        // 已连接后的自动重连阶段若撞上 busy（旧半开连接尚未释放），允许继续按退避重试。
        const retryable = this.hasEstablished && !NON_RETRYABLE_REJECTS.has(reason);
        this.handleTransportDrop(text, retryable, new StreamRejectError(reason, text));
        break;
      }
      case "stats": {
        this.handlers.onStats?.({
          fps: Number(message.fps ?? 0),
          capture_fps: Number(message.capture_fps ?? 0),
          kbps: Number(message.kbps ?? 0),
          frames: Number(message.frames ?? 0),
          dropped: Number(message.dropped ?? 0),
          max_frame_gap_ms: Number(message.max_frame_gap_ms ?? 0),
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
      case "cursor_state": {
        this.handlers.onCursorState?.(Boolean(message.visible));
        break;
      }
      case "bye": {
        // 被控端明确下发 Bye（例如停止服务或主动断开），直接结束会话不再重连。
        this.terminate(String(message.reason ?? "对方主动断开"), true);
        break;
      }
      case "file_offer":
      case "file_accept":
      case "file_ack":
      case "file_complete":
      case "file_error":
      case "file_cancel": {
        this.handlers.onFileControl?.(message as unknown as FileControlMessage);
        break;
      }
      default:
        break;
    }
  }

  private initH264Decoder(): void {
    this.h264Decoder?.close();
    this.h264Decoder = new H264WebCodecsDecoder({
      onFrame: (frame: VideoFrame) => {
        const handler = this.handlers.onFrame;
        if (!handler) {
          // 没有渲染方接手时必须自己释放，否则解码帧会泄漏显存。
          frame.close();
          return;
        }
        try {
          handler({
            source: frame,
            width: frame.displayWidth || frame.codedWidth,
            height: frame.displayHeight || frame.codedHeight,
            keyframe: false,
          });
        } catch (error) {
          frame.close();
          throw error;
        }
      },
      onNeedKeyframe: () => {
        this.requestKeyframe();
      },
      onAck: (sequence: number) => {
        this.sendFrameAck(sequence);
      },
    });
  }

  private startPing(): void {
    if (this.pingTimer !== null) return;
    this.pingTimer = window.setInterval(() => {
      if (this.socket?.readyState !== WebSocket.OPEN) return;
      if (Date.now() - this.lastActivityAt > CLIENT_IDLE_TIMEOUT_MS) {
        // 超过 10 秒未收到任何视频帧、统计或 Pong，判定为半开死连接并触发自动重连。
        this.handleTransportDrop("连接响应超时，正在尝试重新连接", true);
        return;
      }
      this.sendJson({ t: "ping", ts_ms: Date.now() });
    }, PING_INTERVAL_MS);
    this.sendJson({ t: "ping", ts_ms: Date.now() });
  }

  private handleBinaryFrame(buffer: ArrayBuffer): void {
    if (buffer.byteLength < AUDIO_FRAME_HEADER_LEN) return;
    const view = new DataView(buffer);
    const magic = view.getUint16(0);
    if (view.getUint16(2) !== PROTOCOL_VERSION) return;

    if (magic === AUDIO_FRAME_MAGIC) {
      if (buffer.byteLength <= AUDIO_FRAME_HEADER_LEN) return;
      const format = view.getUint8(4);
      if (format !== AUDIO_FORMAT_PCM_S16LE) return;
      const channels = view.getUint8(5);
      const sampleRate = view.getUint32(8, false);
      const ptsMs = Number(view.getBigUint64(16, false));
      const pcm = new Uint8Array(buffer, AUDIO_FRAME_HEADER_LEN);
      this.handlers.onAudio?.({ sampleRate, channels, pcm, ptsMs });
      return;
    }

    if (magic === FILE_FRAME_MAGIC) {
      const transferId = view.getUint32(4, false);
      const offset = Number(view.getBigUint64(8, false));
      const length = view.getUint32(16, false);
      const flags = view.getUint32(20, false);
      const eof = (flags & FILE_FLAG_EOF) !== 0;
      const payload = new Uint8Array(buffer, FILE_FRAME_HEADER_LEN);
      if (payload.byteLength !== length) return;
      this.handlers.onFileChunk?.({ transferId, offset, eof, data: payload });
      return;
    }

    if (magic !== FRAME_MAGIC || buffer.byteLength <= FRAME_HEADER_LEN) return;

    const format = view.getUint8(4);
    const sequence = view.getUint32(16, false);
    if (format === FORMAT_H264) {
      if (!this.h264Decoder) {
        this.initH264Decoder();
      }
      const keyframe = (view.getUint8(5) & 0b1) === 1;
      const ptsMs = Number(view.getBigUint64(20, false));
      const payload = new Uint8Array(buffer, FRAME_HEADER_LEN);
      this.h264Decoder?.decode(payload, ptsMs, keyframe, sequence);
      return;
    }

    if (format === FORMAT_JPEG) {
      this.queueJpegFrame(buffer, sequence);
    }
  }

  /** JPEG 模式下只保留最新一帧，解码跟不上时丢旧帧，宁可降低帧率也不要积压延迟。 */
  private queueJpegFrame(buffer: ArrayBuffer, sequence: number): void {
    if (this.decodingJpeg) {
      if (this.pendingJpegFrame) {
        this.sendFrameAck(this.pendingJpegFrame.sequence);
      }
      this.pendingJpegFrame = { buffer, sequence };
      return;
    }
    void this.decodeJpeg(buffer, sequence);
  }

  private async decodeJpeg(buffer: ArrayBuffer, sequence: number): Promise<void> {
    this.decodingJpeg = true;
    try {
      const view = new DataView(buffer);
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
      this.handlers.onFrame?.({ source: bitmap, width, height, keyframe });
    } finally {
      this.sendFrameAck(sequence);
      this.decodingJpeg = false;
      const next = this.pendingJpegFrame;
      this.pendingJpegFrame = null;
      if (next) void this.decodeJpeg(next.buffer, next.sequence);
    }
  }

  private handleTransportDrop(reason: string, allowReconnect: boolean, explicitError?: Error): void {
    if (this.closed) return;

    // 首次建连阶段失败直接 reject，交由上层切换备用 IP 或弹窗提示。
    if (this.pendingConnect) {
      const pending = this.pendingConnect;
      this.pendingConnect = null;
      this.closed = true;
      this.cleanupTransport();
      pending.reject(explicitError ?? new Error(reason));
      return;
    }

    if (
      allowReconnect &&
      this.hasEstablished &&
      !this.manualDisconnect &&
      this.savedParams &&
      this.reconnectAttempt < RECONNECT_DELAYS_MS.length
    ) {
      this.scheduleReconnect(reason);
      return;
    }

    this.terminate(reason, true);
  }

  private scheduleReconnect(reason: string): void {
    this.cleanupTransport();
    if (this.reconnectTimer !== null) return;

    const delay = RECONNECT_DELAYS_MS[this.reconnectAttempt];
    this.reconnectAttempt += 1;
    this.handlers.onReconnecting?.(this.reconnectAttempt, RECONNECT_DELAYS_MS.length, reason);

    this.reconnectTimer = window.setTimeout(() => {
      this.reconnectTimer = null;
      if (this.closed || this.manualDisconnect) return;
      this.openSocket();
    }, delay);
  }

  private terminate(reason: string, notify: boolean): void {
    if (this.closed) return;
    this.closed = true;
    this.clearReconnectTimer();
    this.cleanupTransport();
    if (notify) {
      this.handlers.onClosed?.(reason);
    }
  }

  private clearReconnectTimer(): void {
    if (this.reconnectTimer !== null) {
      window.clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
  }

  private cleanupTransport(): void {
    if (this.pingTimer !== null) {
      window.clearInterval(this.pingTimer);
      this.pingTimer = null;
    }
    if (this.handshakeTimer !== null) {
      window.clearTimeout(this.handshakeTimer);
      this.handshakeTimer = null;
    }
    const oldSocket = this.socket;
    this.socket = null;
    if (oldSocket) {
      oldSocket.onopen = null;
      oldSocket.onmessage = null;
      oldSocket.onerror = null;
      oldSocket.onclose = null;
      try {
        oldSocket.close();
      } catch {
        /* 已经关闭 */
      }
    }
    this.pendingJpegFrame = null;
    this.h264Decoder?.close();
    this.h264Decoder = null;
  }
}
