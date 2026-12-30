export interface QualityPreset {
  id: string;
  fps: number;
  bitrate_kbps: number;
  max_width: number;
  jpeg_quality: number;
}

export const QUALITY_PRESETS: readonly QualityPreset[] = [
  { id: "high", fps: 60, bitrate_kbps: 20_000, max_width: 2560, jpeg_quality: 82 },
  { id: "balanced", fps: 60, bitrate_kbps: 10_000, max_width: 2560, jpeg_quality: 78 },
  { id: "smooth", fps: 30, bitrate_kbps: 6_000, max_width: 1920, jpeg_quality: 72 },
  { id: "low", fps: 30, bitrate_kbps: 2_500, max_width: 1600, jpeg_quality: 65 },
];

export function resolveQualityPreset(fps: number, bitrateKbps: number | undefined): QualityPreset {
  return (
    QUALITY_PRESETS.find((preset) => preset.fps === fps && preset.bitrate_kbps === bitrateKbps) ??
    QUALITY_PRESETS.find((preset) => preset.fps === fps) ??
    QUALITY_PRESETS[0]
  );
}

export function osLabel(os: string): string {
  switch (os) {
    case "macos":
      return "macOS";
    case "windows":
      return "Windows";
    case "linux":
      return "Linux";
    case "android":
      return "Android";
    default:
      return os || "未知系统";
  }
}

export function encoderLabel(encoder: string | null | undefined, format?: string): string {
  switch (encoder) {
    case "h264_videotoolbox":
      return "H.264 (VideoToolbox)";
    case "h264_amf":
      return "H.264 (AMD AMF)";
    case "h264_nvenc":
      return "H.264 (NVENC)";
    case "h264_qsv":
      return "H.264 (Intel QSV)";
    case "h264_mf":
      return "H.264 (MediaFoundation)";
    case "libx264":
      return "H.264 (x264)";
    case "h264_auto":
      return "H.264（连接时自动检测）";
    case "jpeg":
      return "JPEG";
    default:
      return format === "h264" ? "H.264" : "JPEG";
  }
}

export function shortEncoderLabel(encoder: string | null | undefined, format?: string): string {
  switch (encoder) {
    case "h264_videotoolbox":
      return "VideoToolbox";
    case "h264_amf":
      return "AMD AMF";
    case "h264_nvenc":
      return "NVENC";
    case "h264_qsv":
      return "Intel QSV";
    case "h264_mf":
      return "MediaFound.";
    case "libx264":
      return "H.264 x264";
    case "h264_auto":
      return "H.264 自动";
    case "jpeg":
      return "JPEG 软编";
    default:
      return format === "h264" ? "H.264" : "JPEG 软编";
  }
}

export function compactCodecLabel(
  encoder: string | null | undefined,
  format?: string,
): string {
  if (encoder === "jpeg" || format === "jpeg") return "JPEG";
  if (format === "h264" || (encoder && encoder.startsWith("h264"))) return "H.264";
  return format ? format.toUpperCase() : "—";
}

export function parseAddress(
  raw: string,
  defaultPort: number,
): { host: string; port: number } | null {
  const trimmed = raw.trim().replace(/^wss?:\/\//i, "").replace(/\/+$/, "");
  if (!trimmed) return null;
  const [host, portText] = trimmed.split(":");
  if (!host) return null;
  const port = portText ? Number(portText) : defaultPort;
  if (!Number.isInteger(port) || port <= 0 || port > 65535) return null;
  return { host, port };
}

export function clampNumber(value: string, fallback: number, min: number, max: number): number {
  const parsed = Number(value);
  if (!Number.isFinite(parsed)) return fallback;
  return Math.min(max, Math.max(min, Math.round(parsed)));
}
