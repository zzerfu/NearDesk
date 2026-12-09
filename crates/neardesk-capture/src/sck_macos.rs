//! macOS 原生 ScreenCaptureKit 视频采集（强制 sRGB 色彩空间输出 + 硬件缩放到目标分辨率）。

use crate::{scaled_capture_size, DisplayInfo};
use anyhow::{anyhow, Result};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{kCGColorSpaceSRGB, CGDirectDisplayID};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetDataSize, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSArray, NSError, NSObject};
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamOutput,
    SCStreamOutputType, SCWindow,
};
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const START_TIMEOUT: Duration = Duration::from_secs(5);

fn error_message(error: &NSError) -> String {
    error.localizedDescription().to_string()
}

pub struct SckFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

pub enum SckWaitResult {
    Frame { frame: SckFrame, seq: u64 },
    Timeout,
    Closed,
}

struct FrameMailbox {
    latest: Option<SckFrame>,
    spare: Vec<u8>,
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

        unsafe {
            CVPixelBufferLockBaseAddress(&pixel_buffer, CVPixelBufferLockFlags::ReadOnly);
        }

        let format_type = CVPixelBufferGetPixelFormatType(&pixel_buffer);
        let width = CVPixelBufferGetWidth(&pixel_buffer);
        let height = CVPixelBufferGetHeight(&pixel_buffer);
        let bytes_per_row = CVPixelBufferGetBytesPerRow(&pixel_buffer);
        let data_size = CVPixelBufferGetDataSize(&pixel_buffer);
        let base_address = CVPixelBufferGetBaseAddress(&pixel_buffer);

        let row_bytes = width * 4;
        if format_type != kCVPixelFormatType_32BGRA
            || base_address.is_null()
            || width == 0
            || height == 0
            || bytes_per_row < row_bytes
            || data_size < bytes_per_row.saturating_mul(height)
        {
            unsafe {
                CVPixelBufferUnlockBaseAddress(&pixel_buffer, CVPixelBufferLockFlags::ReadOnly);
            }
            return;
        }

        let mut buf = {
            let (lock, _) = &*self.mailbox;
            lock.lock()
                .ok()
                .map(|mut g| std::mem::take(&mut g.spare))
                .unwrap_or_default()
        };
        let total = row_bytes * height;
        buf.resize(total, 0);

        let src_all = unsafe { slice::from_raw_parts(base_address.cast::<u8>(), data_size) };
        if bytes_per_row == row_bytes {
            buf.copy_from_slice(&src_all[..total]);
        } else {
            for y in 0..height {
                let s_off = y * bytes_per_row;
                let d_off = y * row_bytes;
                buf[d_off..d_off + row_bytes].copy_from_slice(&src_all[s_off..s_off + row_bytes]);
            }
        }

        unsafe {
            CVPixelBufferUnlockBaseAddress(&pixel_buffer, CVPixelBufferLockFlags::ReadOnly);
        }

        if !self.running.load(Ordering::Acquire) {
            return;
        }

        let (lock, cvar) = &*self.mailbox;
        if let Ok(mut guard) = lock.lock() {
            if let Some(old) = guard.latest.take() {
                guard.spare = old.data;
            }
            guard.latest = Some(SckFrame {
                width: width as u32,
                height: height as u32,
                data: buf,
            });
            guard.seq = guard.seq.wrapping_add(1);
            cvar.notify_one();
        }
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
                spare: Vec::new(),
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
            cfg.setQueueDepth(5);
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
