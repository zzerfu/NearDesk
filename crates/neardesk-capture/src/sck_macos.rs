//! macOS 原生 ScreenCaptureKit 视频采集（强制 sRGB 色彩空间输出 + 硬件缩放到目标分辨率）。

use crate::{scaled_capture_size, DisplayInfo};
use anyhow::{anyhow, Result};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{kCGColorSpaceSRGB, CGDirectDisplayID};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth,
};
use objc2_foundation::{NSArray, NSError, NSObject};
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamOutput,
    SCStreamOutputType, SCWindow,
};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const START_TIMEOUT: Duration = Duration::from_secs(5);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    #[link_name = "CVPixelBufferLockBaseAddress"]
    fn cv_pixel_buffer_lock(pixel_buffer: *mut c_void, lock_flags: u64) -> i32;
    #[link_name = "CVPixelBufferUnlockBaseAddress"]
    fn cv_pixel_buffer_unlock(pixel_buffer: *mut c_void, unlock_flags: u64) -> i32;
    #[link_name = "CVPixelBufferGetPixelFormatType"]
    fn cv_pixel_buffer_format(pixel_buffer: *mut c_void) -> u32;
    #[link_name = "CVPixelBufferGetWidth"]
    fn cv_pixel_buffer_width(pixel_buffer: *mut c_void) -> usize;
    #[link_name = "CVPixelBufferGetHeight"]
    fn cv_pixel_buffer_height(pixel_buffer: *mut c_void) -> usize;
    #[link_name = "CVPixelBufferGetBytesPerRow"]
    fn cv_pixel_buffer_bytes_per_row(pixel_buffer: *mut c_void) -> usize;
    #[link_name = "CVPixelBufferGetDataSize"]
    fn cv_pixel_buffer_data_size(pixel_buffer: *mut c_void) -> usize;
    #[link_name = "CVPixelBufferGetBaseAddress"]
    fn cv_pixel_buffer_base_address(pixel_buffer: *mut c_void) -> *mut c_void;
}

/// 跨线程只读共享的 CoreVideo `CVPixelBuffer`（IOSurface 零拷贝句柄）。
///
/// 在 ScreenCaptureKit 串行回调里仅做 O(1) 引用交接，不锁像素也不拷内存；
/// 下游 VideoToolbox 直接在 GPU/IOSurface 侧硬件转换并编码，仅在软件 JPEG/FFmpeg 兜底时按需读回 CPU。
pub struct MacPixelBuffer {
    ptr: NonNull<c_void>,
}

// SAFETY: CoreVideo `CVPixelBuffer` 基于 CoreFoundation 引用计数管理生命周期，
// 作为只读帧缓冲跨线程传递与并发读取像素/传递给 VTPixelTransferSession 均线程安全。
unsafe impl Send for MacPixelBuffer {}
unsafe impl Sync for MacPixelBuffer {}

impl MacPixelBuffer {
    /// 接管一个已持有引用计数的 `CVPixelBufferRef`（不再额外 `CFRetain`）。
    ///
    /// # Safety
    /// 调用方必须保证 `raw` 是合法且已保留至少 1 次引用的 `CVPixelBufferRef`，且调用后不再手动释放。
    pub unsafe fn from_owned_raw(raw: *mut c_void) -> Option<Self> {
        NonNull::new(raw).map(|ptr| Self { ptr })
    }

    /// 增加一次引用计数并包装为 `MacPixelBuffer`。
    ///
    /// # Safety
    /// 调用方必须保证 `raw` 是合法的 `CVPixelBufferRef`。
    pub unsafe fn retain_raw(raw: *mut c_void) -> Option<Self> {
        let ptr = NonNull::new(raw)?;
        unsafe { CFRetain(ptr.as_ptr().cast()) };
        Some(Self { ptr })
    }

    /// 返回底层 `CVPixelBufferRef` 裸指针（生命周期与 `self` 绑定）。
    pub fn as_ptr(&self) -> *mut c_void {
        self.ptr.as_ptr()
    }

    /// 按需锁住 IOSurface 并将紧密排列的 `32BGRA` 像素拷贝到 `dst`（仅软件 JPEG/FFmpeg 兜底路径使用）。
    pub fn copy_bgra_into(&self, dst: &mut Vec<u8>) -> Result<(u32, u32)> {
        const READ_ONLY_FLAG: u64 = 1;
        let raw = self.ptr.as_ptr();
        let lock_res = unsafe { cv_pixel_buffer_lock(raw, READ_ONLY_FLAG) };
        if lock_res != 0 {
            anyhow::bail!("锁定 CVPixelBuffer 失败（CVReturn={lock_res}）");
        }

        let copy_res = (|| -> Result<(u32, u32)> {
            let format = unsafe { cv_pixel_buffer_format(raw) };
            let width = unsafe { cv_pixel_buffer_width(raw) };
            let height = unsafe { cv_pixel_buffer_height(raw) };
            let bytes_per_row = unsafe { cv_pixel_buffer_bytes_per_row(raw) };
            let data_size = unsafe { cv_pixel_buffer_data_size(raw) };
            let base_address = unsafe { cv_pixel_buffer_base_address(raw) };
            let row_bytes = width.saturating_mul(4);

            if format != kCVPixelFormatType_32BGRA
                || base_address.is_null()
                || width == 0
                || height == 0
                || bytes_per_row < row_bytes
                || data_size < bytes_per_row.saturating_mul(height)
            {
                anyhow::bail!("CVPixelBuffer 布局不支持 CPU BGRA 读回（format={format:#x}，{width}x{height}）");
            }

            let total = row_bytes.saturating_mul(height);
            dst.resize(total, 0);
            let src_all = unsafe { slice::from_raw_parts(base_address.cast::<u8>(), data_size) };
            if bytes_per_row == row_bytes {
                dst.copy_from_slice(&src_all[..total]);
            } else {
                for y in 0..height {
                    let s_off = y * bytes_per_row;
                    let d_off = y * row_bytes;
                    dst[d_off..d_off + row_bytes]
                        .copy_from_slice(&src_all[s_off..s_off + row_bytes]);
                }
            }
            Ok((width as u32, height as u32))
        })();

        unsafe {
            let _ = cv_pixel_buffer_unlock(raw, READ_ONLY_FLAG);
        }
        copy_res
    }
}

impl Clone for MacPixelBuffer {
    fn clone(&self) -> Self {
        unsafe { CFRetain(self.ptr.as_ptr().cast()) };
        Self { ptr: self.ptr }
    }
}

impl Drop for MacPixelBuffer {
    fn drop(&mut self) {
        unsafe { CFRelease(self.ptr.as_ptr().cast()) };
    }
}

impl std::fmt::Debug for MacPixelBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacPixelBuffer")
            .field("ptr", &self.ptr)
            .finish()
    }
}

fn error_message(error: &NSError) -> String {
    error.localizedDescription().to_string()
}

pub struct SckFrame {
    pub width: u32,
    pub height: u32,
    pub pixel_buffer: MacPixelBuffer,
}

pub enum SckWaitResult {
    Frame { frame: SckFrame, seq: u64 },
    Timeout,
    Closed,
}

struct FrameMailbox {
    latest: Option<SckFrame>,
    seq: u64,
    closed: bool,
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

struct StreamOutputVars {
    mailbox: Arc<(Mutex<FrameMailbox>, Condvar)>,
    running: Arc<AtomicBool>,
}

impl StreamOutputVars {
    unsafe fn capture(&self, sample_buffer: &CMSampleBuffer) {
        if !self.running.load(Ordering::Acquire) {
            return;
        }

        let Some(pixel_buffer) = (unsafe { CMSampleBuffer::image_buffer(sample_buffer) }) else {
            return;
        };

        // 零拷贝 O(1) 校验元信息并直接将 `CVPixelBuffer` 引用交接进 mailbox，
        // 绝不在 ScreenCaptureKit 串行回调线程上 LockBaseAddress 或拷贝十几 MB 像素。
        let format_type = CVPixelBufferGetPixelFormatType(&pixel_buffer);
        let width = CVPixelBufferGetWidth(&pixel_buffer);
        let height = CVPixelBufferGetHeight(&pixel_buffer);
        if format_type != kCVPixelFormatType_32BGRA || width == 0 || height == 0 {
            return;
        }

        let raw_ptr = CFRetained::into_raw(pixel_buffer).as_ptr().cast::<c_void>();
        let Some(mac_buf) = (unsafe { MacPixelBuffer::from_owned_raw(raw_ptr) }) else {
            return;
        };

        if !self.running.load(Ordering::Acquire) {
            return;
        }

        let stale = {
            let (lock, cvar) = &*self.mailbox;
            if let Ok(mut guard) = lock.lock() {
                let prev = guard.latest.replace(SckFrame {
                    width: width as u32,
                    height: height as u32,
                    pixel_buffer: mac_buf,
                });
                guard.seq = guard.seq.wrapping_add(1);
                cvar.notify_one();
                prev
            } else {
                None
            }
        };
        // 在锁外释放旧帧引用，避免持锁期间触发 IOSurface 回收。
        drop(stale);
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "NearDeskSckVideoOutput"]
    #[ivars = StreamOutputVars]
    struct VideoStreamOutput;

    unsafe impl NSObjectProtocol for VideoStreamOutput {}

    unsafe impl SCStreamOutput for VideoStreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        #[allow(non_snake_case)]
        unsafe fn stream_didOutputSampleBuffer_ofType(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            of_type: SCStreamOutputType,
        ) {
            if of_type == SCStreamOutputType::Screen {
                unsafe { self.ivars().capture(sample_buffer) };
            }
        }
    }
);

impl VideoStreamOutput {
    fn new(
        mailbox: Arc<(Mutex<FrameMailbox>, Condvar)>,
        running: Arc<AtomicBool>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(StreamOutputVars { mailbox, running });
        unsafe { msg_send![super(this), init] }
    }
}

pub struct SckVideoRecorder {
    stream: Retained<SCStream>,
    _output: Retained<VideoStreamOutput>,
    _queue: Retained<DispatchQueue>,
    mailbox: Arc<(Mutex<FrameMailbox>, Condvar)>,
    running: Arc<AtomicBool>,
}

impl SckVideoRecorder {
    pub fn start(info: &DisplayInfo, fps: u32, max_width: u32) -> Result<Self> {
        let content = shareable_content()?;
        let target_id: CGDirectDisplayID = info.id;
        let display = unsafe {
            content
                .displays()
                .iter()
                .find(|d| d.displayID() == target_id)
                .ok_or_else(|| anyhow!("ScreenCaptureKit 未找到目标显示器（id={target_id}）"))?
        };
        let excluded = NSArray::<SCWindow>::new();

        let (out_w, out_h) = scaled_capture_size(info.width, info.height, max_width);
        let source_rect = CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(
                f64::from(info.logical_width()),
                f64::from(info.logical_height()),
            ),
        );

        let mailbox = Arc::new((
            Mutex::new(FrameMailbox {
                latest: None,
                seq: 0,
                closed: false,
            }),
            Condvar::new(),
        ));
        let running = Arc::new(AtomicBool::new(false));
        let output = VideoStreamOutput::new(mailbox.clone(), running.clone());
        let queue = DispatchQueue::new("NearDeskSckVideo", DispatchQueueAttr::SERIAL);

        let stream = unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &excluded,
            );
            let cfg = SCStreamConfiguration::new();
            cfg.setWidth(out_w as usize);
            cfg.setHeight(out_h as usize);
            cfg.setPixelFormat(kCVPixelFormatType_32BGRA);
            // 显式要求 ScreenCaptureKit 输出标准 sRGB，避免广色域 / XDR / 外接 HDR 屏出现色偏与发淡。
            cfg.setColorSpaceName(kCGColorSpaceSRGB);
            cfg.setSourceRect(source_rect);
            cfg.setScalesToFit(false);
            cfg.setShowsCursor(true);
            // 留足 IOSurface 队列深度（邮箱 1 + 上一帧缓存 1 + 硬件转换在途 1 + SCK 预留 3），避免顶住出帧。
            cfg.setQueueDepth(6);
            cfg.setMinimumFrameInterval(CMTime::new(1, fps.clamp(1, 60) as i32));

            let stream =
                SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &cfg, None);
            let protocol: &ProtocolObject<dyn SCStreamOutput> = ProtocolObject::from_ref(&*output);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    protocol,
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|err| anyhow!("注册 ScreenCaptureKit 屏幕回调失败：{}", error_message(&err)))?;
            stream
        };

        running.store(true, Ordering::Release);
        let (tx, rx) = sync_channel::<std::result::Result<(), String>>(1);
        let handler = RcBlock::new(move |error: *mut NSError| {
            let res = if error.is_null() {
                Ok(())
            } else {
                Err(error_message(unsafe { &*error }))
            };
            let _ = tx.send(res);
        });
        unsafe {
            stream.startCaptureWithCompletionHandler(Some(&handler));
        }

        match rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                stream,
                _output: output,
                _queue: queue.into(),
                mailbox,
                running,
            }),
            Ok(Err(msg)) => {
                running.store(false, Ordering::Release);
                Err(anyhow!("启动 ScreenCaptureKit 录屏失败：{msg}"))
            }
            Err(_) => {
                running.store(false, Ordering::Release);
                Err(anyhow!("启动 ScreenCaptureKit 录屏超时"))
            }
        }
    }

    pub fn wait_next(&self, last_seq: u64, wait: Duration) -> Result<SckWaitResult> {
        let deadline = Instant::now() + wait;
        let (lock, cvar) = &*self.mailbox;
        let mut guard = lock
            .lock()
            .map_err(|_| anyhow!("ScreenCaptureKit 帧邮箱锁异常"))?;

        while guard.seq == last_seq && !guard.closed {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next_guard, timeout) = cvar
                .wait_timeout(guard, deadline - now)
                .map_err(|_| anyhow!("ScreenCaptureKit 条件变量等待异常"))?;
            guard = next_guard;
            if timeout.timed_out() {
                break;
            }
        }

        if let Some(frame) = guard.latest.take() {
            let seq = guard.seq;
            return Ok(SckWaitResult::Frame { frame, seq });
        }
        if guard.closed {
            return Ok(SckWaitResult::Closed);
        }
        Ok(SckWaitResult::Timeout)
    }
}

impl Drop for SckVideoRecorder {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        let (lock, cvar) = &*self.mailbox;
        if let Ok(mut guard) = lock.lock() {
            guard.closed = true;
            cvar.notify_all();
        }
        let (tx, rx) = sync_channel(1);
        let handler = RcBlock::new(move |_: *mut NSError| {
            let _ = tx.send(());
        });
        unsafe {
            self.stream.stopCaptureWithCompletionHandler(Some(&handler));
        }
        let _ = rx.recv_timeout(START_TIMEOUT);
    }
}
