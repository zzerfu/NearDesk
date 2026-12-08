//! Windows 系统音频采集：基于 WASAPI Loopback 捕获默认输出设备的系统混音。

use crate::audio::{
    mix_interleaved_f32_to_stereo_s16le, mix_interleaved_i16_to_stereo_s16le, AudioChunk,
    AudioFormatInfo,
};
use anyhow::{anyhow, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

const TARGET_CHANNELS: u8 = 2;
const WAVE_FORMAT_PCM_TAG: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;

#[derive(Clone, Copy)]
enum SampleKind {
    Float32,
    Pcm16,
}

struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct MixFormatGuard(*mut WAVEFORMATEX);

impl Drop for MixFormatGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.cast())) };
        }
    }
}

unsafe fn detect_sample_kind(fmt: *const WAVEFORMATEX) -> Result<(u32, usize, SampleKind)> {
    let wf = unsafe { *fmt };
    let sample_rate = wf.nSamplesPerSec;
    let channels = (wf.nChannels as usize).max(1);
    let bits = wf.wBitsPerSample;
    let tag = wf.wFormatTag;

    let kind = if tag == WAVE_FORMAT_IEEE_FLOAT_TAG && bits == 32 {
        SampleKind::Float32
    } else if tag == WAVE_FORMAT_PCM_TAG && bits == 16 {
        SampleKind::Pcm16
    } else if u32::from(tag) == WAVE_FORMAT_EXTENSIBLE {
        let ext = fmt.cast::<WAVEFORMATEXTENSIBLE>();
        let subformat = unsafe { (*ext).SubFormat };
        if subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
            SampleKind::Float32
        } else if subformat == KSDATAFORMAT_SUBTYPE_PCM && bits == 16 {
            SampleKind::Pcm16
        } else {
            return Err(anyhow!(
                "不支持的 WASAPI 音频格式：bits={bits}, subformat={subformat:?}"
            ));
        }
    } else {
        return Err(anyhow!("不支持的 WASAPI 音频格式：tag={tag}, bits={bits}"));
    };

    Ok((sample_rate, channels, kind))
}

pub(crate) struct PlatformAudioSource {
    rx: Receiver<AudioChunk>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    format: AudioFormatInfo,
}

impl PlatformAudioSource {
    pub fn new() -> Result<Self> {
        let (init_tx, init_rx) = sync_channel::<Result<AudioFormatInfo>>(1);
        let (chunk_tx, chunk_rx) = sync_channel(16);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        let worker = std::thread::Builder::new()
            .name("neardesk-wasapi-audio".into())
            .spawn(move || {
                capture_thread(init_tx, chunk_tx, stop_bg);
            })
            .map_err(|err| anyhow!("创建音频采集线程失败：{err}"))?;

        let format = match init_rx.recv() {
            Ok(Ok(fmt)) => fmt,
            Ok(Err(err)) => {
                stop.store(true, Ordering::Release);
                let _ = worker.join();
                return Err(err);
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                let _ = worker.join();
                return Err(anyhow!("WASAPI 音频采集初始化意外退出"));
            }
        };

        Ok(Self {
            rx: chunk_rx,
            stop,
            worker: Some(worker),
            format,
        })
    }

    pub fn format(&self) -> AudioFormatInfo {
        self.format
    }

    pub fn next_chunk(&mut self, timeout: Duration) -> Result<Option<AudioChunk>> {
        match self.rx.recv_timeout(timeout) {
            Ok(chunk) => Ok(Some(chunk)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(anyhow!("WASAPI 音频采集线程已退出")),
        }
    }
}

impl Drop for PlatformAudioSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn capture_thread(
    init_tx: SyncSender<Result<AudioFormatInfo>>,
    chunk_tx: SyncSender<AudioChunk>,
    stop: Arc<AtomicBool>,
) {
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let _com = ComGuard(hr.is_ok());

    let setup = unsafe { setup_wasapi() };
    let (audio_client, capture_client, sample_rate, src_channels, sample_kind) = match setup {
        Ok(tuple) => tuple,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let _ = init_tx.send(Ok(AudioFormatInfo {
        sample_rate,
        channels: TARGET_CHANNELS,
    }));

    let started = Instant::now();
    let chunk_bytes = ((sample_rate as usize / 50).max(1)) * usize::from(TARGET_CHANNELS) * 2;
    let mut acc: Vec<u8> = Vec::with_capacity(chunk_bytes * 2);

    while !stop.load(Ordering::Acquire) {
        let mut had_packet = false;
        loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let packet_frames = match unsafe { capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(_) => {
                    let _ = unsafe { audio_client.Stop() };
                    return;
                }
            };
            if packet_frames == 0 {
                break;
            }
            had_packet = true;

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            if unsafe {
                capture_client.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
            }
            .is_err()
            {
                let _ = unsafe { audio_client.Stop() };
                return;
            }

            if num_frames > 0 {
                let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                if is_silent || data_ptr.is_null() {
                    let silent_bytes = (num_frames as usize) * usize::from(TARGET_CHANNELS) * 2;
                    acc.resize(acc.len() + silent_bytes, 0);
                } else {
                    match sample_kind {
                        SampleKind::Float32 => {
                            let sample_count = (num_frames as usize) * src_channels;
                            let bytes = unsafe {
                                std::slice::from_raw_parts(data_ptr, sample_count * 4)
                            };
                            let floats: Vec<f32> = bytes
                                .chunks_exact(4)
                                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                                .collect();
                            mix_interleaved_f32_to_stereo_s16le(&floats, src_channels, &mut acc);
                        }
                        SampleKind::Pcm16 => {
                            let sample_count = (num_frames as usize) * src_channels;
                            let bytes = unsafe {
                                std::slice::from_raw_parts(data_ptr, sample_count * 2)
                            };
                            let ints: Vec<i16> = bytes
                                .chunks_exact(2)
                                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                                .collect();
                            mix_interleaved_i16_to_stereo_s16le(&ints, src_channels, &mut acc);
                        }
                    }
                }
            }

            let _ = unsafe { capture_client.ReleaseBuffer(num_frames) };

            while acc.len() >= chunk_bytes {
                let tail = acc.split_off(chunk_bytes);
                let pcm_s16le = std::mem::replace(&mut acc, tail);
                let _ = chunk_tx.try_send(AudioChunk {
                    sample_rate,
                    channels: TARGET_CHANNELS,
                    pcm_s16le,
                    pts_ms: started.elapsed().as_millis() as u64,
                });
            }
        }

        if !had_packet {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    let _ = unsafe { audio_client.Stop() };
}

unsafe fn setup_wasapi() -> Result<(IAudioClient, IAudioCaptureClient, u32, usize, SampleKind)> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|err| anyhow!("创建 MMDeviceEnumerator 失败：{err}"))?;

    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .map_err(|err| anyhow!("获取默认音频播放设备失败：{err}"))?;

    let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|err| anyhow!("激活 IAudioClient 失败：{err}"))?;

    let mix_fmt = unsafe { audio_client.GetMixFormat() }
        .map_err(|err| anyhow!("获取设备混音格式失败：{err}"))?;
    let _guard = MixFormatGuard(mix_fmt);

    let (sample_rate, src_channels, sample_kind) = unsafe { detect_sample_kind(mix_fmt) }?;

    // 100ms 共享模式环形缓冲（单位 100ns）
    unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            1_000_000,
            0,
            mix_fmt,
            None,
        )
    }
    .map_err(|err| anyhow!("初始化 WASAPI Loopback 失败：{err}"))?;

    let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }
        .map_err(|err| anyhow!("获取 IAudioCaptureClient 失败：{err}"))?;

    unsafe { audio_client.Start() }.map_err(|err| anyhow!("启动 WASAPI 音频采集失败：{err}"))?;

    Ok((
        audio_client,
        capture_client,
        sample_rate,
        src_channels,
        sample_kind,
    ))
}
