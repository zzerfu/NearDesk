/**
 * 低延迟 PCM 音频播放器（基于 Web Audio API）。
 *
 * 接收来自被控端的交错 `pcm_s16le` 音频包，转换为浮点声道后按固定小前瞻窗口调度播放；
 * 若因网络抖动导致待播缓冲超过上限，则丢弃新包避免产生数秒音频滞后。
 */

const TARGET_LEAD_SEC = 0.03;
const MAX_BUFFER_SEC = 0.18;
const UNDERRUN_THRESHOLD_SEC = 0.004;

export class PcmAudioPlayer {
  private ctx: AudioContext | null = null;
  private gain: GainNode | null = null;
  private nextPlayTime = 0;
  private muted = false;
  private volume = 1;

  private ensureContext(): AudioContext | null {
    if (this.ctx) return this.ctx;
    if (typeof AudioContext === "undefined") return null;
    const ctx = new AudioContext({ latencyHint: "interactive" });
    const gain = ctx.createGain();
    gain.gain.value = this.muted ? 0 : this.volume;
    gain.connect(ctx.destination);
    this.ctx = ctx;
    this.gain = gain;
    return ctx;
  }

  resume(): void {
    const ctx = this.ensureContext();
    if (ctx && ctx.state === "suspended") {
      void ctx.resume();
    }
  }

  setMuted(muted: boolean): void {
    this.muted = muted;
    if (muted) {
      this.nextPlayTime = 0;
    }
    if (this.ctx && this.gain) {
      this.gain.gain.setValueAtTime(muted ? 0 : this.volume, this.ctx.currentTime);
    }
  }

  setVolume(volume: number): void {
    this.volume = Math.min(1, Math.max(0, volume));
    if (this.ctx && this.gain) {
      this.gain.gain.setValueAtTime(this.muted ? 0 : this.volume, this.ctx.currentTime);
    }
  }

  feed(pcm: Uint8Array, sampleRate: number, channels: number): void {
    if (this.muted || pcm.byteLength === 0 || sampleRate <= 0 || channels <= 0) {
      return;
    }
    const ctx = this.ensureContext();
    if (!ctx || !this.gain) return;
    if (ctx.state === "suspended") {
      void ctx.resume();
    }

    const bytesPerFrame = channels * 2;
    const frameCount = Math.floor(pcm.byteLength / bytesPerFrame);
    if (frameCount <= 0) return;

    const now = ctx.currentTime;
    if (this.nextPlayTime < now + UNDERRUN_THRESHOLD_SEC) {
      this.nextPlayTime = now + TARGET_LEAD_SEC;
    } else if (this.nextPlayTime - now > MAX_BUFFER_SEC) {
      // 队列超过低延迟上限时丢弃该包，避免积压出持久回声/延迟。
      return;
    }

    const audioBuffer = ctx.createBuffer(channels, frameCount, sampleRate);
    const view = new DataView(pcm.buffer, pcm.byteOffset, frameCount * bytesPerFrame);

    for (let ch = 0; ch < channels; ch++) {
      const channelData = audioBuffer.getChannelData(ch);
      for (let i = 0; i < frameCount; i++) {
        channelData[i] = view.getInt16((i * channels + ch) * 2, true) / 32768;
      }
    }

    const source = ctx.createBufferSource();
    source.buffer = audioBuffer;
    source.connect(this.gain);
    source.start(this.nextPlayTime);
    this.nextPlayTime += audioBuffer.duration;
  }

  close(): void {
    this.nextPlayTime = 0;
    if (this.ctx) {
      void this.ctx.close();
      this.ctx = null;
      this.gain = null;
    }
  }
}
