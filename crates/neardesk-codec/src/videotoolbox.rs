//! 原生 macOS VideoToolbox 硬件 H.264 编码管线。
//!
//! 直接调用 Apple `VideoToolbox.framework`、`CoreVideo.framework`、`CoreMedia.framework`，
//! 无需外部 `ffmpeg` 进程与管道拷贝即可在 Apple Silicon / Intel Mac 上以 60fps 低延迟硬编码。

use crate::annexb::{normalize_sps_color_vui, ANNEXB_START_CODE, NALU_AUD, NALU_SPS};
use crate::h264::scaled_even_size;
use crate::yuv;
use crate::{EncodedFrame, EncoderConfig, VideoEncoder};
use anyhow::{anyhow, Context, Result};
use neardesk_capture::{expected_frame_bytes, PixelFormat, RawFrame};
use neardesk_protocol::VideoFormat;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

type OSStatus = i32;
type Boolean = u8;
type CFIndex = isize;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFBooleanRef = *const c_void;
type CFNumberRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type CVPixelBufferRef = *mut c_void;
type CVPixelBufferPoolRef = *mut c_void;
type CVImageBufferRef = *mut c_void;
type CMFormatDescriptionRef = *const c_void;
type CMBlockBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type VTCompressionSessionRef = *mut c_void;
type VTPixelTransferSessionRef = *mut c_void;
type VTEncodeInfoFlags = u32;

const K_CM_VIDEO_CODEC_TYPE_H264: u32 = u32::from_be_bytes(*b"avc1");
const K_CV_PIXEL_FORMAT_420V: u32 = u32::from_be_bytes(*b"420v");
const K_CV_PIXEL_FORMAT_32BGRA: u32 = u32::from_be_bytes(*b"BGRA");
const K_CV_PIXEL_FORMAT_32RGBA: u32 = u32::from_be_bytes(*b"RGBA");
const K_CV_ATTACHMENT_MODE_SHOULD_PROPAGATE: u32 = 1;
const K_CF_NUMBER_SINT32_TYPE: isize = 3;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;
const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

#[repr(C)]
struct CFCallBacks {
    _opaque: [u8; 48],
}

type VTCompressionOutputCallback = unsafe extern "C" fn(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: VTEncodeInfoFlags,
    sample_buffer: CMSampleBufferRef,
);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFAllocatorDefault: CFAllocatorRef;
    static kCFBooleanTrue: CFBooleanRef;
    static kCFBooleanFalse: CFBooleanRef;
    static kCFTypeDictionaryKeyCallBacks: CFCallBacks;
    static kCFTypeDictionaryValueCallBacks: CFCallBacks;
    static kCFTypeArrayCallBacks: CFCallBacks;

    fn CFRelease(cf: CFTypeRef);
    fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
    fn CFDictionaryCreateMutable(
        allocator: CFAllocatorRef,
        capacity: CFIndex,
        key_callbacks: *const CFCallBacks,
        value_callbacks: *const CFCallBacks,
    ) -> CFMutableDictionaryRef;
    fn CFDictionarySetValue(
        the_dict: CFMutableDictionaryRef,
        key: *const c_void,
        value: *const c_void,
    );
    fn CFDictionaryGetValueIfPresent(
        the_dict: CFDictionaryRef,
        key: *const c_void,
        value: *mut *const c_void,
    ) -> Boolean;
    fn CFArrayCreate(
        allocator: CFAllocatorRef,
        values: *const *const c_void,
        num_values: CFIndex,
        callbacks: *const CFCallBacks,
    ) -> CFArrayRef;
    fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> *const c_void;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVPixelBufferWidthKey: CFStringRef;
    static kCVPixelBufferHeightKey: CFStringRef;
    static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
    static kCVImageBufferColorPrimariesKey: CFStringRef;
    static kCVImageBufferTransferFunctionKey: CFStringRef;
    static kCVImageBufferYCbCrMatrixKey: CFStringRef;
    static kCVImageBufferColorPrimaries_ITU_R_709_2: CFStringRef;
    static kCVImageBufferTransferFunction_sRGB: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_709_2: CFStringRef;

    fn CVBufferSetAttachment(
        buffer: CVPixelBufferRef,
        key: CFStringRef,
        value: CFTypeRef,
        attachment_mode: u32,
    );

    fn CVPixelBufferPoolCreatePixelBuffer(
        allocator: CFAllocatorRef,
        pixel_buffer_pool: CVPixelBufferPoolRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> i32;
    fn CVPixelBufferCreate(
        allocator: CFAllocatorRef,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> i32;
    fn CVPixelBufferCreateWithBytes(
        allocator: CFAllocatorRef,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        base_address: *mut c_void,
        bytes_per_row: usize,
        release_callback: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
        release_ref_con: *mut c_void,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> i32;
    fn CVPixelBufferLockBaseAddress(pixel_buffer: CVPixelBufferRef, lock_flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pixel_buffer: CVPixelBufferRef, unlock_flags: u64) -> i32;
    fn CVPixelBufferGetPlaneCount(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(pixel_buffer: CVPixelBufferRef, plane: usize)
        -> *mut c_void;
    fn CVPixelBufferGetBytesPerRowOfPlane(pixel_buffer: CVPixelBufferRef, plane: usize) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    static kCMSampleAttachmentKey_NotSync: CFStringRef;

    fn CMTimeMake(value: i64, timescale: i32) -> CMTime;
    fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
    fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMFormatDescriptionRef;
    fn CMSampleBufferGetSampleAttachmentsArray(
        sbuf: CMSampleBufferRef,
        create_if_necessary: Boolean,
    ) -> CFArrayRef;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMBlockBufferGetDataLength(the_buffer: CMBlockBufferRef) -> usize;
    fn CMBlockBufferCopyDataBytes(
        the_source_buffer: CMBlockBufferRef,
        offset_to_data: usize,
        data_length: usize,
        destination: *mut c_void,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTProfileLevel_H264_High_AutoLevel: CFStringRef;
    static kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality: CFStringRef;
    static kVTCompressionPropertyKey_MaxAllowedFrameQP: CFStringRef;
    static kVTCompressionPropertyKey_ColorPrimaries: CFStringRef;
    static kVTCompressionPropertyKey_TransferFunction: CFStringRef;
    static kVTCompressionPropertyKey_YCbCrMatrix: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_DataRateLimits: CFStringRef;
    static kVTCompressionPropertyKey_MaxFrameDelayCount: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;
    static kVTPixelTransferPropertyKey_ScalingMode: CFStringRef;
    static kVTScalingMode_Normal: CFStringRef;
    static kVTPixelTransferPropertyKey_DownsamplingMode: CFStringRef;
    static kVTDownsamplingMode_Average: CFStringRef;
    static kVTPixelTransferPropertyKey_DestinationYCbCrMatrix: CFStringRef;
    static kVTPixelTransferPropertyKey_RealTime: CFStringRef;

    fn VTPixelTransferSessionCreate(
        allocator: CFAllocatorRef,
        pixel_transfer_session_out: *mut VTPixelTransferSessionRef,
    ) -> OSStatus;
    fn VTPixelTransferSessionInvalidate(session: VTPixelTransferSessionRef);
    fn VTPixelTransferSessionTransferImage(
        session: VTPixelTransferSessionRef,
        source_buffer: CVPixelBufferRef,
        destination_buffer: CVPixelBufferRef,
    ) -> OSStatus;

    fn VTCompressionSessionCreate(
        allocator: CFAllocatorRef,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: CFDictionaryRef,
        source_image_buffer_attributes: CFDictionaryRef,
        compressed_data_allocator: CFAllocatorRef,
        output_callback: Option<VTCompressionOutputCallback>,
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut VTCompressionSessionRef,
    ) -> OSStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;
    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        image_buffer: CVImageBufferRef,
        presentation_time_stamp: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut VTEncodeInfoFlags,
    ) -> OSStatus;
    fn VTCompressionSessionCompleteFrames(
        session: VTCompressionSessionRef,
        complete_until_presentation_time_stamp: CMTime,
    ) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
    fn VTCompressionSessionGetPixelBufferPool(
        session: VTCompressionSessionRef,
    ) -> CVPixelBufferPoolRef;
    fn VTSessionSetProperty(
        session: CFTypeRef,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> OSStatus;
}

/// RAII 包装 CoreFoundation 对象，离开作用域自动 `CFRelease`。
struct OwnedCf(CFTypeRef);

impl OwnedCf {
    unsafe fn from_create(raw: CFTypeRef) -> Option<Self> {
        if raw.is_null() {
            None
        } else {
            Some(Self(raw))
        }
    }

    fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for OwnedCf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

fn cf_number_i32(val: i32) -> Option<OwnedCf> {
    unsafe {
        let raw = CFNumberCreate(
            kCFAllocatorDefault,
            K_CF_NUMBER_SINT32_TYPE,
            (&val as *const i32).cast(),
        );
        OwnedCf::from_create(raw)
    }
}

fn cf_number_i64(val: i64) -> Option<OwnedCf> {
    unsafe {
        let raw = CFNumberCreate(
            kCFAllocatorDefault,
            K_CF_NUMBER_SINT64_TYPE,
            (&val as *const i64).cast(),
        );
        OwnedCf::from_create(raw)
    }
}

fn cf_number_f64(val: f64) -> Option<OwnedCf> {
    unsafe {
        let raw = CFNumberCreate(
            kCFAllocatorDefault,
            K_CF_NUMBER_FLOAT64_TYPE,
            (&val as *const f64).cast(),
        );
        OwnedCf::from_create(raw)
    }
}

fn create_mutable_dict(capacity: isize) -> Option<OwnedCf> {
    unsafe {
        let raw = CFDictionaryCreateMutable(
            kCFAllocatorDefault,
            capacity,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        );
        OwnedCf::from_create(raw.cast())
    }
}

unsafe fn attach_srgb_bt709_color_attachments(pxbuf: CVPixelBufferRef) {
    unsafe {
        CVBufferSetAttachment(
            pxbuf,
            kCVImageBufferColorPrimariesKey,
            kCVImageBufferColorPrimaries_ITU_R_709_2,
            K_CV_ATTACHMENT_MODE_SHOULD_PROPAGATE,
        );
        CVBufferSetAttachment(
            pxbuf,
            kCVImageBufferTransferFunctionKey,
            kCVImageBufferTransferFunction_sRGB,
            K_CV_ATTACHMENT_MODE_SHOULD_PROPAGATE,
        );
        CVBufferSetAttachment(
            pxbuf,
            kCVImageBufferYCbCrMatrixKey,
            kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            K_CV_ATTACHMENT_MODE_SHOULD_PROPAGATE,
        );
    }
}

struct VtPacket {
    annexb: Vec<u8>,
    keyframe: bool,
    pts_ms: u64,
}

struct OutputQueue {
    packets: VecDeque<VtPacket>,
    in_flight_pts: VecDeque<u64>,
    in_flight: usize,
}

struct OutputSink {
    queue: Mutex<OutputQueue>,
    cvar: Condvar,
}

unsafe extern "C" fn vt_output_callback(
    output_callback_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: VTEncodeInfoFlags,
    sample_buffer: CMSampleBufferRef,
) {
    if output_callback_ref_con.is_null() {
        return;
    }
    let sink = unsafe { &*(output_callback_ref_con as *const OutputSink) };

    if status != 0 || sample_buffer.is_null() {
        if let Ok(mut queue) = sink.queue.lock() {
            queue.in_flight = queue.in_flight.saturating_sub(1);
            let _ = queue.in_flight_pts.pop_front();
            sink.cvar.notify_all();
        }
        return;
    }

    let attachments = unsafe { CMSampleBufferGetSampleAttachmentsArray(sample_buffer, 0) };
    let mut is_keyframe = true;
    if !attachments.is_null() && unsafe { CFArrayGetCount(attachments) } > 0 {
        let dict = unsafe { CFArrayGetValueAtIndex(attachments, 0) };
        if !dict.is_null() {
            let mut not_sync: *const c_void = ptr::null();
            let present = unsafe {
                CFDictionaryGetValueIfPresent(
                    dict,
                    kCMSampleAttachmentKey_NotSync,
                    &raw mut not_sync,
                )
            };
            if present != 0 && not_sync != unsafe { kCFBooleanFalse } {
                is_keyframe = false;
            }
        }
    }

    let fmt_desc = unsafe { CMSampleBufferGetFormatDescription(sample_buffer) };
    let mut nalu_len_size = 4usize;
    let mut param_sets: Vec<&[u8]> = Vec::new();
    if !fmt_desc.is_null() {
        let mut count: usize = 0;
        let mut nal_hdr_len: i32 = 4;
        let st = unsafe {
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt_desc,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut count,
                &raw mut nal_hdr_len,
            )
        };
        if st == 0 && (1..=4).contains(&nal_hdr_len) {
            nalu_len_size = nal_hdr_len as usize;
        }
        if st == 0 && is_keyframe {
            for idx in 0..count {
                let mut ptr_out: *const u8 = ptr::null();
                let mut size_out: usize = 0;
                let pst = unsafe {
                    CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        fmt_desc,
                        idx,
                        &raw mut ptr_out,
                        &raw mut size_out,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                };
                if pst == 0 && !ptr_out.is_null() && size_out > 0 {
                    param_sets.push(unsafe { std::slice::from_raw_parts(ptr_out, size_out) });
                }
            }
        }
    }

    let block = unsafe { CMSampleBufferGetDataBuffer(sample_buffer) };
    if block.is_null() {
        return;
    }
    let data_len = unsafe { CMBlockBufferGetDataLength(block) };
    if data_len == 0 {
        return;
    }

    let mut avcc = vec![0u8; data_len];
    if unsafe { CMBlockBufferCopyDataBytes(block, 0, data_len, avcc.as_mut_ptr().cast()) } != 0 {
        return;
    }

    let mut annexb = Vec::with_capacity(data_len + 128);
    if is_keyframe {
        for ps in param_sets {
            annexb.extend_from_slice(&ANNEXB_START_CODE);
            if !ps.is_empty() && (ps[0] & 0x1F) == NALU_SPS {
                annexb.extend_from_slice(&normalize_sps_color_vui(ps));
            } else {
                annexb.extend_from_slice(ps);
            }
        }
    }

    let mut pos = 0usize;
    while pos + nalu_len_size <= avcc.len() {
        let mut len = 0usize;
        for &b in &avcc[pos..pos + nalu_len_size] {
            len = (len << 8) | usize::from(b);
        }
        pos += nalu_len_size;
        if len == 0 {
            continue;
        }
        if pos + len > avcc.len() {
            break;
        }
        let nalu = &avcc[pos..pos + len];
        pos += len;
        if (nalu[0] & 0x1F) == NALU_AUD {
            continue;
        }
        annexb.extend_from_slice(&ANNEXB_START_CODE);
        annexb.extend_from_slice(nalu);
    }

    if let Ok(mut queue) = sink.queue.lock() {
        queue.in_flight = queue.in_flight.saturating_sub(1);
        let pts_ms = queue.in_flight_pts.pop_front().unwrap_or(0);
        if !annexb.is_empty() {
            queue.packets.push_back(VtPacket {
                annexb,
                keyframe: is_keyframe,
                pts_ms,
            });
        }
        sink.cvar.notify_all();
    }
}

unsafe fn attach_srgb_rgb_color_attachments(pxbuf: CVPixelBufferRef) {
    unsafe {
        CVBufferSetAttachment(
            pxbuf,
            kCVImageBufferColorPrimariesKey,
            kCVImageBufferColorPrimaries_ITU_R_709_2,
            K_CV_ATTACHMENT_MODE_SHOULD_PROPAGATE,
        );
        CVBufferSetAttachment(
            pxbuf,
            kCVImageBufferTransferFunctionKey,
            kCVImageBufferTransferFunction_sRGB,
            K_CV_ATTACHMENT_MODE_SHOULD_PROPAGATE,
        );
    }
}

/// 包装 VideoToolbox 硬件 `VTPixelTransferSession`，用于在 GPU/IOSurface 侧直接完成
/// `32BGRA / 32RGBA → 420v (BT.709 Limited NV12)` 色彩转换与缩放，彻底消除 CPU 标量转换与每帧起线程。
struct PixelTransferSession {
    raw: NonNull<c_void>,
}

unsafe impl Send for PixelTransferSession {}

impl PixelTransferSession {
    fn new() -> Result<Self> {
        let mut raw: VTPixelTransferSessionRef = ptr::null_mut();
        let st = unsafe { VTPixelTransferSessionCreate(kCFAllocatorDefault, &raw mut raw) };
        let Some(ptr) = NonNull::new(raw) else {
            anyhow::bail!("VTPixelTransferSessionCreate 失败（OSStatus={st}）");
        };
        if st != 0 {
            unsafe { CFRelease(ptr.as_ptr().cast()) };
            anyhow::bail!("VTPixelTransferSessionCreate 失败（OSStatus={st}）");
        }
        unsafe {
            let _ = VTSessionSetProperty(
                ptr.as_ptr().cast(),
                kVTPixelTransferPropertyKey_RealTime,
                kCFBooleanTrue,
            );
            let _ = VTSessionSetProperty(
                ptr.as_ptr().cast(),
                kVTPixelTransferPropertyKey_ScalingMode,
                kVTScalingMode_Normal,
            );
            let _ = VTSessionSetProperty(
                ptr.as_ptr().cast(),
                kVTPixelTransferPropertyKey_DownsamplingMode,
                kVTDownsamplingMode_Average,
            );
            let _ = VTSessionSetProperty(
                ptr.as_ptr().cast(),
                kVTPixelTransferPropertyKey_DestinationYCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            );
        }
        Ok(Self { raw: ptr })
    }

    fn transfer(&self, src: CVPixelBufferRef, dst: CVPixelBufferRef) -> Result<()> {
        let st = unsafe { VTPixelTransferSessionTransferImage(self.raw.as_ptr(), src, dst) };
        if st != 0 {
            anyhow::bail!("VTPixelTransferSessionTransferImage 失败（OSStatus={st}）");
        }
        Ok(())
    }
}

impl Drop for PixelTransferSession {
    fn drop(&mut self) {
        unsafe {
            VTPixelTransferSessionInvalidate(self.raw.as_ptr());
            CFRelease(self.raw.as_ptr().cast());
        }
    }
}

struct VtSession {
    session: NonNull<c_void>,
    transfer: PixelTransferSession,
    sink_ptr: *mut OutputSink,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    fps: u32,
    emitted_frames: u64,
    /// 仅当硬件 VTPixelTransferSession 意外不可用时作为兜底复用的 NV12 缓冲。
    nv12_buf: Vec<u8>,
}

unsafe impl Send for VtSession {}

impl VtSession {
    fn spawn(in_w: u32, in_h: u32, config: &EncoderConfig) -> Result<Self> {
        let (out_w, out_h) = scaled_even_size(in_w, in_h, config.max_width);
        let transfer = PixelTransferSession::new()?;

        let src_attrs = create_mutable_dict(4).context("创建 CVPixelBuffer 属性字典失败")?;
        let empty_io = create_mutable_dict(0).context("创建 IOSurface 空字典失败")?;
        let px_fmt = cf_number_i32(K_CV_PIXEL_FORMAT_420V as i32).context("创建像素格式 CFNumber 失败")?;
        let cf_in_w = cf_number_i32(out_w as i32).context("创建宽度 CFNumber 失败")?;
        let cf_in_h = cf_number_i32(out_h as i32).context("创建高度 CFNumber 失败")?;

        unsafe {
            CFDictionarySetValue(
                src_attrs.as_ptr().cast_mut(),
                kCVPixelBufferPixelFormatTypeKey,
                px_fmt.as_ptr(),
            );
            CFDictionarySetValue(
                src_attrs.as_ptr().cast_mut(),
                kCVPixelBufferWidthKey,
                cf_in_w.as_ptr(),
            );
            CFDictionarySetValue(
                src_attrs.as_ptr().cast_mut(),
                kCVPixelBufferHeightKey,
                cf_in_h.as_ptr(),
            );
            CFDictionarySetValue(
                src_attrs.as_ptr().cast_mut(),
                kCVPixelBufferIOSurfacePropertiesKey,
                empty_io.as_ptr(),
            );
        }

        let sink_ptr = Box::into_raw(Box::new(OutputSink {
            queue: Mutex::new(OutputQueue {
                packets: VecDeque::with_capacity(4),
                in_flight_pts: VecDeque::with_capacity(4),
                in_flight: 0,
            }),
            cvar: Condvar::new(),
        }));

        let mut session_raw: VTCompressionSessionRef = ptr::null_mut();
        let status = unsafe {
            VTCompressionSessionCreate(
                kCFAllocatorDefault,
                out_w as i32,
                out_h as i32,
                K_CM_VIDEO_CODEC_TYPE_H264,
                ptr::null(),
                src_attrs.as_ptr(),
                kCFAllocatorDefault,
                Some(vt_output_callback),
                sink_ptr.cast(),
                &raw mut session_raw,
            )
        };
        if status != 0 || session_raw.is_null() {
            unsafe { drop(Box::from_raw(sink_ptr)) };
            anyhow::bail!("VTCompressionSessionCreate 失败（OSStatus={status}）");
        }

        let session = NonNull::new(session_raw).expect("non-null checked");
        let guard = Self {
            session,
            transfer,
            sink_ptr,
            in_w,
            in_h,
            out_w,
            out_h,
            fps: config.fps.clamp(1, 60),
            emitted_frames: 0,
            nv12_buf: Vec::new(),
        };
        guard.configure_properties(config);

        let prep = unsafe { VTCompressionSessionPrepareToEncodeFrames(guard.session.as_ptr()) };
        if prep != 0 {
            anyhow::bail!("VTCompressionSessionPrepareToEncodeFrames 失败（OSStatus={prep}）");
        }

        Ok(guard)
    }

    fn set_prop(&self, key: CFStringRef, value: CFTypeRef) {
        if !value.is_null() {
            unsafe {
                let _ = VTSessionSetProperty(self.session.as_ptr(), key, value);
            }
        }
    }

    fn configure_properties(&self, config: &EncoderConfig) {
        let fps = config.fps.clamp(1, 60);
        let gop = (fps * 2).clamp(30, 120) as i32;
        let avg_bps = ((config.bitrate_kbps as i64) * 1000).min(i64::from(i32::MAX)) as i32;
        // 1.5x 峰值突发上限但收紧到 250ms 窗口，兼顾关键帧清晰度并避免 1 秒级大突发阻塞队列。
        let limit_bytes_per_quarter_sec =
            (((config.bitrate_kbps as i64) * 125 * 3 / 2) / 4).max(64_000);

        unsafe {
            self.set_prop(kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
            self.set_prop(kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
            self.set_prop(
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_H264_High_AutoLevel,
            );
            self.set_prop(
                kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                kCFBooleanTrue,
            );
            self.set_prop(
                kVTCompressionPropertyKey_ColorPrimaries,
                kCVImageBufferColorPrimaries_ITU_R_709_2,
            );
            self.set_prop(
                kVTCompressionPropertyKey_TransferFunction,
                kCVImageBufferTransferFunction_sRGB,
            );
            self.set_prop(
                kVTCompressionPropertyKey_YCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            );

            // 高码率档位下收紧最大 QP 上限，在实时 60fps 吞吐与文字清晰度间保持均衡。
            let max_qp = if config.bitrate_kbps >= 60_000 {
                20
            } else if config.bitrate_kbps >= 30_000 {
                22
            } else if config.bitrate_kbps >= 15_000 {
                25
            } else {
                28
            };
            if let Some(cf_max_qp) = cf_number_i32(max_qp) {
                self.set_prop(kVTCompressionPropertyKey_MaxAllowedFrameQP, cf_max_qp.as_ptr());
            }

            if let Some(delay) = cf_number_i32(0) {
                self.set_prop(kVTCompressionPropertyKey_MaxFrameDelayCount, delay.as_ptr());
            }
            if let Some(cf_fps) = cf_number_i32(fps as i32) {
                self.set_prop(kVTCompressionPropertyKey_ExpectedFrameRate, cf_fps.as_ptr());
            }
            if let Some(cf_gop) = cf_number_i32(gop) {
                self.set_prop(kVTCompressionPropertyKey_MaxKeyFrameInterval, cf_gop.as_ptr());
            }
            if let Some(cf_dur) = cf_number_f64(2.0) {
                self.set_prop(
                    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                    cf_dur.as_ptr(),
                );
            }
            if let Some(cf_bps) = cf_number_i32(avg_bps) {
                self.set_prop(kVTCompressionPropertyKey_AverageBitRate, cf_bps.as_ptr());
            }
            if let (Some(bytes), Some(sec)) =
                (cf_number_i64(limit_bytes_per_quarter_sec), cf_number_f64(0.25))
            {
                let vals = [bytes.as_ptr(), sec.as_ptr()];
                if let Some(arr) = OwnedCf::from_create(CFArrayCreate(
                    kCFAllocatorDefault,
                    vals.as_ptr(),
                    2,
                    &raw const kCFTypeArrayCallBacks,
                )) {
                    self.set_prop(kVTCompressionPropertyKey_DataRateLimits, arr.as_ptr());
                }
            }
        }
    }

    fn acquire_pixel_buffer(&self) -> Result<OwnedCf> {
        let mut pxbuf: CVPixelBufferRef = ptr::null_mut();
        let pool = unsafe { VTCompressionSessionGetPixelBufferPool(self.session.as_ptr()) };
        if !pool.is_null() {
            let st = unsafe {
                CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &raw mut pxbuf)
            };
            if st == 0 && !pxbuf.is_null() {
                unsafe { attach_srgb_bt709_color_attachments(pxbuf) };
                return unsafe { OwnedCf::from_create(pxbuf.cast()) }
                    .context("获取池化 CVPixelBuffer 失败");
            }
        }

        let st = unsafe {
            CVPixelBufferCreate(
                kCFAllocatorDefault,
                self.out_w as usize,
                self.out_h as usize,
                K_CV_PIXEL_FORMAT_420V,
                ptr::null(),
                &raw mut pxbuf,
            )
        };
        if st != 0 || pxbuf.is_null() {
            anyhow::bail!("CVPixelBufferCreate 失败（CVReturn={st}）");
        }
        unsafe { attach_srgb_bt709_color_attachments(pxbuf) };
        unsafe { OwnedCf::from_create(pxbuf.cast()) }.context("创建 CVPixelBuffer 失败")
    }

    fn copy_nv12_planes_to_pxbuf(
        nv12: &[u8],
        out_w: u32,
        out_h: u32,
        pxbuf: CVPixelBufferRef,
    ) -> Result<()> {
        let lock_res = unsafe { CVPixelBufferLockBaseAddress(pxbuf, 0) };
        if lock_res != 0 {
            anyhow::bail!("锁定 CVPixelBuffer 失败（CVReturn={lock_res}）");
        }

        let copy_res = (|| -> Result<()> {
            let planes = unsafe { CVPixelBufferGetPlaneCount(pxbuf) };
            if planes < 2 {
                anyhow::bail!("CVPixelBuffer 不是双平面格式（planes={planes}）");
            }
            let w = out_w as usize;
            let h = out_h as usize;
            let y_src = &nv12[..w * h];
            let uv_src = &nv12[w * h..w * h + w * h / 2];

            for (plane_index, (src, rows, row_bytes)) in
                [(y_src, h, w), (uv_src, h / 2, w)].into_iter().enumerate()
            {
                let dst =
                    unsafe { CVPixelBufferGetBaseAddressOfPlane(pxbuf, plane_index) } as *mut u8;
                let dst_stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(pxbuf, plane_index) };
                if dst.is_null() || dst_stride < row_bytes {
                    anyhow::bail!("CVPixelBuffer 平面 {plane_index} 布局无效");
                }
                for row in 0..rows {
                    let src_row = &src[row * row_bytes..(row + 1) * row_bytes];
                    unsafe {
                        ptr::copy_nonoverlapping(
                            src_row.as_ptr(),
                            dst.add(row * dst_stride),
                            row_bytes,
                        );
                    }
                }
            }
            Ok(())
        })();
        unsafe { CVPixelBufferUnlockBaseAddress(pxbuf, 0) };
        copy_res
    }

    /// 将 CPU 侧 RGBA/BGRA 切片零拷贝包装为临时 `CVPixelBuffer` 并交由硬件 `VTPixelTransferSession`
    /// 直接转换并缩放到目标 `420v`（BT.709 Limited NV12）IOSurface。
    fn transfer_cpu_rgb_to_420v(
        &self,
        pixels: &[u8],
        format: PixelFormat,
        src_w: u32,
        src_h: u32,
        dst_pxbuf: CVPixelBufferRef,
    ) -> Result<()> {
        let cv_fmt = match format {
            PixelFormat::Bgra => K_CV_PIXEL_FORMAT_32BGRA,
            PixelFormat::Rgba => K_CV_PIXEL_FORMAT_32RGBA,
            PixelFormat::Nv12 => anyhow::bail!("NV12 不走 RGB 硬件转换路径"),
        };
        let mut src_raw: CVPixelBufferRef = ptr::null_mut();
        let st = unsafe {
            CVPixelBufferCreateWithBytes(
                kCFAllocatorDefault,
                src_w as usize,
                src_h as usize,
                cv_fmt,
                pixels.as_ptr() as *mut c_void,
                (src_w as usize) * 4,
                None,
                ptr::null_mut(),
                ptr::null(),
                &raw mut src_raw,
            )
        };
        let src_guard = unsafe { OwnedCf::from_create(src_raw.cast()) }
            .filter(|_| st == 0)
            .ok_or_else(|| anyhow!("CVPixelBufferCreateWithBytes 失败（CVReturn={st}）"))?;
        unsafe { attach_srgb_rgb_color_attachments(src_guard.as_ptr().cast_mut()) };
        self.transfer
            .transfer(src_guard.as_ptr().cast_mut(), dst_pxbuf)
    }

    fn encode_frame(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<Option<VtPacket>> {
        let out_w = self.out_w;
        let out_h = self.out_h;
        let pxbuf_guard = self.acquire_pixel_buffer()?;
        let pxbuf: CVPixelBufferRef = pxbuf_guard.as_ptr().cast_mut();

        if let Some(ref native) = frame.native_buffer {
            // 主路径（macOS ScreenCaptureKit）：零拷贝 IOSurface → 硬件 VTPixelTransferSession →
            // 420v (BT.709 studio-swing NV12) 池化 IOSurface，全程零 CPU 拷贝、零起线程。
            self.transfer.transfer(native.as_ptr(), pxbuf)?;
            unsafe { attach_srgb_bt709_color_attachments(pxbuf) };
        } else {
            let expected = expected_frame_bytes(frame.width, frame.height, frame.pixel_format)
                .context("画面尺寸溢出")?;
            if frame.rgba.len() < expected {
                anyhow::bail!(
                    "输入缓冲长度不足：{} < {}（{}x{}，{:?}）",
                    frame.rgba.len(),
                    expected,
                    frame.width,
                    frame.height,
                    frame.pixel_format
                );
            }

            let direct_nv12 = frame.pixel_format == PixelFormat::Nv12
                && frame.width == out_w
                && frame.height == out_h;
            if direct_nv12 {
                // 同尺寸 NV12 直接按平面拷入池化 CVPixelBuffer，省去中间 nv12_buf 二次拷贝。
                Self::copy_nv12_planes_to_pxbuf(&frame.rgba[..expected], out_w, out_h, pxbuf)?;
            } else if matches!(frame.pixel_format, PixelFormat::Bgra | PixelFormat::Rgba)
                && self
                    .transfer_cpu_rgb_to_420v(
                        &frame.rgba[..expected],
                        frame.pixel_format,
                        frame.width,
                        frame.height,
                        pxbuf,
                    )
                    .is_ok()
            {
                unsafe { attach_srgb_bt709_color_attachments(pxbuf) };
            } else {
                // 极端异常格式兜底回退到软件 BT.709 NV12 转换。
                yuv::convert_to_nv12(
                    &frame.rgba[..expected],
                    frame.pixel_format,
                    frame.width,
                    frame.height,
                    out_w,
                    out_h,
                    &mut self.nv12_buf,
                );
                Self::copy_nv12_planes_to_pxbuf(&self.nv12_buf, out_w, out_h, pxbuf)?;
            }
        }

        let frame_props = if force_keyframe {
            let dict = create_mutable_dict(1).context("创建帧属性字典失败")?;
            unsafe {
                CFDictionarySetValue(
                    dict.as_ptr().cast_mut(),
                    kVTEncodeFrameOptionKey_ForceKeyFrame,
                    kCFBooleanTrue,
                );
            }
            Some(dict)
        } else {
            None
        };

        let sink = unsafe { &*self.sink_ptr };
        if let Ok(mut queue) = sink.queue.lock() {
            queue.in_flight += 1;
            queue.in_flight_pts.push_back(frame.pts_ms);
        }

        let pts = unsafe { CMTimeMake(frame.pts_ms as i64, 1000) };
        let duration = unsafe { CMTimeMake(1, self.fps as i32) };
        let props_ptr = frame_props.as_ref().map_or(ptr::null(), OwnedCf::as_ptr);

        let st = unsafe {
            VTCompressionSessionEncodeFrame(
                self.session.as_ptr(),
                pxbuf,
                pts,
                duration,
                props_ptr,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if st != 0 {
            if let Ok(mut queue) = sink.queue.lock() {
                queue.in_flight = queue.in_flight.saturating_sub(1);
                let _ = queue.in_flight_pts.pop_back();
            }
            anyhow::bail!("VTCompressionSessionEncodeFrame 失败（OSStatus={st}）");
        }

        let need_sync = self.emitted_frames == 0 || force_keyframe;
        if need_sync {
            let comp_st =
                unsafe { VTCompressionSessionCompleteFrames(self.session.as_ptr(), pts) };
            if comp_st != 0 {
                anyhow::bail!("VTCompressionSessionCompleteFrames 失败（OSStatus={comp_st}）");
            }
        }

        // VideoToolbox 硬编码单帧通常 1~3ms 完成；通过条件变量短暂等待当前帧回调即可立即发包，
        // 避免 in_flight == 1 时空返回 None、多拖一整帧（16~33ms）才在下次采集周期发出。
        let wait = if need_sync {
            Duration::from_millis(200)
        } else {
            Duration::from_millis(20)
        };

        let pkt = self.pop_wait(wait);
        if pkt.is_some() {
            self.emitted_frames += 1;
        }
        Ok(pkt)
    }

    fn has_in_flight(&self) -> bool {
        let sink = unsafe { &*self.sink_ptr };
        sink.queue
            .lock()
            .is_ok_and(|q| q.in_flight > 0 || !q.packets.is_empty())
    }

    fn pop_wait(&self, wait: Duration) -> Option<VtPacket> {
        let sink = unsafe { &*self.sink_ptr };
        let Ok(mut guard) = sink.queue.lock() else {
            return None;
        };
        if let Some(pkt) = guard.packets.pop_front() {
            return Some(pkt);
        }
        if wait.is_zero() {
            return None;
        }
        let deadline = std::time::Instant::now() + wait;
        while guard.packets.is_empty() && guard.in_flight > 0 {
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            let Ok((next_guard, timeout)) = sink.cvar.wait_timeout(guard, deadline - now) else {
                return None;
            };
            guard = next_guard;
            if timeout.timed_out() {
                break;
            }
        }
        guard.packets.pop_front()
    }

    fn drain_one(&self) -> Option<VtPacket> {
        let sink = unsafe { &*self.sink_ptr };
        sink.queue.lock().ok().and_then(|mut q| q.packets.pop_front())
    }
}

impl Drop for VtSession {
    fn drop(&mut self) {
        unsafe {
            VTCompressionSessionInvalidate(self.session.as_ptr());
            CFRelease(self.session.as_ptr());
            drop(Box::from_raw(self.sink_ptr));
        }
    }
}

static VT_AVAILABLE: OnceLock<bool> = OnceLock::new();

/// 原生 Apple VideoToolbox H.264 编码器。
pub struct VideoToolboxEncoder {
    config: EncoderConfig,
    session: Option<VtSession>,
    sequence: u32,
}

impl VideoToolboxEncoder {
    pub fn is_available() -> bool {
        *VT_AVAILABLE.get_or_init(|| {
            let probe = EncoderConfig::default();
            VtSession::spawn(128, 128, &probe).is_ok()
        })
    }

    pub fn try_new(config: EncoderConfig) -> Option<Self> {
        if !Self::is_available() {
            return None;
        }
        Some(Self {
            config: config.sanitized(),
            session: None,
            sequence: 0,
        })
    }

    fn ensure_session(&mut self, in_w: u32, in_h: u32) -> Result<&mut VtSession> {
        let needs_rebuild = self
            .session
            .as_ref()
            .is_none_or(|s| s.in_w != in_w || s.in_h != in_h);
        if needs_rebuild {
            self.session = None;
            self.session = Some(VtSession::spawn(in_w, in_h, &self.config)?);
        }
        self.session
            .as_mut()
            .ok_or_else(|| anyhow!("VideoToolbox 会话未就绪"))
    }
}

impl VideoEncoder for VideoToolboxEncoder {
    fn config(&self) -> &EncoderConfig {
        &self.config
    }

    fn format(&self) -> VideoFormat {
        VideoFormat::H264
    }

    fn backend_name(&self) -> &'static str {
        "h264_videotoolbox"
    }

    fn needs_flush(&self) -> bool {
        self.session.as_ref().is_some_and(VtSession::has_in_flight)
    }

    fn drain_pending(&mut self) -> Result<Vec<EncodedFrame>> {
        let mut out = Vec::new();
        let Some(sess) = self.session.as_mut() else {
            return Ok(out);
        };
        let out_w = sess.out_w;
        let out_h = sess.out_h;
        while let Some(pkt) = sess.drain_one() {
            sess.emitted_frames += 1;
            self.sequence = self.sequence.wrapping_add(1);
            out.push(EncodedFrame {
                format: VideoFormat::H264,
                keyframe: pkt.keyframe,
                width: out_w,
                height: out_h,
                pts_ms: pkt.pts_ms,
                sequence: self.sequence,
                data: pkt.annexb,
            });
        }
        Ok(out)
    }

    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<Option<EncodedFrame>> {
        let already_emitted = self.session.as_ref().is_some_and(|s| s.emitted_frames > 0);
        if frame.unchanged && !force_keyframe && already_emitted {
            if let Some(sess) = self.session.as_mut() {
                if sess.has_in_flight() {
                    let out_w = sess.out_w;
                    let out_h = sess.out_h;
                    if let Some(pkt) = sess.pop_wait(Duration::from_millis(16)) {
                        sess.emitted_frames += 1;
                        self.sequence = self.sequence.wrapping_add(1);
                        return Ok(Some(EncodedFrame {
                            format: VideoFormat::H264,
                            keyframe: pkt.keyframe,
                            width: out_w,
                            height: out_h,
                            pts_ms: pkt.pts_ms,
                            sequence: self.sequence,
                            data: pkt.annexb,
                        }));
                    }
                }
            }
            return Ok(None);
        }

        let sess = self.ensure_session(frame.width, frame.height)?;
        let force = force_keyframe || sess.emitted_frames == 0;
        let out_w = sess.out_w;
        let out_h = sess.out_h;
        let Some(pkt) = sess.encode_frame(frame, force)? else {
            return Ok(None);
        };

        self.sequence = self.sequence.wrapping_add(1);
        Ok(Some(EncodedFrame {
            format: VideoFormat::H264,
            keyframe: pkt.keyframe,
            width: out_w,
            height: out_h,
            pts_ms: pkt.pts_ms,
            sequence: self.sequence,
            data: pkt.annexb,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_nalu_type(annexb: &[u8], nalu_type: u8) -> bool {
        annexb
            .windows(5)
            .any(|w| w[0..4] == [0, 0, 0, 1] && (w[4] & 0x1F) == nalu_type)
    }

    #[test]
    fn encodes_keyframe_delta_and_forced_idr() {
        let mut enc = VideoToolboxEncoder::try_new(EncoderConfig {
            fps: 60,
            max_width: 320,
            bitrate_kbps: 10_000,
            ..Default::default()
        })
        .expect("macOS 应支持原生 VideoToolbox 编码");

        let mut rgba = vec![60u8; 320 * 200 * 4];
        let f1 = RawFrame::new(320, 200, rgba.clone(), 0);
        let out1 = enc.encode(&f1, true).unwrap().expect("首帧应输出关键帧");
        assert!(out1.keyframe);
        assert!(has_nalu_type(&out1.data, 7), "首帧应包含 SPS");
        assert!(has_nalu_type(&out1.data, 8), "首帧应包含 PPS");
        assert!(has_nalu_type(&out1.data, 5), "首帧应包含 IDR");

        rgba.fill(180);
        let f2 = RawFrame::new(320, 200, rgba.clone(), 16);
        let mut emitted = Vec::new();
        if let Some(out2) = enc.encode(&f2, false).unwrap() {
            emitted.push(out2);
        }
        emitted.extend(enc.drain_pending().unwrap());

        let f3 = RawFrame::new(320, 200, rgba, 33);
        if let Some(out3) = enc.encode(&f3, true).unwrap() {
            emitted.push(out3);
        }
        emitted.extend(enc.drain_pending().unwrap());

        assert!(emitted.len() >= 2, "P 帧与强制关键帧均应输出");
        assert_eq!(emitted[0].sequence, 2);
        let last = emitted.last().unwrap();
        assert!(last.keyframe);
        assert!(has_nalu_type(&last.data, 5));
    }

    /// VT 只接受我们自转的 BT.709 studio-swing NV12；SPS 里也必须声明成 709 + limited，
    /// 否则解码端会按 full range 展开，画面整体发白。
    #[test]
    fn nv12_input_keeps_bt709_limited_vui() {
        let width = 192u32;
        let height = 128u32;
        let mut enc = VideoToolboxEncoder::try_new(EncoderConfig {
            fps: 30,
            max_width: width,
            bitrate_kbps: 20_000,
            ..Default::default()
        })
        .expect("macOS 应支持原生 VideoToolbox 编码");

        let mut nv12 = vec![0u8; (width * height) as usize * 3 / 2];
        nv12[..(width * height) as usize].fill(126);
        nv12[(width * height) as usize..].fill(128);
        let frame = RawFrame::new_nv12(width, height, nv12, 0);
        let out = enc.encode(&frame, true).unwrap().expect("首帧应输出关键帧");
        assert!(out.keyframe);
        assert!(has_nalu_type(&out.data, 7));

        let sps_pos = out
            .data
            .windows(5)
            .position(|w| w[0..4] == [0, 0, 0, 1] && (w[4] & 0x1F) == 7)
            .expect("应包含 SPS 起始码");
        let sps_body_start = sps_pos + 4;
        let sps_end = out.data[sps_body_start..]
            .windows(3)
            .position(|w| w == [0, 0, 1])
            .map(|p| {
                let raw_end = sps_body_start + p;
                if raw_end > sps_body_start && out.data[raw_end - 1] == 0 {
                    raw_end - 1
                } else {
                    raw_end
                }
            })
            .unwrap_or(out.data.len());
        let sps = &out.data[sps_body_start..sps_end];
        assert_eq!(sps[0] & 0x1F, NALU_SPS, "应为 SPS NALU");
        assert_eq!(sps[1], 0x64, "应为 High profile");
        assert_eq!(
            crate::annexb::parse_sps_vui(sps),
            Some(Some(crate::annexb::SpsColorVui {
                video_full_range_flag: false,
                colour_primaries: Some(1),
                transfer_characteristics: Some(13),
                matrix_coefficients: Some(1),
            })),
            "SPS VUI 应精确声明为 BT.709 primaries + sRGB transfer (13) + BT.709 matrix + Limited"
        );
        assert_eq!(
            crate::annexb::parse_sps_reorder_frames(sps),
            Some(Some(0)),
            "SPS VUI 应显式声明 max_num_reorder_frames = 0，消除 Windows 硬件解码器 DPB 重排缓冲延迟"
        );
    }

    fn create_test_bgra_iosurface(
        width: u32,
        height: u32,
        bgra: [u8; 4],
    ) -> neardesk_capture::MacPixelBuffer {
        let attrs = create_mutable_dict(1).expect("attrs");
        let empty_io = create_mutable_dict(0).expect("empty_io");
        unsafe {
            CFDictionarySetValue(
                attrs.as_ptr().cast_mut(),
                kCVPixelBufferIOSurfacePropertiesKey,
                empty_io.as_ptr(),
            );
        }
        let mut raw: CVPixelBufferRef = ptr::null_mut();
        let st = unsafe {
            CVPixelBufferCreate(
                kCFAllocatorDefault,
                width as usize,
                height as usize,
                K_CV_PIXEL_FORMAT_32BGRA,
                attrs.as_ptr(),
                &raw mut raw,
            )
        };
        assert_eq!(st, 0, "创建测试用 32BGRA IOSurface CVPixelBuffer 失败");
        unsafe {
            attach_srgb_rgb_color_attachments(raw);
            assert_eq!(CVPixelBufferLockBaseAddress(raw, 0), 0);
            let base = cv_base_address(raw) as *mut u8;
            let stride = cv_bytes_per_row(raw);
            for y in 0..height as usize {
                let row = std::slice::from_raw_parts_mut(base.add(y * stride), width as usize * 4);
                for px in row.chunks_exact_mut(4) {
                    px.copy_from_slice(&bgra);
                }
            }
            CVPixelBufferUnlockBaseAddress(raw, 0);
            neardesk_capture::MacPixelBuffer::from_owned_raw(raw).expect("non-null")
        }
    }

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "CVPixelBufferGetBaseAddress"]
        fn cv_base_address(pixel_buffer: CVPixelBufferRef) -> *mut c_void;
        #[link_name = "CVPixelBufferGetBytesPerRow"]
        fn cv_bytes_per_row(pixel_buffer: CVPixelBufferRef) -> usize;
    }

    #[test]
    fn pixel_transfer_bgra_to_420v_uses_bt709_studio_range() {
        let transfer = PixelTransferSession::new().expect("创建 VTPixelTransferSession 失败");
        let w = 64u32;
        let h = 64u32;

        let make_dst = || -> OwnedCf {
            let attrs = create_mutable_dict(1).expect("attrs");
            let empty_io = create_mutable_dict(0).expect("empty_io");
            unsafe {
                CFDictionarySetValue(
                    attrs.as_ptr().cast_mut(),
                    kCVPixelBufferIOSurfacePropertiesKey,
                    empty_io.as_ptr(),
                );
            }
            let mut raw: CVPixelBufferRef = ptr::null_mut();
            let st = unsafe {
                CVPixelBufferCreate(
                    kCFAllocatorDefault,
                    w as usize,
                    h as usize,
                    K_CV_PIXEL_FORMAT_420V,
                    attrs.as_ptr(),
                    &raw mut raw,
                )
            };
            assert_eq!(st, 0);
            unsafe { attach_srgb_bt709_color_attachments(raw) };
            unsafe { OwnedCf::from_create(raw.cast()) }.expect("dst")
        };

        let sample_center = |bgra: [u8; 4]| -> (u8, u8, u8) {
            let src = create_test_bgra_iosurface(w, h, bgra);
            let dst = make_dst();
            transfer
                .transfer(src.as_ptr(), dst.as_ptr().cast_mut())
                .expect("VTPixelTransferSessionTransferImage 应成功");
            let dst_ptr = dst.as_ptr().cast_mut();
            unsafe {
                assert_eq!(CVPixelBufferLockBaseAddress(dst_ptr, 1), 0);
                let y_ptr = CVPixelBufferGetBaseAddressOfPlane(dst_ptr, 0) as *const u8;
                let y_stride = CVPixelBufferGetBytesPerRowOfPlane(dst_ptr, 0);
                let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(dst_ptr, 1) as *const u8;
                let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(dst_ptr, 1);
                let y = *y_ptr.add(32 * y_stride + 32);
                let u = *uv_ptr.add(16 * uv_stride + 32);
                let v = *uv_ptr.add(16 * uv_stride + 33);
                CVPixelBufferUnlockBaseAddress(dst_ptr, 1);
                (y, u, v)
            }
        };

        // 黑场：(0,0,0) -> BT.709 limited Y=16, U=128, V=128
        let (yb, ub, vb) = sample_center([0, 0, 0, 255]);
        assert!((15..=17).contains(&yb), "黑场应为 studio-swing Y≈16，实际 {yb}");
        assert!((126..=130).contains(&ub) && (126..=130).contains(&vb));

        // 白场：(255,255,255) -> BT.709 limited Y=235, U=128, V=128
        let (yw, uw, vw) = sample_center([255, 255, 255, 255]);
        assert!((234..=236).contains(&yw), "白场应为 studio-swing Y≈235，实际 {yw}");
        assert!((126..=130).contains(&uw) && (126..=130).contains(&vw));

        // 纯红 BGRA=(0,0,255,255) -> BT.709 Y≈63, U≈102, V≈240（与 BT.601 Y≈81 明显区分）
        let (yr, ur, vr) = sample_center([0, 0, 255, 255]);
        assert!((58..=68).contains(&yr), "纯红应走 BT.709 矩阵 Y≈63，实际 {yr}");
        assert!((97..=107).contains(&ur), "纯红 BT.709 U≈102，实际 {ur}");
        assert!((235..=245).contains(&vr), "纯红 BT.709 V≈240，实际 {vr}");
    }

    #[test]
    fn encodes_zero_copy_mac_pixel_buffer_with_scaling() {
        let mut enc = VideoToolboxEncoder::try_new(EncoderConfig {
            fps: 60,
            max_width: 320,
            bitrate_kbps: 8_000,
            ..Default::default()
        })
        .expect("macOS 应支持原生 VideoToolbox 编码");

        let native = create_test_bgra_iosurface(640, 400, [40, 120, 220, 255]);
        let frame = RawFrame::new_mac_pixel_buffer(640, 400, native, 0);
        assert!(frame.rgba.is_empty(), "零拷贝帧不应分配 CPU Vec<u8>");
        assert!(frame.has_pixels());

        let out = enc
            .encode(&frame, true)
            .unwrap()
            .expect("零拷贝 MacPixelBuffer 首帧应输出关键帧");
        assert!(out.keyframe);
        assert_eq!((out.width, out.height), (320, 200));
        assert!(has_nalu_type(&out.data, 7));
        assert!(has_nalu_type(&out.data, 8));
        assert!(has_nalu_type(&out.data, 5));

        // 同时验证软件 JPEG 兜底编码器也能按需读回零拷贝 MacPixelBuffer。
        let mut jpeg = crate::JpegFrameEncoder::new(EncoderConfig {
            max_width: 320,
            ..Default::default()
        });
        let jpeg_out = jpeg.encode(&frame, true).unwrap().expect("JPEG 应正常编码");
        assert_eq!((jpeg_out.width, jpeg_out.height), (320, 200));
        assert_eq!(&jpeg_out.data[..2], &[0xFF, 0xD8]);
    }
}
