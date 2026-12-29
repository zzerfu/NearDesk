/**
 * 前端 WebCodecs H.264 硬件解码管线。
 *
 * 将服务端推送的 Annex-B H.264 字节流拆分为 NALU，提取 SPS/PPS 组装标准
 * `AVCDecoderConfigurationRecord` (`avcC`) 作为 `VideoDecoderConfig.description`，
 * 并转为 4 字节大端长度前缀（AVCC）送入 `VideoDecoder`，在 Windows WebView2 与
 * macOS WKWebView（VideoToolbox 硬解）下均可稳定低延迟运行。
 */

const NALU_IDR = 5;
const NALU_SPS = 7;
const NALU_PPS = 8;
const NALU_AUD = 9;

// 编码端统一输出 BT.709 矩阵 + Limited 量化，但像素保持桌面 sRGB 伽马（transfer=13），
// 与编码端 SPS VUI（1-13-1 / limited）一致，避免浏览器按 BT.709 OETF⁻¹ 拉亮中间调发白。
const STREAM_COLOR_SPACE: VideoColorSpaceInit = {
  primaries: "bt709",
  transfer: "iec61966-2-1",
  matrix: "bt709",
  fullRange: false,
};

export interface H264DecoderCallbacks {
  /**
   * 解码产出的画面。**所有权转移给回调**：回调必须负责 `frame.close()`。
   * 渲染侧会把绘制推迟到下一次 `requestAnimationFrame`，解码器不能在回调返回后立刻关闭，
   * 否则延后绘制时帧已失效，`drawImage` 会抛 InvalidStateError，画面全黑。
   */
  onFrame: (frame: VideoFrame) => void;
  onNeedKeyframe: () => void;
  onAck?: (sequence: number) => void;
  onError?: (error: Error) => void;
}

/** 检测当前 WebView 是否支持 WebCodecs H.264 硬件/软件解码。 */
export async function supportsWebCodecsH264(): Promise<boolean> {
  if (typeof VideoDecoder === "undefined" || typeof EncodedVideoChunk === "undefined") {
    return false;
  }
  const probeConfigs: VideoDecoderConfig[] = [
    { codec: "avc1.640033", hardwareAcceleration: "prefer-hardware", optimizeForLatency: true },
    { codec: "avc1.4D4029", hardwareAcceleration: "prefer-hardware", optimizeForLatency: true },
    { codec: "avc1.42E028", hardwareAcceleration: "no-preference", optimizeForLatency: true },
    { codec: "avc1.42E028" },
  ];
  for (const config of probeConfigs) {
    try {
      const result = await VideoDecoder.isConfigSupported(config);
      if (result.supported) return true;
    } catch {
      /* 尝试下一个配置 */
    }
  }
  return false;
}

/** 从 Annex-B 字节流切分出所有 NALU（去除 00 00 01 / 00 00 00 01 起始码）。 */
export function splitAnnexBNalus(data: Uint8Array): Uint8Array[] {
  const nalus: Uint8Array[] = [];
  const len = data.byteLength;
  let i = 0;

  const findStartCode = (from: number): { pos: number; size: number } | null => {
    for (let idx = from; idx + 2 < len; idx++) {
      if (data[idx] === 0 && data[idx + 1] === 0) {
        if (data[idx + 2] === 1) {
          return { pos: idx, size: 3 };
        }
        if (idx + 3 < len && data[idx + 2] === 0 && data[idx + 3] === 1) {
          return { pos: idx, size: 4 };
        }
      }
    }
    return null;
  };

  let cur = findStartCode(i);
  while (cur !== null) {
    const start = cur.pos + cur.size;
    const next = findStartCode(start);
    const end = next ? next.pos : len;
    if (end > start) {
      nalus.push(data.subarray(start, end));
    }
    cur = next;
  }
  return nalus;
}

function hex2(value: number): string {
  return value.toString(16).toUpperCase().padStart(2, "0");
}

function buildCodecString(sps: Uint8Array): string {
  if (sps.byteLength < 4) return "avc1.4D4029";
  return `avc1.${hex2(sps[1])}${hex2(sps[2])}${hex2(sps[3])}`;
}

/** 构造 ISO/IEC 14496-15 AVCDecoderConfigurationRecord (avcC)。 */
function buildAvccDescription(sps: Uint8Array, pps: Uint8Array): Uint8Array<ArrayBuffer> {
  const size = 11 + sps.byteLength + pps.byteLength;
  const out = new Uint8Array(new ArrayBuffer(size));
  const view = new DataView(out.buffer);
  out[0] = 0x01; // configurationVersion
  out[1] = sps[1] ?? 0x4d; // AVCProfileIndication
  out[2] = sps[2] ?? 0x40; // profile_compatibility
  out[3] = sps[3] ?? 0x29; // AVCLevelIndication
  out[4] = 0xff; // 4-byte NALU length prefix (lengthSizeMinusOne = 3)
  out[5] = 0xe1; // 1 SPS
  view.setUint16(6, sps.byteLength, false);
  out.set(sps, 8);
  const ppsOffset = 8 + sps.byteLength;
  out[ppsOffset] = 0x01; // 1 PPS
  view.setUint16(ppsOffset + 1, pps.byteLength, false);
  out.set(pps, ppsOffset + 3);
  return out;
}

/** 将 VCL NALU 列表封装为 4 字节大端长度前缀的 AVCC 载荷。 */
function packAvccNalus(nalus: Uint8Array[]): Uint8Array<ArrayBuffer> {
  let total = 0;
  for (const nalu of nalus) {
    total += 4 + nalu.byteLength;
  }
  const out = new Uint8Array(new ArrayBuffer(total));
  const view = new DataView(out.buffer);
  let offset = 0;
  for (const nalu of nalus) {
    view.setUint32(offset, nalu.byteLength, false);
    offset += 4;
    out.set(nalu, offset);
    offset += nalu.byteLength;
  }
  return out;
}

function bytesKey(a: Uint8Array, b: Uint8Array): string {
  let key = `${a.byteLength}:${b.byteLength}:`;
  for (let i = 0; i < a.byteLength; i++) key += hex2(a[i]);
  key += "|";
  for (let i = 0; i < b.byteLength; i++) key += hex2(b[i]);
  return key;
}

export class H264WebCodecsDecoder {
  private decoder: VideoDecoder | null = null;
  private callbacks: H264DecoderCallbacks;
  private sps: Uint8Array | null = null;
  private pps: Uint8Array | null = null;
  private configuredKey = "";
  private activeConfig: VideoDecoderConfig | null = null;
  private waitingForKeyFrame = true;
  private lastKeyframeReqAt = 0;
  private pendingSeqs: number[] = [];
  private closed = false;

  constructor(callbacks: H264DecoderCallbacks) {
    this.callbacks = callbacks;
  }

  decode(annexB: Uint8Array, ptsMs: number, keyframeHint: boolean, sequence = 0): void {
    if (this.closed) return;

    const nalus = splitAnnexBNalus(annexB);
    if (nalus.length === 0) {
      this.ackSequence(sequence);
      return;
    }

    const slices: Uint8Array[] = [];
    let hasIdr = false;

    for (const nalu of nalus) {
      const naluType = nalu[0] & 0x1f;
      if (naluType === NALU_SPS) {
        this.sps = nalu.slice();
      } else if (naluType === NALU_PPS) {
        this.pps = nalu.slice();
      } else if (naluType === NALU_AUD) {
        continue;
      } else {
        if (naluType === NALU_IDR) hasIdr = true;
        slices.push(nalu);
      }
    }

    if (slices.length === 0) {
      this.ackSequence(sequence);
      return;
    }

    const isKey = hasIdr || keyframeHint;

    // 收到 SPS + PPS 后（或参数变化时）自动配置 / 重配置解码器。
    if (this.sps && this.pps) {
      const nextKey = bytesKey(this.sps, this.pps);
      if (nextKey !== this.configuredKey || !this.decoder || this.decoder.state === "closed") {
        this.configure(this.sps, this.pps, nextKey);
      }
    }

    if (!this.decoder || this.decoder.state !== "configured") {
      this.ackSequence(sequence);
      this.requestKeyframeThrottled();
      return;
    }

    if (this.waitingForKeyFrame) {
      if (!isKey) {
        this.ackSequence(sequence);
        this.requestKeyframeThrottled();
        return;
      }
      this.waitingForKeyFrame = false;
    }

    // 队列积压过多时避免延迟膨胀（阈值对齐发送端 H264_MAX_IN_FLIGHT = 8，避免 Wi-Fi 微突发误触发
    // 丢弃 P 帧导致等待下一个 IDR 的 1 秒定格）：收到新关键帧优先轻量 reset() + configure() 排空积压。
    if (this.decoder.decodeQueueSize > 8) {
      if (isKey && this.sps && this.pps) {
        if (!this.resetExistingDecoder()) {
          this.configure(this.sps, this.pps, this.configuredKey);
        }
        this.waitingForKeyFrame = false;
      } else {
        this.waitingForKeyFrame = true;
        this.ackSequence(sequence);
        this.requestKeyframeThrottled();
        return;
      }
    }

    const avccData = packAvccNalus(slices);
    // 队列空/仅 1 帧时立即回执 FrameAck 保持 60fps 流水线顺畅，
    // 一旦积压 >= 2 帧即推迟到 output 回调施加背压，严防延迟膨胀。
    const ackOnOutput = this.decoder.decodeQueueSize > 1;
    this.pendingSeqs.push(ackOnOutput ? sequence : 0);
    try {
      const chunk = new EncodedVideoChunk({
        type: isKey ? "key" : "delta",
        timestamp: ptsMs * 1000,
        data: avccData,
      });
      this.decoder.decode(chunk);
      if (!ackOnOutput) {
        this.ackSequence(sequence);
      }
    } catch (error) {
      this.pendingSeqs.pop();
      this.ackSequence(sequence);
      this.waitingForKeyFrame = true;
      this.requestKeyframeThrottled();
      this.callbacks.onError?.(error instanceof Error ? error : new Error(String(error)));
    }
  }

  close(): void {
    this.closed = true;
    this.configuredKey = "";
    this.activeConfig = null;
    this.sps = null;
    this.pps = null;
    this.pendingSeqs = [];
    if (this.decoder) {
      try {
        if (this.decoder.state !== "closed") {
          this.decoder.close();
        }
      } catch {
        /* 已关闭 */
      }
      this.decoder = null;
    }
  }

  /**
   * 在不销毁硬解会话的前提下排空积压队列并重新应用当前配置。
   * 返回 false 表示解码器已关闭或 reset 异常，由调用方回退到完整重建。
   */
  private resetExistingDecoder(): boolean {
    if (!this.decoder || this.decoder.state === "closed" || !this.activeConfig) {
      return false;
    }
    this.flushPendingAcks();
    try {
      this.decoder.reset();
      this.decoder.configure(this.activeConfig);
      return this.decoder.state === "configured";
    } catch {
      return false;
    }
  }

  private applyDecoderConfig(
    decoder: VideoDecoder,
    codec: string,
    description: Uint8Array<ArrayBuffer>,
  ): VideoDecoderConfig {
    const baseConfig: VideoDecoderConfig = {
      codec,
      description,
      optimizeForLatency: true,
      hardwareAcceleration: "prefer-hardware",
    };
    const colorConfig: VideoDecoderConfig = {
      ...baseConfig,
      colorSpace: STREAM_COLOR_SPACE,
    };
    const fallbackConfig: VideoDecoderConfig = {
      codec,
      description,
      optimizeForLatency: true,
      hardwareAcceleration: "no-preference",
    };
    try {
      decoder.configure(colorConfig);
      return colorConfig;
    } catch {
      try {
        decoder.configure(baseConfig);
        return baseConfig;
      } catch {
        decoder.configure(fallbackConfig);
        return fallbackConfig;
      }
    }
  }

  private createDecoderInstance(): VideoDecoder {
    return new VideoDecoder({
      output: (frame: VideoFrame) => {
        const seq = this.pendingSeqs.shift() ?? 0;
        if (this.closed) {
          frame.close();
          return;
        }
        let owned = false;
        try {
          this.callbacks.onFrame(frame);
          // 回调接管所有权（渲染可能延后到下一帧），这里不再 close。
          owned = true;
        } finally {
          if (!owned) {
            try {
              frame.close();
            } catch {
              /* 帧已释放 */
            }
          }
          this.ackSequence(seq);
        }
      },
      error: (err: DOMException) => {
        this.flushPendingAcks();
        this.waitingForKeyFrame = true;
        this.configuredKey = "";
        this.activeConfig = null;
        this.requestKeyframeThrottled();
        this.callbacks.onError?.(new Error(`WebCodecs 解码错误：${err.message}`));
      },
    });
  }

  private configure(sps: Uint8Array, pps: Uint8Array, key: string): void {
    this.flushPendingAcks();

    const codec = buildCodecString(sps);
    const description = buildAvccDescription(sps, pps);

    // 优先在现有未关闭的 VideoDecoder 上轻量 reset() + configure()，避免频繁销毁重建硬解上下文。
    let decoder = this.decoder;
    if (decoder && decoder.state !== "closed") {
      try {
        if (decoder.state === "configured") {
          decoder.reset();
        }
        this.activeConfig = this.applyDecoderConfig(decoder, codec, description);
        this.configuredKey = key;
        this.waitingForKeyFrame = true;
        return;
      } catch {
        try {
          decoder.close();
        } catch {
          /* 忽略关闭异常 */
        }
        decoder = null;
        this.decoder = null;
      }
    }

    decoder = this.createDecoderInstance();
    this.activeConfig = this.applyDecoderConfig(decoder, codec, description);
    this.decoder = decoder;
    this.configuredKey = key;
    this.waitingForKeyFrame = true;
  }

  private ackSequence(sequence: number): void {
    if (!this.closed && sequence > 0) {
      this.callbacks.onAck?.(sequence);
    }
  }

  private flushPendingAcks(): void {
    if (this.pendingSeqs.length === 0) return;
    const seqs = this.pendingSeqs.splice(0, this.pendingSeqs.length);
    for (const seq of seqs) {
      this.ackSequence(seq);
    }
  }

  private requestKeyframeThrottled(): void {
    const now = Date.now();
    if (now - this.lastKeyframeReqAt >= 600) {
      this.lastKeyframeReqAt = now;
      this.callbacks.onNeedKeyframe();
    }
  }
}
