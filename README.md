# NearDesk

低延迟、跨平台、零云端中转的局域网双向远程控制工具（Windows ↔ macOS），基于 **Rust + Tauri v2 + WebCodecs** 构建。

## 核心特性

- **100% 局域网直连**：无第三方中转服务器，数据不出内网。
- **对称架构**：同一套应用既可作为被控端（Host），也可作为主控端（Viewer）。
- **局域网自动发现**：基于 UDP 广播发现同网段在线设备，免手动查 IP。
- **低延迟管线**：支持硬件编码（VideoToolbox / AMF / NVENC / QSV）与前端 WebCodecs 硬件解码。
- **跨平台输入适配**：归一化坐标消除 DPI / Retina 缩放偏移，支持 `Cmd` / `Ctrl` 修饰键智能映射。

## 性能统计说明

主控端 HUD 中的帧率显示为 **编码发送 / 采集循环**，码率显示为 **实际 / 目标**。静止桌面不会持续产生新画面，编码发送帧率和实际码率自然会低于 60 FPS / 目标码率；这不等同于局域网带宽不足。播放视频、拖动窗口或移动光标时，应同时观察采集循环帧率是否达到设定值：

- 采集循环帧率也低：优先检查屏幕刷新率、录屏权限、分辨率及被控端 CPU/GPU 占用。
- 采集循环帧率正常但编码发送帧率低：检查编码后端、丢帧计数和被控端编码耗时。
- 编码发送帧率正常但画面卡顿：检查主控端 WebCodecs 解码与渲染性能。

H.264 后端使用低延迟/CBR 参数；实际码率仍会随画面复杂度变化，静止画面通常明显低于目标码率。

## 工程结构

```text
NearDesk/
├── crates/                         # Rust 核心引擎 Workspace
│   ├── neardesk-protocol/          # 通信协议、帧头与统一键码定义
│   ├── neardesk-capture/           # 屏幕采集层 (DXGI / ScreenCaptureKit)
│   ├── neardesk-codec/             # H.264 软/硬编解码抽象层
│   ├── neardesk-input/             # 底层键鼠注入 (SendInput / CGEvent) 与服务 IPC
│   ├── neardesk-service/           # Windows SYSTEM 输入服务（Session 0 调度 + Session N 注入代理）
│   ├── neardesk-net/               # 局域网发现、TCP 控制通道、本地 WS 推流
│   └── neardesk-core/              # Host / Viewer 会话编排核心
├── src-tauri/                      # Tauri v2 桌面宿主与平台权限清单
│   └── platform/
│       ├── macos/                  # Info.plist & entitlements.plist
│       └── windows/                # PerMonitorV2 DPI app.manifest
└── src/                            # 前端界面与 WebCodecs 渲染引擎
```

## 快速开始

### 前置依赖
- Rust (1.80+)
- Node.js (20+)

### 本地检查与开发

```bash
# 1. 检查所有核心 Rust crate 编译
cargo check --workspace --exclude neardesk-app

# 2. 安装前端依赖（初始化前端模板后）
npm install

# 3. 启动 Tauri 开发模式
npm run tauri dev
```

## 平台权限说明

- **macOS**：运行被控端（Host）时，需在「系统设置 → 隐私与安全性」中授予应用 **录屏与系统录音** 及 **辅助功能** 权限。
- **Windows**：
  - `NearDesk.exe` 保持 `asInvoker` 非特权运行；通过独立的 `neardesk-service.exe`（Windows 服务 `NearDeskInput`，Session 0 调度 + 当前桌面会话 `SYSTEM` 输入代理）绕过 UIPI 限制，支持控制管理员权限窗口与 UAC 对话框（NSIS 安装时自动注册并启动，亦可在界面内一键安装/启动/卸载）。
  - 已通过 `app.manifest` 声明 `PerMonitorV2` DPI 感知，确保高分屏缩放下鼠标坐标精准对齐；首次运行请允许局域网防火墙放行端口 `9527` (TCP) 与 `9528` (UDP)。

## 编码后端与 FFmpeg 边车

- **macOS**：走原生 VideoToolbox（`neardesk-codec/src/videotoolbox.rs`），不依赖 FFmpeg。
- **Windows**：通过随包的 `ffmpeg.exe` 边车调用 GPU 编码器，探测顺序 `h264_amf` → `h264_nvenc` → `h264_qsv` → `h264_mf`（硬件 MFT）→ `h264_mf`（软件 MFT 兜底）→ JPEG。当前构建产物内含 **AMF / NVENC / MediaFoundation** 三个编码器；QSV 因 MSYS2 的 oneVPL 2.17 未通过 configure 检查暂未编入，Intel 核显现阶段由 MediaFoundation 承接。
- **硬件 MFT 不存在时的兜底**：`h264_mf` 只在系统注册了 GPU 厂商的硬件编码 MFT 时可用（Intel Quick Sync / NVIDIA / AMD 驱动各自注册）。虚拟机、只装了通用显示驱动的老机器、云主机与无头服务器上通常只有微软自带的软件 MFT，此时不再带 `-hw_encoding 1`，改用软件编码保证画面可用（帧率受 CPU 限制）；两者都不可用时才回退 JPEG。探测日志里会显示 `backend=h264_mf(hw)` 或 `backend=h264_mf(sw)`。

该边车是**自行裁剪编译**的 FFmpeg，只保留 `rawvideo` 输入、`scale` 缩放、H.264 编码器与 `flv` 封装：可执行文件约 4 MB，压缩后约 1.5 MB，安装包净增不到 2 MB。授权 LGPL-2.1-or-later（不含 GPL 组件）。构建脚本见 [`scripts/build-ffmpeg-win.sh`](scripts/build-ffmpeg-win.sh)，CI 工作流为 `Build ffmpeg sidecar`，产物发布在 `ffmpeg-sidecar-<版本>` 这个 Release 上。

Windows 打包时 `npm run build` 会调用 [`scripts/fetch-ffmpeg.mjs`](scripts/fetch-ffmpeg.mjs) 下载并校验该边车，放入 `src-tauri/binaries/ffmpeg-<target>.exe`，再由 Tauri 作为 `externalBin` 打进安装包。需要用本地自编译版本时，直接把它放到 `vendor/ffmpeg/ffmpeg.exe` 即可跳过下载。

第三方组件声明见 [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md)。

## License

MIT
