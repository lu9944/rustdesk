//! KVM 采集源：PCIe HDMI 采集卡（V4L2）→ RGBA 帧。
//!
//! PCIe 采集卡（AVMatrix VC12-4K / VC41 / VC42、ACASIS 4K/1080p/AHD 等）由
//! `hwsvideo` 驱动暴露为标准 V4L2 节点，像素格式为 YUYV 4:2:2。这里直接用
//! GStreamer 管线取帧，不需要 X11 / Wayland 桌面会话：
//!
//! `v4l2src → capsfilter → capssetter(Full Range) → videoconvert(RGBA) → appsink`
//!
//! PCIe 驱动会按请求的宽高在 CPU 上缩放，因此默认仍取 1080p；帧率默认不写死，
//! 跟随 HDMI 输入。`VC_KVM_FORMAT` 仍可切换到 `mjpg` 等格式（兼容旧 USB 采集卡）。
//!
//! 参数来自环境变量（由主程序在 KVM 模式下从 RustDesk options 写入）：
//! - `VC_KVM=1`            启用
//! - `VC_KVM_DEVICE`       采集设备；留空/`auto` 时自动扫描 V4L2 节点
//! - `VC_KVM_WIDTH/HEIGHT` 目标分辨率，默认 1920x1080
//! - `VC_KVM_FPS`          目标帧率，0/未设置 = 跟随输入
//! - `VC_KVM_FORMAT`       像素格式；留空/`auto` 时按设备类型依次尝试（PCIe 先 YUYV，USB 先 MJPG）
//! - `VC_KVM_FULL_RANGE`   1 = 按 Full Range 重新标记（PCIe 卡默认输出全范围）

use std::{
    io,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSink;
use hbb_common::log;

use crate::{Frame, PixelBuffer, Pixfmt, TraitCapturer};

/// 采集卡实际输出帧的宽高，供 CH9329 绝对坐标映射使用。
/// 只在帧尺寸变化时更新；未收到第一帧前为 0。
static FRAME_WIDTH: AtomicUsize = AtomicUsize::new(0);
static FRAME_HEIGHT: AtomicUsize = AtomicUsize::new(0);

/// 当前采集帧尺寸；未就绪时返回 None。
pub fn frame_size() -> Option<(usize, usize)> {
    let w = FRAME_WIDTH.load(Ordering::Relaxed);
    let h = FRAME_HEIGHT.load(Ordering::Relaxed);
    if w > 0 && h > 0 {
        Some((w, h))
    } else {
        None
    }
}

/// 采集卡支持的像素格式。PCIe 卡（hwsvideo）固定输出 YUYV。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvmFormat {
    Yuyv,
    Uyvy,
    Nv12,
    Nv21,
    I420,
    Mjpeg,
}

impl KvmFormat {
    fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "uyvy" => Self::Uyvy,
            "nv12" => Self::Nv12,
            "nv21" => Self::Nv21,
            "i420" | "yu12" => Self::I420,
            "mjpg" | "mjpeg" | "jpeg" => Self::Mjpeg,
            _ => Self::Yuyv,
        }
    }

    /// GStreamer 的原始格式名；`None` 表示需要先经过 `jpegdec`。
    fn gst_raw_format(self) -> Option<&'static str> {
        match self {
            Self::Yuyv => Some("YUY2"),
            Self::Uyvy => Some("UYVY"),
            Self::Nv12 => Some("NV12"),
            Self::Nv21 => Some("NV21"),
            Self::I420 => Some("I420"),
            Self::Mjpeg => None,
        }
    }

    fn is_mjpeg(self) -> bool {
        self == Self::Mjpeg
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvmConfig {
    pub device: String,
    pub width: usize,
    pub height: usize,
    /// 0 = 不限制，跟随 HDMI 输入
    pub fps: usize,
    pub format: KvmFormat,
    /// `VC_KVM_FORMAT` 留空/`auto`：按设备类型依次尝试，直到有一路出帧
    pub auto_format: bool,
    /// PCIe 采集卡输出 Full Range，v4l2src 却标成 Limited Range，
    /// 需要用 capssetter 重新标记，否则 videoconvert 会做一次错误的范围扩张。
    pub full_range: bool,
}

impl KvmConfig {
    /// 仅当 `VC_KVM=1` 时返回配置，其余参数可覆盖。
    pub fn from_env() -> Option<Self> {
        if std::env::var("VC_KVM").ok().as_deref() != Some("1") {
            return None;
        }
        let num = |key: &str, default: usize| {
            std::env::var(key)
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(default)
        };
        let fps = std::env::var("VC_KVM_FPS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(0);
        let device = std::env::var("VC_KVM_DEVICE")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("auto"))
            .or_else(detect_capture_device)
            .unwrap_or_else(|| "/dev/video0".to_owned());
        let format = std::env::var("VC_KVM_FORMAT").unwrap_or_default();
        let auto_format = matches!(format.trim().to_ascii_lowercase().as_str(), "" | "auto");
        Some(Self {
            device,
            width: num("VC_KVM_WIDTH", 1920),
            height: num("VC_KVM_HEIGHT", 1080),
            fps,
            format: KvmFormat::parse(&format),
            auto_format,
            full_range: std::env::var("VC_KVM_FULL_RANGE")
                .ok()
                .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
                .unwrap_or(true),
        })
    }

    /// 自动模式返回尝试顺序；显式配置时只试用户指定的格式。
    fn candidate_formats(&self) -> Vec<KvmFormat> {
        if !self.auto_format {
            return vec![self.format];
        }
        format_candidates(is_usb_device(&self.device))
    }
}

/// 扫描 `/sys/class/video4linux`，优先选择采集卡节点（PCIe / USB），跳过普通摄像头。
pub fn detect_capture_device() -> Option<String> {
    let mut best: Option<(u8, usize, String)> = None;
    for entry in std::fs::read_dir("/sys/class/video4linux").ok()?.flatten() {
        let node = entry.file_name().to_string_lossy().to_string();
        let Some(index) = node
            .strip_prefix("video")
            .and_then(|s| s.parse::<usize>().ok())
        else {
            continue;
        };
        let path = format!("/dev/{node}");
        if !std::path::Path::new(&path).exists() {
            continue;
        }
        let name = std::fs::read_to_string(entry.path().join("name"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let score =
            if name.contains("hwsvideo") || name.contains("huhd") || name.contains("avmatrix") {
                100
            } else if name.contains("capture") || name.contains("hdmi") {
                80
            } else if name.contains("uvc")
                || name.contains("usb video")
                || name.contains("usb3")
                || name.contains("av to usb")
            {
                60
            } else if name.contains("webcam")
                || name.contains("integrated camera")
                || name.contains("camera")
            {
                10
            } else {
                30
            };
        if best
            .as_ref()
            .map_or(true, |(s, i, _)| score > *s || (score == *s && index < *i))
        {
            best = Some((score, index, path));
        }
    }
    best.map(|(_, _, path)| path)
}

/// 读取 V4L2 节点在 sysfs 里的设备名（读不到时返回空串）。
pub fn device_name(device: &str) -> String {
    let node = device.rsplit('/').next().unwrap_or(device);
    std::fs::read_to_string(format!("/sys/class/video4linux/{node}/name"))
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// USB 采集卡通常用 MJPG，PCIe 卡（hwsvideo）用 YUYV。
pub fn is_usb_device(device: &str) -> bool {
    let name = device_name(device).to_ascii_lowercase();
    name.contains("usb") || name.contains("uvc")
}

/// 自动模式下的格式尝试顺序。
fn format_candidates(usb: bool) -> Vec<KvmFormat> {
    let mut formats = if usb {
        vec![KvmFormat::Mjpeg, KvmFormat::Yuyv]
    } else {
        vec![KvmFormat::Yuyv, KvmFormat::Mjpeg]
    };
    for format in [
        KvmFormat::Uyvy,
        KvmFormat::Nv12,
        KvmFormat::Nv21,
        KvmFormat::I420,
    ] {
        if !formats.contains(&format) {
            formats.push(format);
        }
    }
    formats
}

/// 拼出 GStreamer 管线描述。单独成函数，便于对格式/范围/帧率分支做测试。
fn pipeline_description(cfg: &KvmConfig, format: KvmFormat, capssetter: bool) -> String {
    let mut desc = format!("v4l2src device={}", cfg.device);
    let mut src_caps = match format.gst_raw_format() {
        Some(format) => format!("video/x-raw,format={format}"),
        None => "image/jpeg".to_owned(),
    };
    src_caps.push_str(&format!(",width={},height={}", cfg.width, cfg.height));
    if cfg.fps > 0 {
        src_caps.push_str(&format!(",framerate={}/1", cfg.fps));
    }
    desc.push_str(&format!(" ! {src_caps}"));
    if format.is_mjpeg() {
        desc.push_str(" ! jpegdec");
    }
    if cfg.full_range && capssetter {
        desc.push_str(" ! capssetter caps=video/x-raw,colorimetry=2:3:5:1");
    }
    desc.push_str(" ! videoconvert ! video/x-raw,format=RGBA");
    desc.push_str(" ! appsink name=kvm max-buffers=1 drop=true sync=false");
    desc
}

pub struct KvmCapturer {
    pipeline: gst::Pipeline,
    appsink: AppSink,
    width: usize,
    height: usize,
    data: Vec<u8>,
    last_data: Vec<u8>,
}

impl KvmCapturer {
    pub fn new(cfg: &KvmConfig) -> io::Result<Self> {
        let err = |msg: String| io::Error::new(io::ErrorKind::Other, msg);
        gst::init().map_err(|e| err(format!("gst init: {e}")))?;
        // `capssetter` 在 gst-plugins-bad 里；缺失时退化为不重标范围，画面仍可用。
        let has_capssetter = gst::ElementFactory::find("capssetter").is_some();
        if cfg.full_range && !has_capssetter {
            log::warn!("KVM capturer: capssetter not found, full-range relabel disabled");
        }
        let formats = cfg.candidate_formats();
        let mut errors = Vec::new();
        for format in formats {
            match Self::try_new(cfg, format, has_capssetter) {
                Ok(capturer) => {
                    if cfg.auto_format {
                        log::info!("KVM capturer: using {format:?} on {}", cfg.device);
                    }
                    return Ok(capturer);
                }
                Err(e) => {
                    log::warn!("KVM capturer: {format:?} on {} failed: {e}", cfg.device);
                    errors.push(format!("{format:?}: {e}"));
                }
            }
        }
        Err(err(format!(
            "no usable KVM capture format on {} ({})",
            cfg.device,
            errors.join("; ")
        )))
    }

    fn try_new(cfg: &KvmConfig, format: KvmFormat, has_capssetter: bool) -> io::Result<Self> {
        let err = |msg: String| io::Error::new(io::ErrorKind::Other, msg);
        let desc = pipeline_description(cfg, format, has_capssetter);
        log::info!("KVM capture pipeline: {desc}");
        let pipeline = gst::parse_launch(&desc)
            .map_err(|e| err(format!("pipeline parse: {e}")))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| err("not a pipeline".to_owned()))?;
        let appsink = pipeline
            .get_by_name("kvm")
            .ok_or_else(|| err("appsink not found".to_owned()))?
            .downcast::<AppSink>()
            .map_err(|_| err("not an appsink".to_owned()))?;
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| err(format!("set playing: {e}")))?;
        // 预热：v4l2 打开 + 首个关键帧通常需要几百毫秒，
        // 不预热的话视频服务第一次 frame() 就会超时并把服务重启（表现为黑屏）。
        // 自动模式要试多个格式，缩短单次等待，避免启动过慢。
        let warmup_ms = if cfg.auto_format { 3000 } else { 5000 };
        let warmup = gst::ClockTime::from_mseconds(warmup_ms);
        if appsink.try_pull_sample(warmup).is_none() {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(err(format!("no frame within {warmup_ms}ms")));
        }
        Ok(Self {
            pipeline,
            appsink,
            width: cfg.width,
            height: cfg.height,
            data: Vec::new(),
            last_data: Vec::new(),
        })
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }
}

impl TraitCapturer for KvmCapturer {
    fn frame<'a>(&'a mut self, timeout: Duration) -> io::Result<Frame<'a>> {
        let timeout = gst::ClockTime::from_mseconds(timeout.as_millis().max(1) as u64);
        let sample = self
            .appsink
            .try_pull_sample(timeout)
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "kvm capture timeout"))?;
        let buffer = sample
            .get_buffer()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "no buffer"))?;
        let caps = sample
            .get_caps()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "no caps"))?;
        let info = gstreamer_video::VideoInfo::from_caps(caps)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("caps: {e}")))?;
        let map = buffer
            .map_readable()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "buffer map failed"))?;
        let width = info.width() as usize;
        let height = info.height() as usize;
        if FRAME_WIDTH.load(Ordering::Relaxed) != width
            || FRAME_HEIGHT.load(Ordering::Relaxed) != height
        {
            FRAME_WIDTH.store(width, Ordering::Relaxed);
            FRAME_HEIGHT.store(height, Ordering::Relaxed);
            log::info!("KVM capture frame size: {width}x{height}");
        }
        // 驱动忽略请求的尺寸、按输入分辨率出帧时，同步修正对外的宽高。
        if width != self.width || height != self.height {
            self.width = width;
            self.height = height;
        }
        let stride = info.stride()[0] as usize;
        let row = width * 4;
        if height == 0 || stride < row {
            return Err(io::Error::new(io::ErrorKind::Other, "bad frame layout"));
        }
        self.data.clear();
        self.data.reserve(row * height);
        for y in 0..height {
            let start = y * stride;
            let end = start + row;
            if end > map.len() {
                return Err(io::Error::new(io::ErrorKind::Other, "frame truncated"));
            }
            self.data.extend_from_slice(&map[start..end]);
        }
        // 画面没变就返回 WouldBlock，和 x11/camera 采集器行为一致（省一次编码）。
        crate::would_block_if_equal(&mut self.last_data, &self.data)?;
        Ok(Frame::PixelBuffer(PixelBuffer::new(
            &self.data,
            Pixfmt::RGBA,
            width,
            height,
        )))
    }
}

impl Drop for KvmCapturer {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(format: KvmFormat) -> KvmConfig {
        KvmConfig {
            device: "/dev/video0".to_owned(),
            width: 1920,
            height: 1080,
            fps: 0,
            format,
            auto_format: false,
            full_range: true,
        }
    }

    #[test]
    fn parses_formats() {
        assert_eq!(KvmFormat::parse("YUYV"), KvmFormat::Yuyv);
        assert_eq!(KvmFormat::parse(" yu12 "), KvmFormat::I420);
        assert_eq!(KvmFormat::parse("mjpg"), KvmFormat::Mjpeg);
        assert_eq!(KvmFormat::parse("unknown"), KvmFormat::Yuyv);
    }

    #[test]
    fn pcie_pipeline_uses_yuy2_without_fps_cap() {
        let cfg = config(KvmFormat::Yuyv);
        let desc = pipeline_description(&cfg, KvmFormat::Yuyv, true);
        assert!(desc.contains("format=YUY2,width=1920,height=1080"));
        assert!(!desc.contains("framerate="));
        assert!(desc.contains("capssetter caps=video/x-raw,colorimetry=2:3:5:1"));
        assert!(desc.contains("videoconvert ! video/x-raw,format=RGBA"));
    }

    #[test]
    fn mjpeg_pipeline_decodes_before_capssetter() {
        let mut cfg = config(KvmFormat::Mjpeg);
        cfg.fps = 60;
        let desc = pipeline_description(&cfg, KvmFormat::Mjpeg, true);
        assert!(desc.contains("image/jpeg,width=1920,height=1080,framerate=60/1"));
        let jpeg = desc.find("jpegdec").unwrap();
        let capsetter = desc.find("capssetter").unwrap();
        assert!(jpeg < capsetter);
    }

    #[test]
    fn limited_range_omits_capssetter() {
        let mut cfg = config(KvmFormat::Yuyv);
        cfg.full_range = false;
        let desc = pipeline_description(&cfg, KvmFormat::Yuyv, true);
        assert!(!desc.contains("capssetter"));
    }

    #[test]
    fn auto_format_prefers_device_appropriate_order() {
        // PCIe 采集卡先试 YUYV，USB 采集卡先试 MJPG
        let pcie = format_candidates(false);
        assert_eq!(pcie.first(), Some(&KvmFormat::Yuyv));
        assert_eq!(pcie.get(1), Some(&KvmFormat::Mjpeg));
        let usb = format_candidates(true);
        assert_eq!(usb.first(), Some(&KvmFormat::Mjpeg));
        assert_eq!(usb.get(1), Some(&KvmFormat::Yuyv));
        // 不重复
        let mut deduped = usb.clone();
        deduped.dedup();
        assert_eq!(deduped.len(), usb.len());
    }

    #[test]
    fn explicit_format_only_tries_once() {
        let cfg = config(KvmFormat::Mjpeg);
        assert_eq!(cfg.candidate_formats(), vec![KvmFormat::Mjpeg]);
    }

    #[test]
    fn auto_format_uses_candidates() {
        let mut cfg = config(KvmFormat::Yuyv);
        cfg.auto_format = true;
        // /dev/video0 在测试机上可能是任意设备，这里只验证会走候选列表
        assert!(cfg.candidate_formats().len() > 1);
    }
}
