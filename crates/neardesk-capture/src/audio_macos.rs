//! macOS 系统音频采集：基于 ScreenCaptureKit (`SCStream`) 独立音频流。

use crate::audio::{
    mix_interleaved_f32_to_stereo_s16le, mix_interleaved_i16_to_stereo_s16le,
    mix_planar_f32_to_stereo_s16le, AudioChunk, AudioFormatInfo,
};
use anyhow::{anyhow, Result};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_core_audio_types::{
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsSignedInteger,
    AudioBuffer, AudioBufferList,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMSampleBuffer, CMTime,
};
use objc2_foundation::{NSArray, NSError, NSObject};
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamOutput,
    SCStreamOutputType, SCWindow,
};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const START_TIMEOUT: Duration = Duration::from_secs(5);
const TARGET_SAMPLE_RATE: u32 = 48_000;
const TARGET_CHANNELS: u8 = 2;

fn error_message(error: &NSError) -> String {
    error.localizedDescription().to_string()
}

fn shareable_content() -> Result<Retained<SCShareableContent>> {
    let (tx, rx) = sync_channel::<std::result::Result<Retained<SCShareableContent>, String>>(1);
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let result = if !error.is_null() {
                Err(error_message(unsafe { &*error }))
            } else if content.is_null() {
                Err("ScreenCaptureKit 未返回可共享内容".into())
            } else {
                Ok(unsafe { Retained::retain(content) }.expect("shareable content is not null"))
            };
            let _ = tx.send(result);
        },
    );
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };

    match rx.recv_timeout(START_TIMEOUT) {
        Ok(Ok(content)) => Ok(content),
        Ok(Err(message)) => Err(anyhow!("获取 ScreenCaptureKit 共享内容失败：{message}")),
        Err(_) => Err(anyhow!("等待 ScreenCaptureKit 共享内容超时")),
    }
}

struct AudioOutputVars {
    tx: SyncSender<AudioChunk>,
    running: Arc<AtomicBool>,
    started: Instant,
    accumulator: Mutex<Vec<u8>>,
}

impl AudioOutputVars {
    unsafe fn handle_audio_sample_buffer(&self, sample_buffer: &CMSampleBuffer) {
        if !self.running.load(Ordering::Acquire) {
            return;
        }

        let Some(fmt_desc) = (unsafe { sample_buffer.format_description() }) else {
            return;
        };
        let asbd_ptr = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&fmt_desc) };
        if asbd_ptr.is_null() {
            return;
        }
        let asbd = unsafe { *asbd_ptr };
        let sample_rate = if asbd.mSampleRate > 0.0 {
            asbd.mSampleRate.round() as u32
        } else {
            TARGET_SAMPLE_RATE
        };
        let src_channels = (asbd.mChannelsPerFrame as usize).max(1);
        let flags = asbd.mFormatFlags;
        let is_float = (flags & kAudioFormatFlagIsFloat) != 0;
        let is_non_interleaved = (flags & kAudioFormatFlagIsNonInterleaved) != 0;
        let is_signed_int = (flags & kAudioFormatFlagIsSignedInteger) != 0;
        let bits = asbd.mBitsPerChannel;

        let mut needed_size = 0usize;
        let size_status = unsafe {
            sample_buffer.audio_buffer_list_with_retained_block_buffer(
                &mut needed_size,
                std::ptr::null_mut(),
                0,
                None,
                None,
                0,
                std::ptr::null_mut(),
            )
        };
        if size_status != 0 || needed_size < std::mem::size_of::<AudioBufferList>() {
            return;
        }

        let words = needed_size.div_ceil(std::mem::size_of::<u64>());
        let mut storage = vec![0u64; words];
        let abl_ptr = storage.as_mut_ptr().cast::<AudioBufferList>();
        let mut block_buf_ptr: *mut CMBlockBuffer = std::ptr::null_mut();

        // kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment = 1
        let status = unsafe {
            sample_buffer.audio_buffer_list_with_retained_block_buffer(
                std::ptr::null_mut(),
                abl_ptr,
                needed_size,
                None,
                None,
                1,
                &mut block_buf_ptr,
            )
        };
        let _retained_block = NonNull::new(block_buf_ptr).map(|p| unsafe { CFRetained::from_raw(p) });
        if status != 0 {
            return;
        }

        let num_buffers = unsafe { (*abl_ptr).mNumberBuffers as usize };
        if num_buffers == 0 {
            return;
        }
        let buffers = unsafe {
            std::slice::from_raw_parts(
                std::ptr::addr_of!((*abl_ptr).mBuffers).cast::<AudioBuffer>(),
                num_buffers,
            )
        };

        let mut converted = Vec::new();
        if is_float && bits == 32 {
            if is_non_interleaved {
                let mut owned_planes: Vec<Vec<f32>> = Vec::with_capacity(num_buffers.min(2));
                for buf in buffers.iter().take(2) {
                    if buf.mData.is_null() || buf.mDataByteSize < 4 {
                        continue;
                    }
                    let bytes = unsafe {
                        std::slice::from_raw_parts(
                            buf.mData.cast::<u8>(),
                            buf.mDataByteSize as usize,
                        )
                    };
                    let floats: Vec<f32> = bytes
                        .chunks_exact(4)
                        .map(|c| f32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
                        .collect();
                    owned_planes.push(floats);
                }
                let refs: Vec<&[f32]> = owned_planes.iter().map(Vec::as_slice).collect();
                mix_planar_f32_to_stereo_s16le(&refs, &mut converted);
            } else {
                let buf = &buffers[0];
                if buf.mData.is_null() || buf.mDataByteSize < 4 {
                    return;
                }
                let bytes = unsafe {
                    std::slice::from_raw_parts(buf.mData.cast::<u8>(), buf.mDataByteSize as usize)
                };
                let floats: Vec<f32> = bytes
                    .chunks_exact(4)
                    .map(|c| f32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
                    .collect();
                mix_interleaved_f32_to_stereo_s16le(&floats, src_channels, &mut converted);
            }
        } else if is_signed_int && bits == 16 && !is_non_interleaved {
            let buf = &buffers[0];
            if buf.mData.is_null() || buf.mDataByteSize < 2 {
                return;
            }
            let bytes = unsafe {
                std::slice::from_raw_parts(buf.mData.cast::<u8>(), buf.mDataByteSize as usize)
            };
            let ints: Vec<i16> = bytes
                .chunks_exact(2)
                .map(|c| i16::from_ne_bytes([c[0], c[1]]))
                .collect();
            mix_interleaved_i16_to_stereo_s16le(&ints, src_channels, &mut converted);
        } else {
            return;
        }

        if converted.is_empty() || !self.running.load(Ordering::Acquire) {
            return;
        }

        // 每 20ms（48kHz 下 960 帧 = 3840 字节）切成固定小包，兼顾低延迟与吞吐。
        let chunk_bytes = ((sample_rate as usize / 50).max(1)) * usize::from(TARGET_CHANNELS) * 2;
        let Ok(mut acc) = self.accumulator.lock() else {
            return;
        };
        acc.extend_from_slice(&converted);
        while acc.len() >= chunk_bytes {
            let tail = acc.split_off(chunk_bytes);
            let pcm_s16le = std::mem::replace(&mut *acc, tail);
            let _ = self.tx.try_send(AudioChunk {
                sample_rate,
                channels: TARGET_CHANNELS,
                pcm_s16le,
                pts_ms: self.started.elapsed().as_millis() as u64,
            });
        }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "NearDeskAudioStreamOutput"]
    #[ivars = AudioOutputVars]
    struct AudioStreamOutput;

    unsafe impl NSObjectProtocol for AudioStreamOutput {}

    unsafe impl SCStreamOutput for AudioStreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        #[allow(non_snake_case)]
        unsafe fn stream_didOutputSampleBuffer_ofType(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            of_type: SCStreamOutputType,
        ) {
            if of_type == SCStreamOutputType::Audio {
                unsafe { self.ivars().handle_audio_sample_buffer(sample_buffer) };
            }
        }
    }
);

impl AudioStreamOutput {
    fn new(tx: SyncSender<AudioChunk>, running: Arc<AtomicBool>, started: Instant) -> Retained<Self> {
        let this = Self::alloc().set_ivars(AudioOutputVars {
            tx,
            running,
            started,
            accumulator: Mutex::new(Vec::with_capacity(8192)),
        });
        unsafe { msg_send![super(this), init] }
    }
}

pub(crate) struct PlatformAudioSource {
    stream: Retained<SCStream>,
    _output: Retained<AudioStreamOutput>,
    _queue: Retained<DispatchQueue>,
    running: Arc<AtomicBool>,
    rx: Receiver<AudioChunk>,
    format: AudioFormatInfo,
}

unsafe impl Send for PlatformAudioSource {}

impl PlatformAudioSource {
    pub fn new() -> Result<Self> {
        let content = shareable_content()?;
        let display = unsafe {
            content
                .displays()
                .iter()
                .next()
                .ok_or_else(|| anyhow!("没有可用于音频采集的显示器"))?
        };
        let excluded: Retained<NSArray<SCWindow>> = NSArray::from_retained_slice(&[]);
        let (tx, rx) = sync_channel(16);
        let running = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let output = AudioStreamOutput::new(tx, running.clone(), started);
        let queue = DispatchQueue::new("NearDeskAudioStreamOutput", DispatchQueueAttr::SERIAL);

        let stream = unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &excluded,
            );
            let config = SCStreamConfiguration::new();
            config.setCapturesAudio(true);
            config.setExcludesCurrentProcessAudio(true);
            config.setSampleRate(TARGET_SAMPLE_RATE as isize);
            config.setChannelCount(isize::from(TARGET_CHANNELS));
            // 仅注册音频输出，把视频最小参数压到最低以减小系统开销。
            config.setWidth(2);
            config.setHeight(2);
            config.setMinimumFrameInterval(CMTime::new(1, 1));

            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                None,
            );
            let protocol: &ProtocolObject<dyn SCStreamOutput> = ProtocolObject::from_ref(&*output);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    protocol,
                    SCStreamOutputType::Audio,
                    Some(&queue),
                )
                .map_err(|err| anyhow!("注册 ScreenCaptureKit 音频输出失败：{}", error_message(&err)))?;
            stream
        };

        running.store(true, Ordering::Release);
        let (start_tx, start_rx) = sync_channel::<std::result::Result<(), String>>(1);
        let start_handler = RcBlock::new(move |error: *mut NSError| {
            let res = if error.is_null() {
                Ok(())
            } else {
                Err(error_message(unsafe { &*error }))
            };
            let _ = start_tx.send(res);
        });
        unsafe { stream.startCaptureWithCompletionHandler(Some(&start_handler)) };

        match start_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(msg)) => {
                running.store(false, Ordering::Release);
                return Err(anyhow!("启动系统音频采集失败：{msg}"));
            }
            Err(_) => {
                running.store(false, Ordering::Release);
                return Err(anyhow!("启动系统音频采集超时"));
            }
        }

        Ok(Self {
            stream,
            _output: output,
            _queue: queue.into(),
            running,
            rx,
            format: AudioFormatInfo {
                sample_rate: TARGET_SAMPLE_RATE,
                channels: TARGET_CHANNELS,
            },
        })
    }

    pub fn format(&self) -> AudioFormatInfo {
        self.format
    }

    pub fn next_chunk(&mut self, timeout: Duration) -> Result<Option<AudioChunk>> {
        match self.rx.recv_timeout(timeout) {
            Ok(chunk) => Ok(Some(chunk)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(anyhow!("系统音频采集流已中断")),
        }
    }
}

impl Drop for PlatformAudioSource {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        let (tx, rx) = sync_channel(1);
        let handler = RcBlock::new(move |_: *mut NSError| {
            let _ = tx.send(());
        });
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&handler)) };
        let _ = rx.recv_timeout(Duration::from_secs(2));
    }
}

/* ----------------------------------------------------- 本机扬声器静音守卫 */

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioObjectPropertyAddress {
    m_selector: u32,
    m_scope: u32,
    m_element: u32,
}

const K_AUDIO_OBJECT_SYSTEM_OBJECT: u32 = 1;
const K_AUDIO_HARDWARE_PROPERTY_DEVICES: u32 = u32::from_be_bytes(*b"dev#");
const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE: u32 = u32::from_be_bytes(*b"dOut");
const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_SYSTEM_OUTPUT_DEVICE: u32 = u32::from_be_bytes(*b"sOut");
const K_AUDIO_DEVICE_PROPERTY_STREAMS: u32 = u32::from_be_bytes(*b"stm#");
const K_AUDIO_DEVICE_PROPERTY_TRANSPORT_TYPE: u32 = u32::from_be_bytes(*b"tran");
const K_AUDIO_DEVICE_PROPERTY_MUTE: u32 = u32::from_be_bytes(*b"mute");
const K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR: u32 = u32::from_be_bytes(*b"volm");
const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT: u32 = u32::from_be_bytes(*b"outp");
const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;
const K_AUDIO_DEVICE_TRANSPORT_TYPE_BUILT_IN: u32 = u32::from_be_bytes(*b"bltn");
const K_AUDIO_DEVICE_TRANSPORT_TYPE_VIRTUAL: u32 = u32::from_be_bytes(*b"virt");

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectHasProperty(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
    ) -> u8;
    fn AudioObjectIsPropertySettable(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        out_is_settable: *mut u8,
    ) -> i32;
    fn AudioObjectGetPropertyDataSize(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const std::ffi::c_void,
        out_data_size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const std::ffi::c_void,
        io_data_size: *mut u32,
        out_data: *mut std::ffi::c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const std::ffi::c_void,
        data_size: u32,
        data: *const std::ffi::c_void,
    ) -> i32;
}

enum DeviceMuteRestore {
    Mute { device_id: u32, elements: Vec<(u32, u32)> },
    Volume { device_id: u32, elements: Vec<(u32, f32)> },
}

enum SavedMacAudioRestore {
    Direct(DeviceMuteRestore),
    /// 默认输出设备（如 HDMI / DisplayPort 外接显示器）不支持硬件静音或音量控制时，
    /// 临时将系统默认输出切换至已静音的其他输出设备（优先内建扬声器），恢复时切回原设备并还原状态。
    SwitchedDevice {
        original_default: u32,
        original_system_default: Option<u32>,
        target_device: u32,
        target_restore: Option<DeviceMuteRestore>,
    },
    AppleScript,
}

enum MuteAttempt<T> {
    Muted(Vec<T>),
    AlreadyMuted,
    Unavailable,
}

static SAVED_HOST_MUTE: Mutex<Option<SavedMacAudioRestore>> = Mutex::new(None);

fn get_system_device(selector: u32) -> Result<u32> {
    let addr = AudioObjectPropertyAddress {
        m_selector: selector,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut device_id: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut device_id as *mut u32).cast(),
        )
    };
    if status != 0 || device_id == 0 {
        return Err(anyhow!("获取 macOS 系统音频设备失败（status={status}）"));
    }
    Ok(device_id)
}

fn set_system_device(selector: u32, device_id: u32) -> Result<()> {
    let addr = AudioObjectPropertyAddress {
        m_selector: selector,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let status = unsafe {
        AudioObjectSetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            std::ptr::null(),
            std::mem::size_of::<u32>() as u32,
            (&device_id as *const u32).cast(),
        )
    };
    if status != 0 {
        return Err(anyhow!("切换 macOS 系统音频设备失败（status={status}）"));
    }
    Ok(())
}

fn default_output_device() -> Result<u32> {
    get_system_device(K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE)
}

fn list_audio_devices() -> Vec<u32> {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_HARDWARE_PROPERTY_DEVICES,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut size: u32 = 0;
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
        )
    };
    if status != 0 || size < std::mem::size_of::<u32>() as u32 {
        return Vec::new();
    }
    let count = (size as usize) / std::mem::size_of::<u32>();
    let mut devices = vec![0u32; count];
    let get_status = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            devices.as_mut_ptr().cast(),
        )
    };
    if get_status != 0 {
        return Vec::new();
    }
    devices.truncate((size as usize) / std::mem::size_of::<u32>());
    devices
}

fn device_has_output_streams(device_id: u32) -> bool {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_DEVICE_PROPERTY_STREAMS,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut size: u32 = 0;
    let status = unsafe {
        AudioObjectGetPropertyDataSize(device_id, &addr, 0, std::ptr::null(), &mut size)
    };
    status == 0 && size >= std::mem::size_of::<u32>() as u32
}

fn device_transport_type(device_id: u32) -> u32 {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_DEVICE_PROPERTY_TRANSPORT_TYPE,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut transport: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut transport as *mut u32).cast(),
        )
    };
    if status == 0 {
        transport
    } else {
        0
    }
}

fn is_property_settable(device_id: u32, addr: &AudioObjectPropertyAddress) -> bool {
    if unsafe { AudioObjectHasProperty(device_id, addr) } == 0 {
        return false;
    }
    let mut settable: u8 = 0;
    let status = unsafe { AudioObjectIsPropertySettable(device_id, addr, &mut settable) };
    status == 0 && settable != 0
}

fn device_supports_mute_or_volume(device_id: u32) -> bool {
    for selector in [
        K_AUDIO_DEVICE_PROPERTY_MUTE,
        K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR,
    ] {
        for element in [K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN, 1u32, 2u32] {
            let addr = AudioObjectPropertyAddress {
                m_selector: selector,
                m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
                m_element: element,
            };
            if is_property_settable(device_id, &addr) {
                return true;
            }
        }
    }
    false
}

fn try_mute_via_property(device_id: u32, elements: &[u32]) -> MuteAttempt<(u32, u32)> {
    let mut settable_elements = Vec::new();
    for &element in elements {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_MUTE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
            m_element: element,
        };
        if is_property_settable(device_id, &addr) {
            settable_elements.push((element, addr));
        }
    }
    if settable_elements.is_empty() {
        return MuteAttempt::Unavailable;
    }

    let mut changed = Vec::new();
    let mut already_muted_count = 0usize;
    for (element, addr) in &settable_elements {
        let mut prev: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let get_status = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                addr,
                0,
                std::ptr::null(),
                &mut size,
                (&mut prev as *mut u32).cast(),
            )
        };
        if get_status != 0 {
            continue;
        }
        if prev != 0 {
            already_muted_count += 1;
            continue;
        }
        let muted: u32 = 1;
        let set_status = unsafe {
            AudioObjectSetPropertyData(
                device_id,
                addr,
                0,
                std::ptr::null(),
                std::mem::size_of::<u32>() as u32,
                (&muted as *const u32).cast(),
            )
        };
        if set_status == 0 {
            changed.push((*element, prev));
        }
    }
    if !changed.is_empty() {
        MuteAttempt::Muted(changed)
    } else if already_muted_count == settable_elements.len() {
        MuteAttempt::AlreadyMuted
    } else {
        MuteAttempt::Unavailable
    }
}

fn try_mute_via_volume(device_id: u32, elements: &[u32]) -> MuteAttempt<(u32, f32)> {
    let mut settable_elements = Vec::new();
    for &element in elements {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
            m_element: element,
        };
        if is_property_settable(device_id, &addr) {
            settable_elements.push((element, addr));
        }
    }
    if settable_elements.is_empty() {
        return MuteAttempt::Unavailable;
    }

    let mut changed = Vec::new();
    let mut already_zero_count = 0usize;
    for (element, addr) in &settable_elements {
        let mut prev: f32 = 0.0;
        let mut size = std::mem::size_of::<f32>() as u32;
        let get_status = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                addr,
                0,
                std::ptr::null(),
                &mut size,
                (&mut prev as *mut f32).cast(),
            )
        };
        if get_status != 0 {
            continue;
        }
        if prev <= 0.0 {
            already_zero_count += 1;
            continue;
        }
        let zero: f32 = 0.0;
        let set_status = unsafe {
            AudioObjectSetPropertyData(
                device_id,
                addr,
                0,
                std::ptr::null(),
                std::mem::size_of::<f32>() as u32,
                (&zero as *const f32).cast(),
            )
        };
        if set_status == 0 {
            changed.push((*element, prev));
        }
    }
    if !changed.is_empty() {
        MuteAttempt::Muted(changed)
    } else if already_zero_count == settable_elements.len() {
        MuteAttempt::AlreadyMuted
    } else {
        MuteAttempt::Unavailable
    }
}

enum DirectMuteOutcome {
    Muted(DeviceMuteRestore),
    AlreadyMuted,
    Unavailable,
}

fn try_mute_device_directly(device_id: u32) -> DirectMuteOutcome {
    // 优先使用 CoreAudio 输出设备静音属性（ScreenCaptureKit 仍在混音上游采集完整系统音频）。
    for elements in [
        &[K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN][..],
        &[1u32, 2u32][..],
    ] {
        match try_mute_via_property(device_id, elements) {
            MuteAttempt::Muted(changed) => {
                return DirectMuteOutcome::Muted(DeviceMuteRestore::Mute {
                    device_id,
                    elements: changed,
                });
            }
            MuteAttempt::AlreadyMuted => return DirectMuteOutcome::AlreadyMuted,
            MuteAttempt::Unavailable => {}
        }
    }

    // 某些声卡不支持 Mute 属性但支持音量标量，回退为暂将输出音量归零并记住原音量。
    for elements in [
        &[K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN][..],
        &[1u32, 2u32][..],
    ] {
        match try_mute_via_volume(device_id, elements) {
            MuteAttempt::Muted(changed) => {
                return DirectMuteOutcome::Muted(DeviceMuteRestore::Volume {
                    device_id,
                    elements: changed,
                });
            }
            MuteAttempt::AlreadyMuted => return DirectMuteOutcome::AlreadyMuted,
            MuteAttempt::Unavailable => {}
        }
    }

    DirectMuteOutcome::Unavailable
}

fn restore_device_mute(restore: DeviceMuteRestore) {
    match restore {
        DeviceMuteRestore::Mute {
            device_id,
            elements,
        } => {
            for (element, prev) in elements {
                let addr = AudioObjectPropertyAddress {
                    m_selector: K_AUDIO_DEVICE_PROPERTY_MUTE,
                    m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
                    m_element: element,
                };
                unsafe {
                    let _ = AudioObjectSetPropertyData(
                        device_id,
                        &addr,
                        0,
                        std::ptr::null(),
                        std::mem::size_of::<u32>() as u32,
                        (&prev as *const u32).cast(),
                    );
                }
            }
        }
        DeviceMuteRestore::Volume {
            device_id,
            elements,
        } => {
            for (element, prev) in elements {
                let addr = AudioObjectPropertyAddress {
                    m_selector: K_AUDIO_DEVICE_PROPERTY_VOLUME_SCALAR,
                    m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
                    m_element: element,
                };
                unsafe {
                    let _ = AudioObjectSetPropertyData(
                        device_id,
                        &addr,
                        0,
                        std::ptr::null(),
                        std::mem::size_of::<f32>() as u32,
                        (&prev as *const f32).cast(),
                    );
                }
            }
        }
    }
}

fn try_mute_via_fallback_output_device(original_default: u32) -> Result<SavedMacAudioRestore> {
    let mut candidates: Vec<(u8, u32)> = list_audio_devices()
        .into_iter()
        .filter(|&id| {
            id != original_default
                && device_has_output_streams(id)
                && device_supports_mute_or_volume(id)
        })
        .map(|id| {
            let priority = match device_transport_type(id) {
                // 优先选择内建扬声器（硬件时钟稳定，不会导致浏览器/播放器卡顿），其次虚拟设备，再其次其他设备。
                K_AUDIO_DEVICE_TRANSPORT_TYPE_BUILT_IN => 0,
                K_AUDIO_DEVICE_TRANSPORT_TYPE_VIRTUAL => 1,
                _ => 2,
            };
            (priority, id)
        })
        .collect();
    candidates.sort_by_key(|&(priority, id)| (priority, id));

    let original_system_default =
        get_system_device(K_AUDIO_HARDWARE_PROPERTY_DEFAULT_SYSTEM_OUTPUT_DEVICE)
            .ok()
            .filter(|&id| id == original_default);

    for (_, target_device) in candidates {
        let target_restore = match try_mute_device_directly(target_device) {
            DirectMuteOutcome::Muted(r) => Some(r),
            DirectMuteOutcome::AlreadyMuted => None,
            DirectMuteOutcome::Unavailable => continue,
        };

        if set_system_device(K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE, target_device).is_err()
        {
            if let Some(r) = target_restore {
                restore_device_mute(r);
            }
            continue;
        }

        if original_system_default.is_some() {
            let _ = set_system_device(
                K_AUDIO_HARDWARE_PROPERTY_DEFAULT_SYSTEM_OUTPUT_DEVICE,
                target_device,
            );
        }

        if default_output_device().ok() == Some(target_device) {
            return Ok(SavedMacAudioRestore::SwitchedDevice {
                original_default,
                original_system_default,
                target_device,
                target_restore,
            });
        }

        // 切换未生效时立即回滚目标设备状态，避免留下副作用。
        let _ = set_system_device(
            K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
            original_default,
        );
        if let Some(sys_dev) = original_system_default {
            let _ = set_system_device(
                K_AUDIO_HARDWARE_PROPERTY_DEFAULT_SYSTEM_OUTPUT_DEVICE,
                sys_dev,
            );
        }
        if let Some(r) = target_restore {
            restore_device_mute(r);
        }
    }

    Err(anyhow!(
        "当前默认输出设备不支持硬件静音，且未找到可用的备用静音输出设备"
    ))
}

fn try_mute_via_osascript() -> Result<bool> {
    let check = std::process::Command::new("osascript")
        .args(["-e", "output muted of (get volume settings)"])
        .output()?;
    if check.status.success() {
        let stdout = String::from_utf8_lossy(&check.stdout).trim().to_string();
        if stdout.eq_ignore_ascii_case("true") {
            return Ok(false);
        }
        if stdout.eq_ignore_ascii_case("missing value") {
            return Err(anyhow!("当前输出设备不支持系统音量静音"));
        }
    }
    let status = std::process::Command::new("osascript")
        .args(["-e", "set volume with output muted"])
        .status()?;
    if !status.success() {
        return Err(anyhow!("osascript 静音失败（status={status}）"));
    }
    // 二次校验是否真正静音，避免在 HDMI / DisplayPort 显示器上 osascript 静默返回成功但无效果。
    let verify = std::process::Command::new("osascript")
        .args(["-e", "output muted of (get volume settings)"])
        .output()?;
    if verify.status.success()
        && String::from_utf8_lossy(&verify.stdout)
            .trim()
            .eq_ignore_ascii_case("true")
    {
        Ok(true)
    } else {
        Err(anyhow!("当前输出设备不支持 osascript 静音"))
    }
}

fn try_unmute_device_elements(device_id: u32, elements: &[u32]) -> bool {
    let mut unmuted_any = false;
    for &element in elements {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_MUTE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
            m_element: element,
        };
        if !is_property_settable(device_id, &addr) {
            continue;
        }
        let unmuted: u32 = 0;
        let status = unsafe {
            AudioObjectSetPropertyData(
                device_id,
                &addr,
                0,
                std::ptr::null(),
                std::mem::size_of::<u32>() as u32,
                (&unmuted as *const u32).cast(),
            )
        };
        if status == 0 {
            unmuted_any = true;
        }
    }
    unmuted_any
}

pub(crate) fn mute_host_output() -> Result<()> {
    let mut guard = SAVED_HOST_MUTE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_some() {
        return Ok(());
    }

    let orig_device = default_output_device().ok();
    if let Some(device_id) = orig_device {
        match try_mute_device_directly(device_id) {
            DirectMuteOutcome::Muted(restore) => {
                *guard = Some(SavedMacAudioRestore::Direct(restore));
                return Ok(());
            }
            DirectMuteOutcome::AlreadyMuted => return Ok(()),
            DirectMuteOutcome::Unavailable => {}
        }
    }

    // 若默认设备不支持直接 CoreAudio 静音，先尝试经二次校验的 osascript（覆盖部分蓝牙/虚拟声卡）。
    if let Ok(changed) = try_mute_via_osascript() {
        if changed {
            *guard = Some(SavedMacAudioRestore::AppleScript);
        }
        return Ok(());
    }

    // HDMI / DisplayPort 外接显示器等无硬件音量/静音控制的设备：
    // 先将备用输出设备静音，再临时切换系统默认输出至该静音设备（断开或取消静音时自动切回）。
    if let Some(device_id) = orig_device {
        let switched = try_mute_via_fallback_output_device(device_id)?;
        *guard = Some(switched);
        return Ok(());
    }

    Err(anyhow!("无法静音 macOS 本机音频输出"))
}

pub(crate) fn unmute_host_output() -> Result<()> {
    restore_host_output();
    if let Ok(device_id) = default_output_device() {
        let _ = try_unmute_device_elements(device_id, &[K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN, 1, 2]);
    }
    let _ = std::process::Command::new("osascript")
        .args(["-e", "set volume without output muted"])
        .status();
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

    match saved {
        SavedMacAudioRestore::Direct(restore) => {
            restore_device_mute(restore);
        }
        SavedMacAudioRestore::SwitchedDevice {
            original_default,
            original_system_default,
            target_device,
            target_restore,
        } => {
            // 必须先将默认输出切回原设备，再恢复临时设备的静音状态，避免恢复瞬间从内建扬声器漏音。
            if default_output_device().ok() == Some(target_device) {
                let _ = set_system_device(
                    K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
                    original_default,
                );
            }
            if let Some(sys_dev) = original_system_default {
                if get_system_device(K_AUDIO_HARDWARE_PROPERTY_DEFAULT_SYSTEM_OUTPUT_DEVICE).ok()
                    == Some(target_device)
                {
                    let _ = set_system_device(
                        K_AUDIO_HARDWARE_PROPERTY_DEFAULT_SYSTEM_OUTPUT_DEVICE,
                        sys_dev,
                    );
                }
            }
            if let Some(restore) = target_restore {
                restore_device_mute(restore);
            }
        }
        SavedMacAudioRestore::AppleScript => {
            let _ = std::process::Command::new("osascript")
                .args(["-e", "set volume without output muted"])
                .status();
        }
    }
}

#[cfg(test)]
mod macos_mute_tests {
    use super::*;

    #[test]
    #[ignore = "modifies live macOS audio output briefly"]
    fn live_mute_and_restore_roundtrip() {
        let before = default_output_device().expect("default output device");
        mute_host_output().expect("mute_host_output should succeed");
        let during = default_output_device().expect("default output device during mute");
        // 无论原设备是否支持硬件静音，此时生效中的默认输出设备必须已被静音或归零。
        let mut is_muted = false;
        for element in [K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN, 1, 2] {
            let addr = AudioObjectPropertyAddress {
                m_selector: K_AUDIO_DEVICE_PROPERTY_MUTE,
                m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
                m_element: element,
            };
            if is_property_settable(during, &addr) {
                let mut val: u32 = 0;
                let mut sz = std::mem::size_of::<u32>() as u32;
                let st = unsafe {
                    AudioObjectGetPropertyData(
                        during,
                        &addr,
                        0,
                        std::ptr::null(),
                        &mut sz,
                        (&mut val as *mut u32).cast(),
                    )
                };
                if st == 0 && val != 0 {
                    is_muted = true;
                }
            }
        }
        println!("before={before}, during={during}, during_muted={is_muted}");
        assert!(is_muted, "静音后当前生效输出设备应处于静音状态");

        restore_host_output();
        let after = default_output_device().expect("default output device after restore");
        println!("after={after}");
        assert_eq!(after, before, "恢复后应切回原始默认输出设备");
    }
}
