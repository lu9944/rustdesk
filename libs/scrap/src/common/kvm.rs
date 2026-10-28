//! KVM 采集源：USB HDMI 采集卡（UVC / MJPG）→ RGBA 帧。
//!
//! 与 `camera.rs` 的区别：不经过 nokhwa，直接用 GStreamer 管线，
//! 可以稳定跑 1080p60（MJPG 解码），并且**不需要 X11 / 桌面会话**。
//!
//! 参数来自环境变量（由主程序在 KVM 模式下从 RustDesk options 写入）：
//! - `VC_KVM=1`           启用
//! - `VC_KVM_DEVICE`      采集设备，默认 `/dev/video0`
//! - `VC_KVM_WIDTH/HEIGHT/FPS` 目标分辨率与帧率，默认 1920x1080@60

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvmConfig {
    pub device: String,
    pub width: usize,
    pub height: usize,
    pub fps: usize,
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
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(default)
        };
        Some(Self {
            device: std::env::var("VC_KVM_DEVICE")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "/dev/video0".to_owned()),
            width: num("VC_KVM_WIDTH", 1920),
            height: num("VC_KVM_HEIGHT", 1080),
            fps: num("VC_KVM_FPS", 60),
        })
    }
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
        // 采集卡只在高帧率档提供 MJPG；统一走 `image/jpeg` 再解码成 RGBA。
        let desc = format!(
            "v4l2src device={device} ! image/jpeg,width={w},height={h},framerate={fps}/1 \
             ! jpegdec ! videoconvert ! video/x-raw,format=RGBA \
             ! appsink name=kvm max-buffers=1 drop=true sync=false",
            device = cfg.device,
            w = cfg.width,
            h = cfg.height,
            fps = cfg.fps,
        );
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
        let warmup = gst::ClockTime::from_seconds(5);
        if appsink.try_pull_sample(warmup).is_none() {
            log::warn!("KVM capturer: no frame within 5s of pipeline start");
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
