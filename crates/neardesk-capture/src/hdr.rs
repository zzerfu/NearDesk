//! HDR（线性 scRGB / FP16）到标准 SDR sRGB 的色调映射与编码辅助。
//!
//! Windows 开启 HDR 时，DWM 桌面帧格式为 `DXGI_FORMAT_R16G16B16A16_FLOAT`（线性 scRGB，
//! `1.0 = 80 nits`，常规 SDR 窗口内容会先乘以 `SDRWhiteLevel / 1000.0`）。
//! 若直接通过 8-bit `DuplicateOutput` 采集，DWM 会把线性亮度直接截断并当成 sRGB，
//! 导致浅色 UI 过曝发白、暗部偏暗。本模块用于 CPU 回落路径与数学单元测试。

/// 将 IEEE 754 binary16（half float）解码为 `f32`。
#[inline]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1F);
    let mant = u32::from(bits & 0x03FF);

    let f32_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // 次正规数：规范化到 float32 指数域 (bias 127 - 15 = 112)
            let mut m = mant;
            let mut e = 127i32 - 14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            sign | ((e as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        // Inf / NaN
        sign | (0xFF << 23) | (mant << 13)
    } else {
        sign | ((exp + (127 - 15)) << 23) | (mant << 13)
    };
    f32::from_bits(f32_bits)
}

/// 标准 IEC 61966-2-1 线性光 `[0.0, 1.0]` 到 8-bit sRGB 的分段传递函数。
#[inline]
pub fn linear_to_srgb_u8(v: f32) -> u8 {
    let clamped = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    let encoded = if clamped <= 0.003_130_8 {
        12.92 * clamped
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round().clamp(0.0, 255.0) as u8
}

/// 将 Windows 线性 scRGB 像素归一化到 SDR 空间并保色相映射至 8-bit sRGB。
#[inline]
pub fn tonemap_scrgb_to_srgb_u8(r: f32, g: f32, b: f32, inv_sdr_white: f32) -> (u8, u8, u8) {
    let scale = if inv_sdr_white.is_finite() && inv_sdr_white > 0.0 {
        inv_sdr_white
    } else {
        1.0
    };
    let mut nr = if r.is_finite() { r.max(0.0) * scale } else { 0.0 };
    let mut ng = if g.is_finite() { g.max(0.0) * scale } else { 0.0 };
    let mut nb = if b.is_finite() { b.max(0.0) * scale } else { 0.0 };

    // SDR 区域（peak <= 1.0）1:1 精确还原；HDR 高光（peak > 1.0）按峰值等比压回 [0, 1] 保留色相。
    let peak = nr.max(ng).max(nb);
    if peak > 1.0 {
        let inv_peak = 1.0 / peak;
        nr *= inv_peak;
        ng *= inv_peak;
        nb *= inv_peak;
    }

    (
        linear_to_srgb_u8(nr),
        linear_to_srgb_u8(ng),
        linear_to_srgb_u8(nb),
    )
}

/// 将单行 `DXGI_FORMAT_R16G16B16A16_FLOAT` 像素转换为紧致 `BGRA8`（sRGB）。
pub fn convert_fp16_row_to_bgra(
    src_row: &[u8],
    width: usize,
    inv_sdr_white: f32,
    dst_row: &mut [u8],
) {
    let pixel_count = width
        .min(src_row.len() / 8)
        .min(dst_row.len() / 4);
    for x in 0..pixel_count {
        let s = x * 8;
        let d = x * 4;
        let r = f16_to_f32(u16::from_le_bytes([src_row[s], src_row[s + 1]]));
        let g = f16_to_f32(u16::from_le_bytes([src_row[s + 2], src_row[s + 3]]));
        let b = f16_to_f32(u16::from_le_bytes([src_row[s + 4], src_row[s + 5]]));
        let (sr, sg, sb) = tonemap_scrgb_to_srgb_u8(r, g, b, inv_sdr_white);
        dst_row[d] = sb;
        dst_row[d + 1] = sg;
        dst_row[d + 2] = sr;
        dst_row[d + 3] = 255;
    }
}

/// 将整帧已映射的 `DXGI_FORMAT_R16G16B16A16_FLOAT` 内存转换到紧致 `BGRA8` 缓冲。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn convert_fp16_frame_to_bgra(
    src_rows: &[u8],
    row_pitch: usize,
    width: usize,
    height: usize,
    inv_sdr_white: f32,
    dst: &mut Vec<u8>,
) {
    let out_stride = width * 4;
    dst.resize(out_stride * height, 0);
    let min_src_row = width * 8;
    if row_pitch < min_src_row {
        dst.fill(0);
        return;
    }
    for y in 0..height {
        let s_off = y * row_pitch;
        let d_off = y * out_stride;
        if s_off + min_src_row > src_rows.len() {
            break;
        }
        convert_fp16_row_to_bgra(
            &src_rows[s_off..s_off + min_src_row],
            width,
            inv_sdr_white,
            &mut dst[d_off..d_off + out_stride],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn srgb_u8_to_linear(v: u8) -> f32 {
        let s = f32::from(v) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }

    fn f32_to_f16_bits(v: f32) -> u16 {
        let bits = v.to_bits();
        let sign = ((bits >> 31) & 1) as u16;
        let exp = ((bits >> 23) & 0xFF) as i32;
        let frac = bits & 0x007F_FFFF;
        if exp == 255 {
            return (sign << 15) | (0x1F << 10) | u16::from(frac != 0);
        }
        let half_exp = exp - 127 + 15;
        if half_exp >= 31 {
            return (sign << 15) | (0x1F << 10);
        }
        if half_exp <= 0 {
            if half_exp < -10 {
                return sign << 15;
            }
            let shift = 14 - half_exp;
            let sub = ((frac | 0x0080_0000) >> shift) as u16;
            return (sign << 15) | sub;
        }
        (sign << 15) | ((half_exp as u16) << 10) | ((frac >> 13) as u16)
    }

    #[test]
    fn decodes_ieee_f16_values() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert!((f16_to_f32(0x3C00) - 1.0).abs() < 1e-6);
        assert!((f16_to_f32(0x4100) - 2.5).abs() < 1e-6);
        assert!((f16_to_f32(0xB800) + 0.5).abs() < 1e-6);
        let sub = f16_to_f32(0x0001);
        assert!(sub > 0.0 && (sub - 2.0f32.powi(-24)).abs() < 1e-10);
    }

    #[test]
    fn restores_windows_hdr_sdr_white_level_roundtrip() {
        // 模拟 Windows SDRWhiteLevel = 2500（即 200 nits / 2.5 倍线性亮度）
        let sdr_scale = 2.5f32;
        let inv_sdr_white = 1000.0 / 2500.0;

        for expected in [0u8, 25, 65, 115, 128, 175, 212, 240, 255] {
            let lin = srgb_u8_to_linear(expected) * sdr_scale;
            let (r, g, b) = tonemap_scrgb_to_srgb_u8(lin, lin, lin, inv_sdr_white);
            assert!(
                r.abs_diff(expected) <= 1 && g == r && b == r,
                "expected={expected}, got=({r},{g},{b})"
            );
        }
    }

    #[test]
    fn preserves_hue_on_hdr_highlights_and_handles_negative_nan() {
        // HDR 高光 (6.0, 2.0, 0.5) 应保持比例 12:4:1 不裁切失真成白/黄
        let (r, g, b) = tonemap_scrgb_to_srgb_u8(6.0, 2.0, 0.5, 0.4);
        assert_eq!(r, 255);
        assert!(g > b && g > 140 && g < 170, "g={g}");
        assert!(b > 80 && b < 110, "b={b}");

        assert_eq!(
            tonemap_scrgb_to_srgb_u8(-0.2, f32::NAN, f32::INFINITY, 0.4),
            (0, 0, 0)
        );
    }

    #[test]
    fn converts_fp16_row_to_srgb_bgra() {
        let mut src = Vec::new();
        // 像素 0: 纯红在 2.5x SDR 白点下
        for comp in [2.5f32, 0.0, 0.0, 1.0] {
            src.extend_from_slice(&f32_to_f16_bits(comp).to_le_bytes());
        }
        // 像素 1: 中灰 (sRGB 128 -> linear ~0.21586 * 2.5 = 0.53965)
        let gray_lin = srgb_u8_to_linear(128) * 2.5;
        for comp in [gray_lin, gray_lin, gray_lin, 1.0] {
            src.extend_from_slice(&f32_to_f16_bits(comp).to_le_bytes());
        }

        let mut bgra = vec![0u8; 8];
        convert_fp16_row_to_bgra(&src, 2, 0.4, &mut bgra);
        assert_eq!(&bgra[0..4], &[0, 0, 255, 255]);
        assert!(bgra[4].abs_diff(128) <= 1);
        assert_eq!(bgra[4], bgra[5]);
        assert_eq!(bgra[5], bgra[6]);
        assert_eq!(bgra[7], 255);
    }
}
