//! 并行 BT.709（TV-range）RGBA/BGRA → NV12 / YUV420P 缩放与色彩空间转换。
//!
//! 直接在 Rust 侧利用多线程完成缩放与 YUV 平面打包，让 FFmpeg 硬件编码器以原生
//! `nv12` / `yuv420p` 零滤镜接入，彻底绕过单核 / 慢速的 `swscale`（Lanczos）滤镜瓶颈。

use neardesk_capture::PixelFormat;

#[derive(Clone, Copy)]
enum OutputLayout {
    Nv12,
    Yuv420p,
}

#[inline(always)]
fn read_rgb(px: &[u8], format: PixelFormat) -> (i32, i32, i32) {
    match format {
        PixelFormat::Rgba => (px[0] as i32, px[1] as i32, px[2] as i32),
        PixelFormat::Bgra => (px[2] as i32, px[1] as i32, px[0] as i32),
        PixelFormat::Nv12 => (0, 0, 0),
    }
}

/// BT.709 studio-swing（Y: 16..235），10-bit 定点系数：187 + 629 + 63 = 879 (= 219/255 * 1024)。
#[inline(always)]
fn rgb_to_y_bt709(r: i32, g: i32, b: i32) -> u8 {
    (((187 * r + 629 * g + 63 * b + 512) >> 10) + 16).clamp(16, 235) as u8
}

/// BT.709 studio-swing（UV: 16..240），灰阶零偏移（-103 - 347 + 450 = 0，450 - 408 - 42 = 0）。
#[inline(always)]
fn rgb_to_uv_bt709(r: i32, g: i32, b: i32) -> (u8, u8) {
    let u = (((-103 * r - 347 * g + 450 * b + 512) >> 10) + 128).clamp(16, 240) as u8;
    let v = (((450 * r - 408 * g - 42 * b + 512) >> 10) + 128).clamp(16, 240) as u8;
    (u, v)
}

#[inline(always)]
fn sample_bilinear(
    row0: &[u8],
    row1: &[u8],
    x0_off: usize,
    x1_off: usize,
    wx0: u32,
    wx1: u32,
    wy0: u64,
    wy1: u64,
    format: PixelFormat,
) -> (i32, i32, i32) {
    let (r_idx, b_idx) = match format {
        PixelFormat::Rgba => (0usize, 2usize),
        PixelFormat::Bgra => (2usize, 0usize),
        PixelFormat::Nv12 => return (0, 0, 0),
    };

    let top_r = (row0[x0_off + r_idx] as u32 * wx0 + row0[x1_off + r_idx] as u32 * wx1) as u64;
    let bot_r = (row1[x0_off + r_idx] as u32 * wx0 + row1[x1_off + r_idx] as u32 * wx1) as u64;
    let r = (((top_r * wy0 + bot_r * wy1) + (1u64 << 31)) >> 32) as i32;

    let top_g = (row0[x0_off + 1] as u32 * wx0 + row0[x1_off + 1] as u32 * wx1) as u64;
    let bot_g = (row1[x0_off + 1] as u32 * wx0 + row1[x1_off + 1] as u32 * wx1) as u64;
    let g = (((top_g * wy0 + bot_g * wy1) + (1u64 << 31)) >> 32) as i32;

    let top_b = (row0[x0_off + b_idx] as u32 * wx0 + row0[x1_off + b_idx] as u32 * wx1) as u64;
    let bot_b = (row1[x0_off + b_idx] as u32 * wx0 + row1[x1_off + b_idx] as u32 * wx1) as u64;
    let b = (((top_b * wy0 + bot_b * wy1) + (1u64 << 31)) >> 32) as i32;

    (r, g, b)
}

/// 将紧致 RGBA8 / BGRA8 像素帧转换为指定偶数分辨率的 NV12（Y 平面 + 交织 UV 平面）。
pub fn convert_to_nv12(
    src: &[u8],
    format: PixelFormat,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    dst: &mut Vec<u8>,
) {
    convert_internal(src, format, in_w, in_h, out_w, out_h, OutputLayout::Nv12, dst);
}

/// 将紧致 RGBA8 / BGRA8 像素帧转换为指定偶数分辨率的 YUV420P（Y + U + V 三平面）。
pub fn convert_to_yuv420p(
    src: &[u8],
    format: PixelFormat,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    dst: &mut Vec<u8>,
) {
    convert_internal(
        src,
        format,
        in_w,
        in_h,
        out_w,
        out_h,
        OutputLayout::Yuv420p,
        dst,
    );
}

#[allow(clippy::too_many_arguments)]
fn convert_internal(
    src: &[u8],
    format: PixelFormat,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    layout: OutputLayout,
    dst: &mut Vec<u8>,
) {
    let dw = ((out_w as usize) & !1).max(2);
    let dh = ((out_h as usize) & !1).max(2);
    let y_len = dw * dh;
    let uv_len = y_len / 2;
    dst.resize(y_len + uv_len, 0);

    let sw = in_w as usize;
    let sh = in_h as usize;
    if format == PixelFormat::Nv12 {
        match layout {
            OutputLayout::Nv12 => scale_nv12(src, in_w, in_h, dw as u32, dh as u32, dst),
            OutputLayout::Yuv420p => {
                if sw == dw && sh == dh {
                    nv12_to_yuv420p(src, dw as u32, dh as u32, dst);
                } else {
                    let mut tmp = Vec::new();
                    scale_nv12(src, in_w, in_h, dw as u32, dh as u32, &mut tmp);
                    nv12_to_yuv420p(&tmp, dw as u32, dh as u32, dst);
                }
            }
        }
        return;
    }

    let expected = sw.saturating_mul(sh).saturating_mul(4);
    if sw == 0 || sh == 0 || src.len() < expected {
        let (y_plane, uv_plane) = dst.split_at_mut(y_len);
        y_plane.fill(16);
        uv_plane.fill(128);
        return;
    }

    let worker_count = if y_len >= 640 * 480 && dh >= 8 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 4)
    } else {
        1
    };

    // 预计算水平双线性查找表（非 1:1 路径复用，避免每个工作线程重复计算）。
    let x_map = if sw != dw || sh != dh {
        let step_x_fp = if dw > 1 {
            (((sw - 1) as u64) << 16) / ((dw - 1) as u64)
        } else {
            0
        };
        let mut map = Vec::with_capacity(dw);
        for dx in 0..dw {
            let sx_fp = (dx as u64) * step_x_fp;
            let x0 = ((sx_fp >> 16) as usize).min(sw - 1);
            let x1 = (x0 + 1).min(sw - 1);
            let wx1 = (sx_fp & 0xFFFF) as u32;
            let wx0 = 65536 - wx1;
            map.push((x0 * 4, x1 * 4, wx0, wx1));
        }
        Some(map)
    } else {
        None
    };

    let step_y_fp = if dh > 1 && sh > 1 {
        (((sh - 1) as u64) << 16) / ((dh - 1) as u64)
    } else {
        0
    };

    let chroma_pairs = dh / 2;
    let band_pairs = chroma_pairs.div_ceil(worker_count).max(1);
    let (y_plane, uv_all) = dst.split_at_mut(y_len);

    match layout {
        OutputLayout::Nv12 => {
            if worker_count == 1 {
                convert_band_nv12(
                    src,
                    format,
                    sw,
                    sh,
                    dw,
                    0,
                    chroma_pairs,
                    step_y_fp,
                    x_map.as_deref(),
                    y_plane,
                    uv_all,
                );
            } else {
                let y_band_bytes = band_pairs * 2 * dw;
                let uv_band_bytes = band_pairs * dw;
                let x_map_ref = x_map.as_deref();
                std::thread::scope(|scope| {
                    for (band_idx, (y_chunk, uv_chunk)) in y_plane
                        .chunks_mut(y_band_bytes)
                        .zip(uv_all.chunks_mut(uv_band_bytes))
                        .enumerate()
                    {
                        let pair_start = band_idx * band_pairs;
                        let pair_count = uv_chunk.len() / dw;
                        scope.spawn(move || {
                            convert_band_nv12(
                                src,
                                format,
                                sw,
                                sh,
                                dw,
                                pair_start,
                                pair_count,
                                step_y_fp,
                                x_map_ref,
                                y_chunk,
                                uv_chunk,
                            );
                        });
                    }
                });
            }
        }
        OutputLayout::Yuv420p => {
            let plane_len = y_len / 4;
            let (u_plane, v_plane) = uv_all.split_at_mut(plane_len);
            if worker_count == 1 {
                convert_band_yuv420p(
                    src,
                    format,
                    sw,
                    sh,
                    dw,
                    0,
                    chroma_pairs,
                    step_y_fp,
                    x_map.as_deref(),
                    y_plane,
                    u_plane,
                    v_plane,
                );
            } else {
                let y_band_bytes = band_pairs * 2 * dw;
                let uv_band_bytes = band_pairs * (dw / 2);
                let x_map_ref = x_map.as_deref();
                std::thread::scope(|scope| {
                    for (band_idx, ((y_chunk, u_chunk), v_chunk)) in y_plane
                        .chunks_mut(y_band_bytes)
                        .zip(u_plane.chunks_mut(uv_band_bytes))
                        .zip(v_plane.chunks_mut(uv_band_bytes))
                        .enumerate()
                    {
                        let pair_start = band_idx * band_pairs;
                        let pair_count = u_chunk.len() / (dw / 2);
                        scope.spawn(move || {
                            convert_band_yuv420p(
                                src,
                                format,
                                sw,
                                sh,
                                dw,
                                pair_start,
                                pair_count,
                                step_y_fp,
                                x_map_ref,
                                y_chunk,
                                u_chunk,
                                v_chunk,
                            );
                        });
                    }
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn convert_band_nv12(
    src: &[u8],
    format: PixelFormat,
    sw: usize,
    sh: usize,
    dw: usize,
    pair_start: usize,
    pair_count: usize,
    step_y_fp: u64,
    x_map: Option<&[(usize, usize, u32, u32)]>,
    y_out: &mut [u8],
    uv_out: &mut [u8],
) {
    let src_stride = sw * 4;
    if let Some(map) = x_map {
        for local_pair in 0..pair_count {
            let dy0 = (pair_start + local_pair) * 2;
            let dy1 = dy0 + 1;

            let sy0_fp = (dy0 as u64) * step_y_fp;
            let sy0_a = ((sy0_fp >> 16) as usize).min(sh - 1);
            let sy0_b = (sy0_a + 1).min(sh - 1);
            let wy0_1 = (sy0_fp & 0xFFFF) as u64;
            let wy0_0 = 65536 - wy0_1;

            let sy1_fp = (dy1 as u64) * step_y_fp;
            let sy1_a = ((sy1_fp >> 16) as usize).min(sh - 1);
            let sy1_b = (sy1_a + 1).min(sh - 1);
            let wy1_1 = (sy1_fp & 0xFFFF) as u64;
            let wy1_0 = 65536 - wy1_1;

            let r0a = &src[sy0_a * src_stride..(sy0_a + 1) * src_stride];
            let r0b = &src[sy0_b * src_stride..(sy0_b + 1) * src_stride];
            let r1a = &src[sy1_a * src_stride..(sy1_a + 1) * src_stride];
            let r1b = &src[sy1_b * src_stride..(sy1_b + 1) * src_stride];

            let (y_row0, y_row1) =
                y_out[local_pair * 2 * dw..(local_pair * 2 + 2) * dw].split_at_mut(dw);
            let uv_row = &mut uv_out[local_pair * dw..(local_pair + 1) * dw];

            for cx in 0..(dw / 2) {
                let x0 = cx * 2;
                let x1 = x0 + 1;
                let (x0_0, x0_1, wx0_0, wx0_1) = map[x0];
                let (x1_0, x1_1, wx1_0, wx1_1) = map[x1];

                let (r00, g00, b00) =
                    sample_bilinear(r0a, r0b, x0_0, x0_1, wx0_0, wx0_1, wy0_0, wy0_1, format);
                let (r01, g01, b01) =
                    sample_bilinear(r0a, r0b, x1_0, x1_1, wx1_0, wx1_1, wy0_0, wy0_1, format);
                let (r10, g10, b10) =
                    sample_bilinear(r1a, r1b, x0_0, x0_1, wx0_0, wx0_1, wy1_0, wy1_1, format);
                let (r11, g11, b11) =
                    sample_bilinear(r1a, r1b, x1_0, x1_1, wx1_0, wx1_1, wy1_0, wy1_1, format);

                y_row0[x0] = rgb_to_y_bt709(r00, g00, b00);
                y_row0[x1] = rgb_to_y_bt709(r01, g01, b01);
                y_row1[x0] = rgb_to_y_bt709(r10, g10, b10);
                y_row1[x1] = rgb_to_y_bt709(r11, g11, b11);

                let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
                let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
                let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
                let (u, v) = rgb_to_uv_bt709(r_avg, g_avg, b_avg);
                uv_row[x0] = u;
                uv_row[x1] = v;
            }
        }
        return;
    }

    for local_pair in 0..pair_count {
        let sy = (pair_start + local_pair) * 2;
        let row0 = &src[sy * src_stride..(sy + 1) * src_stride];
        let row1 = &src[(sy + 1) * src_stride..(sy + 2) * src_stride];

        let (y_row0, y_row1) =
            y_out[local_pair * 2 * dw..(local_pair * 2 + 2) * dw].split_at_mut(dw);
        let uv_row = &mut uv_out[local_pair * dw..(local_pair + 1) * dw];

        for cx in 0..(dw / 2) {
            let x0 = cx * 2;
            let x1 = x0 + 1;
            let off0 = x0 * 4;
            let off1 = off0 + 4;

            let (r00, g00, b00) = read_rgb(&row0[off0..off0 + 4], format);
            let (r01, g01, b01) = read_rgb(&row0[off1..off1 + 4], format);
            let (r10, g10, b10) = read_rgb(&row1[off0..off0 + 4], format);
            let (r11, g11, b11) = read_rgb(&row1[off1..off1 + 4], format);

            y_row0[x0] = rgb_to_y_bt709(r00, g00, b00);
            y_row0[x1] = rgb_to_y_bt709(r01, g01, b01);
            y_row1[x0] = rgb_to_y_bt709(r10, g10, b10);
            y_row1[x1] = rgb_to_y_bt709(r11, g11, b11);

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
            let (u, v) = rgb_to_uv_bt709(r_avg, g_avg, b_avg);
            uv_row[x0] = u;
            uv_row[x1] = v;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn convert_band_yuv420p(
    src: &[u8],
    format: PixelFormat,
    sw: usize,
    sh: usize,
    dw: usize,
    pair_start: usize,
    pair_count: usize,
    step_y_fp: u64,
    x_map: Option<&[(usize, usize, u32, u32)]>,
    y_out: &mut [u8],
    u_out: &mut [u8],
    v_out: &mut [u8],
) {
    let src_stride = sw * 4;
    let chroma_w = dw / 2;
    if let Some(map) = x_map {
        for local_pair in 0..pair_count {
            let dy0 = (pair_start + local_pair) * 2;
            let dy1 = dy0 + 1;

            let sy0_fp = (dy0 as u64) * step_y_fp;
            let sy0_a = ((sy0_fp >> 16) as usize).min(sh - 1);
            let sy0_b = (sy0_a + 1).min(sh - 1);
            let wy0_1 = (sy0_fp & 0xFFFF) as u64;
            let wy0_0 = 65536 - wy0_1;

            let sy1_fp = (dy1 as u64) * step_y_fp;
            let sy1_a = ((sy1_fp >> 16) as usize).min(sh - 1);
            let sy1_b = (sy1_a + 1).min(sh - 1);
            let wy1_1 = (sy1_fp & 0xFFFF) as u64;
            let wy1_0 = 65536 - wy1_1;

            let r0a = &src[sy0_a * src_stride..(sy0_a + 1) * src_stride];
            let r0b = &src[sy0_b * src_stride..(sy0_b + 1) * src_stride];
            let r1a = &src[sy1_a * src_stride..(sy1_a + 1) * src_stride];
            let r1b = &src[sy1_b * src_stride..(sy1_b + 1) * src_stride];

            let (y_row0, y_row1) =
                y_out[local_pair * 2 * dw..(local_pair * 2 + 2) * dw].split_at_mut(dw);
            let u_row = &mut u_out[local_pair * chroma_w..(local_pair + 1) * chroma_w];
            let v_row = &mut v_out[local_pair * chroma_w..(local_pair + 1) * chroma_w];

            for cx in 0..chroma_w {
                let x0 = cx * 2;
                let x1 = x0 + 1;
                let (x0_0, x0_1, wx0_0, wx0_1) = map[x0];
                let (x1_0, x1_1, wx1_0, wx1_1) = map[x1];

                let (r00, g00, b00) =
                    sample_bilinear(r0a, r0b, x0_0, x0_1, wx0_0, wx0_1, wy0_0, wy0_1, format);
                let (r01, g01, b01) =
                    sample_bilinear(r0a, r0b, x1_0, x1_1, wx1_0, wx1_1, wy0_0, wy0_1, format);
                let (r10, g10, b10) =
                    sample_bilinear(r1a, r1b, x0_0, x0_1, wx0_0, wx0_1, wy1_0, wy1_1, format);
                let (r11, g11, b11) =
                    sample_bilinear(r1a, r1b, x1_0, x1_1, wx1_0, wx1_1, wy1_0, wy1_1, format);

                y_row0[x0] = rgb_to_y_bt709(r00, g00, b00);
                y_row0[x1] = rgb_to_y_bt709(r01, g01, b01);
                y_row1[x0] = rgb_to_y_bt709(r10, g10, b10);
                y_row1[x1] = rgb_to_y_bt709(r11, g11, b11);

                let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
                let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
                let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
                let (u, v) = rgb_to_uv_bt709(r_avg, g_avg, b_avg);
                u_row[cx] = u;
                v_row[cx] = v;
            }
        }
        return;
    }

    for local_pair in 0..pair_count {
        let sy = (pair_start + local_pair) * 2;
        let row0 = &src[sy * src_stride..(sy + 1) * src_stride];
        let row1 = &src[(sy + 1) * src_stride..(sy + 2) * src_stride];

        let (y_row0, y_row1) =
            y_out[local_pair * 2 * dw..(local_pair * 2 + 2) * dw].split_at_mut(dw);
        let u_row = &mut u_out[local_pair * chroma_w..(local_pair + 1) * chroma_w];
        let v_row = &mut v_out[local_pair * chroma_w..(local_pair + 1) * chroma_w];

        for cx in 0..chroma_w {
            let x0 = cx * 2;
            let x1 = x0 + 1;
            let off0 = x0 * 4;
            let off1 = off0 + 4;

            let (r00, g00, b00) = read_rgb(&row0[off0..off0 + 4], format);
            let (r01, g01, b01) = read_rgb(&row0[off1..off1 + 4], format);
            let (r10, g10, b10) = read_rgb(&row1[off0..off0 + 4], format);
            let (r11, g11, b11) = read_rgb(&row1[off1..off1 + 4], format);

            y_row0[x0] = rgb_to_y_bt709(r00, g00, b00);
            y_row0[x1] = rgb_to_y_bt709(r01, g01, b01);
            y_row1[x0] = rgb_to_y_bt709(r10, g10, b10);
            y_row1[x1] = rgb_to_y_bt709(r11, g11, b11);

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
            let (u, v) = rgb_to_uv_bt709(r_avg, g_avg, b_avg);
            u_row[cx] = u;
            v_row[cx] = v;
        }
    }
}

/// 将紧致 NV12 平面重排为 YUV420P（供 `libx264` 使用）。
pub fn nv12_to_yuv420p(nv12: &[u8], width: u32, height: u32, dst: &mut Vec<u8>) {
    let w = ((width as usize) & !1).max(2);
    let h = ((height as usize) & !1).max(2);
    let y_len = w * h;
    let chroma_len = y_len / 4;
    let total = y_len + chroma_len * 2;
    dst.resize(total, 0);
    if nv12.len() < total {
        let (y_plane, uv_plane) = dst.split_at_mut(y_len);
        y_plane.fill(16);
        uv_plane.fill(128);
        return;
    }

    let (y_dst, uv_dst) = dst.split_at_mut(y_len);
    y_dst.copy_from_slice(&nv12[..y_len]);
    let (u_dst, v_dst) = uv_dst.split_at_mut(chroma_len);
    let uv_src = &nv12[y_len..total];
    for ((pair, u), v) in uv_src
        .chunks_exact(2)
        .zip(u_dst.iter_mut())
        .zip(v_dst.iter_mut())
    {
        *u = pair[0];
        *v = pair[1];
    }
}

/// 缩放 NV12 图像到指定偶数分辨率（当编码分辨率与源 NV12 尺寸不一致时使用）。
pub fn scale_nv12(
    nv12: &[u8],
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    dst: &mut Vec<u8>,
) {
    let sw = (in_w as usize).max(2);
    let sh = (in_h as usize).max(2);
    let dw = ((out_w as usize) & !1).max(2);
    let dh = ((out_h as usize) & !1).max(2);
    let dst_y = dw * dh;
    let dst_total = dst_y + dst_y / 2;
    dst.resize(dst_total, 0);

    let src_y = sw * sh;
    let src_total = src_y + src_y / 2;
    if nv12.len() < src_total {
        let (y_plane, uv_plane) = dst.split_at_mut(dst_y);
        y_plane.fill(16);
        uv_plane.fill(128);
        return;
    }
    if sw == dw && sh == dh {
        dst.copy_from_slice(&nv12[..dst_total]);
        return;
    }

    let (y_src, uv_src) = nv12[..src_total].split_at(src_y);
    let (y_dst, uv_dst) = dst.split_at_mut(dst_y);
    for dy in 0..dh {
        let sy = (dy * sh / dh).min(sh - 1);
        let srow = &y_src[sy * sw..(sy + 1) * sw];
        let drow = &mut y_dst[dy * dw..(dy + 1) * dw];
        for (dx, out) in drow.iter_mut().enumerate() {
            let sx = (dx * sw / dw).min(sw - 1);
            *out = srow[sx];
        }
    }

    let src_uv_w = sw / 2;
    let src_uv_h = sh / 2;
    let dst_uv_w = dw / 2;
    let dst_uv_h = dh / 2;
    for cy in 0..dst_uv_h {
        let sy = (cy * src_uv_h / dst_uv_h).min(src_uv_h - 1);
        let srow = &uv_src[sy * sw..(sy + 1) * sw];
        let drow = &mut uv_dst[cy * dw..(cy + 1) * dw];
        for cx in 0..dst_uv_w {
            let sx = (cx * src_uv_w / dst_uv_w).min(src_uv_w - 1);
            drow[cx * 2] = srow[sx * 2];
            drow[cx * 2 + 1] = srow[sx * 2 + 1];
        }
    }
}

/// 将 BT.709（TV-range）NV12 帧转换为 RGB8（供软件 JPEG 回退路径使用）。
pub fn nv12_to_rgb(
    nv12: &[u8],
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    dst: &mut Vec<u8>,
) {
    let sw = in_w as usize;
    let sh = in_h as usize;
    let dw = out_w as usize;
    let dh = out_h as usize;
    dst.resize(dw * dh * 3, 0);
    if sw < 2 || sh < 2 || dw == 0 || dh == 0 {
        return;
    }
    let y_len = sw * sh;
    let total = y_len + y_len / 2;
    if nv12.len() < total {
        return;
    }

    let (y_plane, uv_plane) = nv12[..total].split_at(y_len);
    for dy in 0..dh {
        let sy = if dh == sh {
            dy
        } else {
            (dy * sh / dh).min(sh - 1)
        };
        let y_row = &y_plane[sy * sw..(sy + 1) * sw];
        let uv_row = &uv_plane[(sy / 2) * sw..((sy / 2) + 1) * sw];
        let out_row = &mut dst[dy * dw * 3..(dy + 1) * dw * 3];

        for dx in 0..dw {
            let sx = if dw == sw {
                dx
            } else {
                (dx * sw / dw).min(sw - 1)
            };
            let uv_idx = (sx & !1).min(sw.saturating_sub(2));
            let c = (y_row[sx] as i32 - 16).max(0);
            let d = uv_row[uv_idx] as i32 - 128;
            let e = uv_row[uv_idx + 1] as i32 - 128;

            let r = ((1192 * c + 1836 * e + 512) >> 10).clamp(0, 255) as u8;
            let g = ((1192 * c - 218 * d - 547 * e + 512) >> 10).clamp(0, 255) as u8;
            let b = ((1192 * c + 2166 * d + 512) >> 10).clamp(0, 255) as u8;
            let off = dx * 3;
            out_row[off] = r;
            out_row[off + 1] = g;
            out_row[off + 2] = b;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill_solid(w: u32, h: u32, c0: u8, c1: u8, c2: u8, c3: u8) -> Vec<u8> {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for px in buf.chunks_exact_mut(4) {
            px[0] = c0;
            px[1] = c1;
            px[2] = c2;
            px[3] = c3;
        }
        buf
    }

    #[test]
    fn nv12_and_yuv420p_match_bt709_across_rgba_and_bgra() {
        let (w, h) = (16u32, 12u32);
        let mut nv12_rgba = Vec::new();
        let mut nv12_bgra = Vec::new();
        let mut yuv_rgba = Vec::new();
        let mut yuv_bgra = Vec::new();

        for (r, g, b) in [(0, 0, 0), (255, 255, 255), (255, 0, 0), (0, 255, 0), (0, 0, 255)] {
            let rgba = fill_solid(w, h, r, g, b, 255);
            let bgra = fill_solid(w, h, b, g, r, 255);
            convert_to_nv12(&rgba, PixelFormat::Rgba, w, h, w, h, &mut nv12_rgba);
            convert_to_nv12(&bgra, PixelFormat::Bgra, w, h, w, h, &mut nv12_bgra);
            assert_eq!(nv12_rgba.len(), (w * h * 3 / 2) as usize);
            assert_eq!(nv12_rgba, nv12_bgra);

            convert_to_yuv420p(&rgba, PixelFormat::Rgba, w, h, w, h, &mut yuv_rgba);
            convert_to_yuv420p(&bgra, PixelFormat::Bgra, w, h, w, h, &mut yuv_bgra);
            assert_eq!(yuv_rgba.len(), (w * h * 3 / 2) as usize);
            assert_eq!(yuv_rgba, yuv_bgra);
        }

        // 最后一个颜色为纯蓝 (0, 0, 255)：BT.709 Y≈32, U=240, V≈118
        assert_eq!(nv12_rgba[0], 32);
        assert_eq!(nv12_rgba[(w * h) as usize], 240);
        assert_eq!(nv12_rgba[(w * h) as usize + 1], 118);

        // 纯白应产出 (Y=235, U=128, V=128)
        let white = fill_solid(w, h, 255, 255, 255, 255);
        convert_to_nv12(&white, PixelFormat::Rgba, w, h, w, h, &mut nv12_rgba);
        assert_eq!(nv12_rgba[0], 235);
        assert_eq!(nv12_rgba[(w * h) as usize], 128);
        assert_eq!(nv12_rgba[(w * h) as usize + 1], 128);
    }

    #[test]
    fn downscales_large_frame_in_parallel_without_panicking() {
        let (in_w, in_h) = (1920u32, 1080u32);
        let (out_w, out_h) = (1280u32, 720u32);
        let bgra = fill_solid(in_w, in_h, 40, 180, 90, 255);
        let mut nv12 = Vec::new();
        convert_to_nv12(&bgra, PixelFormat::Bgra, in_w, in_h, out_w, out_h, &mut nv12);
        assert_eq!(nv12.len(), (out_w * out_h * 3 / 2) as usize);

        let mut yuv = Vec::new();
        convert_to_yuv420p(&bgra, PixelFormat::Bgra, in_w, in_h, out_w, out_h, &mut yuv);
        assert_eq!(yuv.len(), (out_w * out_h * 3 / 2) as usize);
    }

    #[test]
    fn nv12_to_yuv420p_and_rgb_roundtrip_colors() {
        let (w, h) = (8u32, 8u32);
        let bgra = fill_solid(w, h, 0, 0, 255, 255); // 纯红 (R=255, G=0, B=0)
        let mut nv12 = Vec::new();
        convert_to_nv12(&bgra, PixelFormat::Bgra, w, h, w, h, &mut nv12);

        let mut expected_yuv = Vec::new();
        convert_to_yuv420p(&bgra, PixelFormat::Bgra, w, h, w, h, &mut expected_yuv);

        let mut converted_yuv = Vec::new();
        nv12_to_yuv420p(&nv12, w, h, &mut converted_yuv);
        assert_eq!(converted_yuv, expected_yuv);

        let mut rgb = Vec::new();
        nv12_to_rgb(&nv12, w, h, w, h, &mut rgb);
        assert_eq!(rgb.len(), (w * h * 3) as usize);
        assert!(rgb[0] >= 245 && rgb[1] <= 10 && rgb[2] <= 10, "RGB={:?}", &rgb[..3]);
    }
}
