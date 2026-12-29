//! Windows 客户端侧：通过 `\\.\pipe\neardesk-capture-v1` 从 SYSTEM 代理抓取安全桌面（UAC `Winlogon` / 锁屏）。

use crate::DisplayInfo;
use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

const CAPTURE_PIPE_NAME: &str = r"\\.\pipe\neardesk-capture-v1";
const CAPTURE_MAGIC: u32 = 0x4E44_4331; // "NDC1"
const MAX_CAPTURE_BYTES: usize = 3840 * 2160 * 4;
const RECONNECT_BACKOFF: Duration = Duration::from_millis(1_500);

pub struct ServiceCaptureClient {
    pipe: Option<File>,
    last_connect_attempt: Option<Instant>,
}

impl ServiceCaptureClient {
    pub fn new() -> Self {
        Self {
            pipe: None,
            last_connect_attempt: None,
        }
    }

    pub fn disconnect(&mut self) {
        self.pipe = None;
        self.last_connect_attempt = None;
    }

    fn ensure_connected(&mut self) -> Result<&mut File> {
        if self.pipe.is_none() {
            if let Some(prev) = self.last_connect_attempt {
                if prev.elapsed() < RECONNECT_BACKOFF {
                    bail!("等待安全桌面抓屏管道重连退避");
                }
            }
            self.last_connect_attempt = Some(Instant::now());
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(CAPTURE_PIPE_NAME)
                .context("打开安全桌面抓屏管道失败")?;
            self.pipe = Some(file);
        }
        self.pipe
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("抓屏管道不可用"))
    }

    pub fn capture_frame(
        &mut self,
        info: &DisplayInfo,
        max_width: u32,
    ) -> Result<(u32, u32, Vec<u8>)> {
        let mut req = [0u8; 24];
        req[0..4].copy_from_slice(&CAPTURE_MAGIC.to_le_bytes());
        req[4..8].copy_from_slice(&info.x.to_le_bytes());
        req[8..12].copy_from_slice(&info.y.to_le_bytes());
        req[12..16].copy_from_slice(&info.width.to_le_bytes());
        req[16..20].copy_from_slice(&info.height.to_le_bytes());
        req[20..24].copy_from_slice(&max_width.to_le_bytes());

        let res = (|| -> Result<(u32, u32, Vec<u8>)> {
            let file = self.ensure_connected()?;
            file.write_all(&req).context("发送安全桌面抓屏请求失败")?;
            file.flush().context("刷新抓屏请求失败")?;

            let mut hdr = [0u8; 16];
            file.read_exact(&mut hdr).context("读取抓屏响应头失败")?;
            let status = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let out_w = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
            let out_h = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
            let data_len = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as usize;

            if status != 0 {
                bail!("SYSTEM 安全桌面抓屏失败（status={status}）");
            }
            let expected_len = (out_w as usize)
                .checked_mul(out_h as usize)
                .and_then(|px| px.checked_mul(4))
                .context("抓屏分辨率溢出")?;
            if data_len == 0 || data_len != expected_len || data_len > MAX_CAPTURE_BYTES {
                bail!("抓屏响应长度异常：{data_len}（期望 {expected_len}）");
            }

            let mut pixels = vec![0u8; data_len];
            file.read_exact(&mut pixels)
                .context("读取抓屏像素数据失败")?;
            Ok((out_w, out_h, pixels))
        })();

        if res.is_err() {
            self.pipe = None;
        }
        res
    }
}
