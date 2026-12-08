# 第三方组件声明

## FFmpeg（Windows 边车）

NearDesk 的 Windows 安装包内附带一个自行裁剪编译的 `ffmpeg.exe`，用于调用 GPU 硬件编码器。

- 项目主页：<https://ffmpeg.org/>
- 授权：LGPL-2.1-or-later（构建时未启用 `--enable-gpl`、`--enable-nonfree`，不含 x264 等 GPL 组件）
- 启用组件：`rawvideo` 解复用/解码、`scale` / `format` 滤镜、`h264_nvenc` / `h264_amf` / `h264_mf` 编码器、`flv` 封装
- 版本：8.1.4（构建产物见 Release `ffmpeg-sidecar-8.1.4`）
- 构建脚本：<https://github.com/zzerfu/NearDesk/blob/main/scripts/build-ffmpeg-win.sh>
- 源码：<https://ffmpeg.org/releases/>（对应版本号见 Release 说明）

NVENC / AMF / QSV 的运行时库由显卡驱动提供，不随本安装包分发。

> FFmpeg is a trademark of Fabrice Bellard, originator of the FFmpeg project.
