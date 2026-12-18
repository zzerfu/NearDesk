//! Windows 系统音频采集：基于 WASAPI Loopback 捕获默认输出设备的系统混音。

use crate::audio::{
    mix_interleaved_f32_to_stereo_s16le, mix_interleaved_i16_to_stereo_s16le, AudioChunk,
    AudioFormatInfo,
};
use anyhow::{anyhow, Result};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{implement, IUnknown, Interface, Ref, HRESULT, PCWSTR};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCommunications, eConsole, eMultimedia, eRender, ActivateAudioInterfaceAsync,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IAgileObject,
    IAgileObject_Impl, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::VT_BLOB;

const TARGET_SAMPLE_RATE: u32 = 48_000;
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

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ProcessLoopbackHandler {
    tx: Mutex<Option<SyncSender<Result<IAudioClient>>>>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessLoopbackHandler_Impl {
    fn ActivateCompleted(
        &self,
        activateoperation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let result = (|| -> Result<IAudioClient> {
            let op = activateoperation
                .as_ref()
                .ok_or_else(|| anyhow!("ActivateAudioInterfaceAsync 未返回操作句柄"))?;
            let mut activate_hr = HRESULT(0);
            let mut activated: Option<IUnknown> = None;
            unsafe { op.GetActivateResult(&mut activate_hr, &mut activated) }
                .map_err(|err| anyhow!("GetActivateResult 失败：{err}"))?;
            activate_hr
                .ok()
                .map_err(|err| anyhow!("进程音频回环激活失败：{err}"))?;
            let unknown = activated.ok_or_else(|| anyhow!("进程音频回环未返回接口对象"))?;
            unknown
                .cast::<IAudioClient>()
                .map_err(|err| anyhow!("转换为 IAudioClient 失败：{err}"))
        })();
        if let Ok(mut slot) = self.tx.lock() {
            if let Some(tx) = slot.take() {
                let _ = tx.send(result);
            }
        }
        Ok(())
    }
}

impl IAgileObject_Impl for ProcessLoopbackHandler_Impl {}

/// Windows 10 (Build 20348+) / Windows 11 进程树排除回环采集。
///
/// 优势：
/// 1. 在端点主静音（`IAudioEndpointVolume::SetMute`）上游抓流，开启「被控时不发出本机声音」时
///    本机扬声器完全静音，主控端仍可听到完整清晰的系统声音；
/// 2. 自动排除 NearDesk 自身进程树音频，避免潜在回声环路。
unsafe fn setup_process_loopback() -> Result<(IAudioClient, IAudioCaptureClient, u32, usize, SampleKind)>
{
    let (tx, rx) = sync_channel::<Result<IAudioClient>>(1);
    let handler: IActivateAudioInterfaceCompletionHandler = ProcessLoopbackHandler {
        tx: Mutex::new(Some(tx)),
    }
    .into();

    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: std::process::id(),
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // SAFETY: `PROPVARIANT` 的 Drop 会对 `VT_BLOB` 调用 `CoTaskMemFree`，而此处 `pBlobData`
    // 指向栈上的 `params`，必须包在 `ManuallyDrop` 中并在 `ActivateAudioInterfaceAsync` 返回后
    // 才释放 `params`。
    let activation_params = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast(),
                    },
                },
            }),
        },
    });

    let _async_op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*activation_params),
            &handler,
        )
    }
    .map_err(|err| anyhow!("ActivateAudioInterfaceAsync 失败：{err}"))?;

    let audio_client = match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(res) => res?,
        Err(_) => return Err(anyhow!("等待 WASAPI 进程回环激活超时")),
    };

    let channels = u16::from(TARGET_CHANNELS);
    let block_align = channels * 4;
    let wave_fmt = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
        nChannels: channels,
        nSamplesPerSec: TARGET_SAMPLE_RATE,
        nAvgBytesPerSec: TARGET_SAMPLE_RATE * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: 32,
        cbSize: 0,
    };

    unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            1_000_000,
            0,
            &wave_fmt,
            None,
        )
    }
    .map_err(|err| anyhow!("初始化 WASAPI 进程回环失败：{err}"))?;

    let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }
        .map_err(|err| anyhow!("获取 IAudioCaptureClient 失败：{err}"))?;

    unsafe { audio_client.Start() }.map_err(|err| anyhow!("启动 WASAPI 进程回环采集失败：{err}"))?;

    Ok((
        audio_client,
        capture_client,
        TARGET_SAMPLE_RATE,
        usize::from(TARGET_CHANNELS),
        SampleKind::Float32,
    ))
}

unsafe fn setup_endpoint_loopback() -> Result<(IAudioClient, IAudioCaptureClient, u32, usize, SampleKind)>
{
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

unsafe fn setup_wasapi() -> Result<(IAudioClient, IAudioCaptureClient, u32, usize, SampleKind)> {
    match unsafe { setup_process_loopback() } {
        Ok(ready) => {
            tracing::info!("已启用 Windows WASAPI 进程回环音频采集（本机静音不影响远端声音）");
            Ok(ready)
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "WASAPI 进程回环不可用，回退到默认端点 Loopback 采集"
            );
            unsafe { setup_endpoint_loopback() }
        }
    }
}

/* ----------------------------------------------------- 本机扬声器静音守卫 */

struct SavedWinAudioMute {
    device_ids_utf16: Vec<Vec<u16>>,
}

static SAVED_HOST_MUTE: Mutex<Option<SavedWinAudioMute>> = Mutex::new(None);

fn read_device_id_utf16(device: &windows::Win32::Media::Audio::IMMDevice) -> Vec<u16> {
    let Ok(pwstr) = (unsafe { device.GetId() }) else {
        return Vec::new();
    };
    if pwstr.is_null() {
        return Vec::new();
    }
    let mut out = Vec::new();
    unsafe {
        let mut ptr = pwstr.0;
        while *ptr != 0 {
            out.push(*ptr);
            ptr = ptr.add(1);
        }
        out.push(0);
        CoTaskMemFree(Some(pwstr.0.cast()));
    }
    out
}

pub(crate) fn mute_host_output() -> Result<()> {
    let mut guard = SAVED_HOST_MUTE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_some() {
        return Ok(());
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let _com = ComGuard(hr.is_ok());

    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|err| anyhow!("创建 MMDeviceEnumerator 失败：{err}"))?;

    let mut muted_ids: Vec<Vec<u16>> = Vec::new();
    let mut last_err: Option<anyhow::Error> = None;
    for role in [eConsole, eMultimedia, eCommunications] {
        let device = match unsafe { enumerator.GetDefaultAudioEndpoint(eRender, role) } {
            Ok(dev) => dev,
            Err(err) => {
                last_err = Some(anyhow!("获取默认音频播放设备失败：{err}"));
                continue;
            }
        };
        let device_id_utf16 = read_device_id_utf16(&device);
        if !device_id_utf16.is_empty() && muted_ids.iter().any(|id| id == &device_id_utf16) {
            continue;
        }
        let endpoint_vol: IAudioEndpointVolume = match unsafe { device.Activate(CLSCTX_ALL, None) }
        {
            Ok(vol) => vol,
            Err(err) => {
                last_err = Some(anyhow!("激活 IAudioEndpointVolume 失败：{err}"));
                continue;
            }
        };
        let already_muted = match unsafe { endpoint_vol.GetMute() } {
            Ok(b) => b.as_bool(),
            Err(err) => {
                last_err = Some(anyhow!("读取本机静音状态失败：{err}"));
                continue;
            }
        };
        if already_muted {
            continue;
        }
        match unsafe { endpoint_vol.SetMute(true, std::ptr::null()) } {
            Ok(()) => {
                muted_ids.push(device_id_utf16);
            }
            Err(err) => {
                last_err = Some(anyhow!("静音本机扬声器失败：{err}"));
            }
        }
    }

    if !muted_ids.is_empty() {
        *guard = Some(SavedWinAudioMute {
            device_ids_utf16: muted_ids,
        });
        tracing::info!("已静音被控端本机扬声器");
        return Ok(());
    }

    if let Some(err) = last_err {
        return Err(err);
    }
    Ok(())
}

pub(crate) fn unmute_host_output() -> Result<()> {
    restore_host_output();

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let _com = ComGuard(hr.is_ok());

    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|err| anyhow!("创建 MMDeviceEnumerator 失败：{err}"))?;
    for role in [eConsole, eMultimedia, eCommunications] {
        if let Ok(device) = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, role) } {
            if let Ok(endpoint_vol) = unsafe { device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) } {
                let _ = unsafe { endpoint_vol.SetMute(false, std::ptr::null()) };
            }
        }
    }
    Ok(())
}

pub(crate) fn restore_host_output() {
    let saved = SAVED_HOST_MUTE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    let Some(saved) = saved else {
        return;
    };

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let _com = ComGuard(hr.is_ok());

    let Ok(enumerator): windows::core::Result<IMMDeviceEnumerator> =
        (unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) })
    else {
        return;
    };

    for device_id_utf16 in saved.device_ids_utf16 {
        let device = if !device_id_utf16.is_empty() {
            unsafe { enumerator.GetDevice(PCWSTR(device_id_utf16.as_ptr())) }
                .or_else(|_| unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) })
        } else {
            unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        };

        let Ok(device) = device else {
            continue;
        };
        let Ok(endpoint_vol): windows::core::Result<IAudioEndpointVolume> =
            (unsafe { device.Activate(CLSCTX_ALL, None) })
        else {
            continue;
        };
        if let Err(err) = unsafe { endpoint_vol.SetMute(false, std::ptr::null()) } {
            tracing::warn!(error = %err, "恢复被控端本机扬声器静音状态失败");
        } else {
            tracing::info!("已恢复被控端本机扬声器声音");
        }
    }
}
