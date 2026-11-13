//! CH9329 串口 HID：KVM 模式下把远端键鼠注入被控机。
//!
//! 与 `input_service` 里的 enigo 注入互斥：`VC_KVM=1` 时鼠标/键盘事件全部走这里。
//! 协议帧与被控机实测过的 video-console 实现一致（HEAD 0x57 0xAB、CMD 0x02 键盘、CMD 0x05 相对鼠标）。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use hbb_common::lazy_static::lazy_static;
use hbb_common::log;
use hbb_common::message_proto::{ControlKey, KeyEvent, MouseEvent};
use hbb_common::protobuf::EnumOrUnknown;
use serialport::SerialPort;

use crate::input::{
    MOUSE_TYPE_DOWN, MOUSE_TYPE_MASK, MOUSE_TYPE_MOVE, MOUSE_TYPE_MOVE_RELATIVE, MOUSE_TYPE_UP,
    MOUSE_TYPE_WHEEL,
};

const HEAD: [u8; 2] = [0x57, 0xAB];
const ADDR: u8 = 0x00;
const CMD_KB_GENERAL: u8 = 0x02;
const CMD_MS_REL: u8 = 0x05;
const CMD_MS_ABS: u8 = 0x04;
const ABS_MAX: f64 = 4095.0;

const MAX_REL: i32 = 10000;
const CHUNK: i32 = 120;

#[derive(Clone, Debug)]
struct SerialConfig {
    name: String,
    baud: u32,
    sensitivity: f64,
}

/// 串口写接口：生产实现写真实串口，测试实现把帧收进内存。
trait FrameSink: Send {
    fn write_frame(&mut self, frame: &[u8]) -> std::io::Result<()>;
}

struct SerialSink(Box<dyn SerialPort>);

impl FrameSink for SerialSink {
    fn write_frame(&mut self, frame: &[u8]) -> std::io::Result<()> {
        self.0.write_all(frame)
    }
}

static DEBUG_SEQ: AtomicU64 = AtomicU64::new(1);
static FLUSHER_STARTED: AtomicBool = AtomicBool::new(false);
/// 被合并掉的鼠标移动事件数 / 实际写出的事件数，用于确认合并是否生效。
static MOUSE_COALESCED: AtomicU64 = AtomicU64::new(0);
static MOUSE_FLUSHED: AtomicU64 = AtomicU64::new(0);
/// 串口帧/错误/重连计数，供 state 查询。
static SERIAL_FRAMES: AtomicU64 = AtomicU64::new(0);
static SERIAL_ERRORS: AtomicU64 = AtomicU64::new(0);
static SERIAL_RECONNECTS: AtomicU64 = AtomicU64::new(0);

lazy_static! {
    /// 待写出的鼠标移动：绝对坐标 latest-wins，相对位移累加。
    /// 按键/滚轮事件到达时先 flush，保证顺序不变。
    static ref PENDING_MOUSE: Mutex<Option<(i32, MouseEvent)>> = Mutex::new(None);
    static ref LAST_SERIAL_ERROR: Mutex<Option<String>> = Mutex::new(None);
    /// `VC_KVM_KEY_DEBUG=1`：记录每条键事件和实际发出的键盘报文。
    static ref KEY_DEBUG: bool = std::env::var("VC_KVM_KEY_DEBUG")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    /// 松开合并窗口，默认 60ms；Windows 最小重复延迟约 250ms，不能超过它。
    static ref RELEASE_MERGE_MS: u64 = std::env::var("VC_KVM_RELEASE_MERGE_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(60)
        .clamp(10, 200);
    static ref SERIAL_CFG: Mutex<Option<SerialConfig>> = Mutex::new(None);
}

fn release_merge() -> Duration {
    Duration::from_millis(*RELEASE_MERGE_MS)
}

fn debug_enabled() -> bool {
    *KEY_DEBUG
}

/// 采集卡实际帧尺寸（仅 Linux KVM 构建有）。
#[cfg(target_os = "linux")]
fn capture_size() -> Option<(usize, usize)> {
    scrap::kvm::frame_size()
}

#[cfg(not(target_os = "linux"))]
fn capture_size() -> Option<(usize, usize)> {
    None
}

/// 给日志用的紧凑报文表示（只在 debug 时调用）。
fn keys_debug(keys: &[u8; 6]) -> String {
    keys.iter()
        .filter(|k| **k != 0)
        .map(|k| format!("0x{k:02x}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

fn build_frame(cmd: u8, data: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5 + data.len());
    frame.extend_from_slice(&HEAD);
    frame.push(ADDR);
    frame.push(cmd);
    frame.push(data.len() as u8);
    frame.extend_from_slice(data);
    let sum = checksum(&frame);
    frame.push(sum);
    frame
}

pub struct Ch9329 {
    port: Option<Box<dyn FrameSink>>,
    /// 当前按下的按键（HID usage，最多 6 个，协议限制）
    keys: [u8; 6],
    /// 修饰键位图（HID: Ctrl/Shift/Alt/Gui 左右共 8 位）
    modifiers: u8,
    /// 当前按下的鼠标按键（HID 鼠标位图：左 1 / 右 2 / 中 4）。
    /// 客户端的 DOWN/UP 事件里带的是“本次变化的键”，必须自己维护按下状态，
    /// 不能把 UP 事件里的位直接当按下状态发出去。
    buttons: u8,
    /// 最近一次绝对坐标（`MOUSE_TYPE_MOVE` 转相对用）
    last_pos: Option<(i32, i32)>,
    /// 相对位移灵敏度
    sensitivity: f64,
    /// 相对位移加速系数（0 = 关闭，保持线性）
    acceleration: f64,
    /// 是否用采集卡实际帧尺寸更新绝对坐标映射（默认关闭）
    auto_resolution: bool,
    /// 被控机分辨率（绝对坐标映射用）
    width: i32,
    height: i32,
    /// 鼠标模式：true=绝对（VNC 式精确），false=相对
    absolute: bool,
    /// 最近一次绝对坐标（滚轮事件复用）
    last_abs: Option<(i32, i32)>,
    /// 最近一次移动是否为相对位移。滚轮要跟随移动模式：
    /// 相对移动后滚轮若走绝对报文，会跳到旧的 last_abs（例如屏幕最右）。
    /// 初始为 true，避免首次滚轮时还没有 last_abs 就跳到 (0,0)。
    last_move_relative: bool,
    /// 待释放的按键（Linux 客户端的自动重复是“松开+按下”成对到达，稍等再释放以合并）
    pending_release: std::collections::HashMap<u8, std::time::Instant>,
    /// 每个键本次按下的时刻：用于区分“普通点按”和“按住后的自动重复”。
    /// 少于 `HOLD_FOR_REPEAT` 的按键在松开时立即上报，不额外加合并窗口，
    /// 避免把按键时长人为延长 60ms、跨过被控机的重复延迟。
    down_at: std::collections::HashMap<u8, std::time::Instant>,
    /// 粘滞修饰键：客户端把 Ctrl/Shift 当点按发送时，让紧随其后的按键带上修饰位
    sticky_modifier: Option<(u8, std::time::Instant)>,
    /// 各修饰键按下的时刻（按位下标），用来区分“按住组合键”和“点一下修饰键”
    modifier_down: [Option<std::time::Instant>; 8],
}

/// 修饰键按下的时间短于该值才视为“点按”并保留 400ms；
/// 真正按住的组合键（Ctrl+A 等）在松开时立即上报，和物理键盘一致。
const MODIFIER_CLICK: Duration = Duration::from_millis(150);

/// 按住超过该时长后，松开才可能是自动重复的“松开+按下”对，才需要合并窗口。
/// 250ms 与被控机（Windows）的最小重复延迟对齐：短于它的点按立即释放，
/// 不会因为额外的合并窗口被目标机当成按住。
const HOLD_FOR_REPEAT: Duration = Duration::from_millis(250);

impl Default for Ch9329 {
    fn default() -> Self {
        Self::new()
    }
}

impl Ch9329 {
    pub fn new() -> Self {
        Self {
            port: None,
            keys: [0; 6],
            modifiers: 0,
            buttons: 0,
            last_pos: None,
            sensitivity: 1.0,
            acceleration: 0.0,
            auto_resolution: false,
            width: 1920,
            height: 1080,
            absolute: true,
            last_abs: None,
            last_move_relative: true,
            pending_release: Default::default(),
            down_at: Default::default(),
            sticky_modifier: None,
            modifier_down: [None; 8],
        }
    }

    pub fn is_connected(&self) -> bool {
        self.port.is_some()
    }

    pub fn connect(&mut self, name: &str, baud: u32, sensitivity: f64) -> bool {
        if self.is_connected() {
            return true;
        }
        match serialport::new(name, baud)
            .timeout(Duration::from_millis(20))
            .open()
        {
            Ok(port) => {
                self.port = Some(Box::new(SerialSink(port)));
                self.sensitivity = if sensitivity > 0.05 { sensitivity } else { 1.0 };
                self.acceleration = std::env::var("VC_KVM_ACCELERATION")
                    .ok()
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(0.0)
                    .clamp(0.0, 10.0);
                self.auto_resolution =
                    std::env::var("VC_KVM_AUTO_RESOLUTION").ok().as_deref() == Some("1");
                self.width = std::env::var("VC_KVM_WIDTH")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1920);
                self.height = std::env::var("VC_KVM_HEIGHT")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1080);
                let mode = std::env::var("VC_KVM_MOUSE").unwrap_or_else(|_| "absolute".to_owned());
                self.absolute = mode.trim().to_lowercase() != "relative";
                // 上一次进程若被强杀，芯片里可能还留着按下的键/鼠标键；
                // 打开串口后先发一帧全释放（相对位移 0，不会移动光标）。
                self.send_keyboard();
                self.send_mouse(0, 0, 0, 0);
                if !self.is_connected() {
                    log::error!("CH9329 {name}: initial release frame failed, will retry");
                    return false;
                }
                log::info!(
                    "CH9329 connected: {name} @{baud} sensitivity={} acceleration={} auto_resolution={} merge={}ms",
                    self.sensitivity,
                    self.acceleration,
                    self.auto_resolution,
                    *RELEASE_MERGE_MS
                );
                true
            }
            Err(e) => {
                log::error!("CH9329 open {name} failed: {e}");
                false
            }
        }
    }

    pub fn disconnect(&mut self) {
        self.release_all_reason("disconnect");
        self.port = None;
    }

    fn write(&mut self, frame: Vec<u8>) -> bool {
        let mut failed = None;
        if let Some(port) = self.port.as_mut() {
            match port.write_frame(&frame) {
                Ok(()) => {
                    SERIAL_FRAMES.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => failed = Some(e),
            }
        }
        if let Some(e) = failed {
            SERIAL_ERRORS.fetch_add(1, Ordering::Relaxed);
            *LAST_SERIAL_ERROR.lock().unwrap() = Some(e.to_string());
            // 写失败通常意味着 USB 串口被拔掉/复位；清空 port，交给重连线程。
            log::warn!("CH9329 write failed: {e}; marking disconnected");
            self.port = None;
            false
        } else {
            true
        }
    }

    fn send_mouse(&mut self, buttons: u8, dx: i32, dy: i32, wheel: i32) {
        let mut data = [0u8; 5];
        data[0] = 0x01;
        data[1] = buttons & 0x07;
        data[2] = dx as u8;
        data[3] = dy as u8;
        data[4] = wheel as u8;
        self.write(build_frame(CMD_MS_REL, &data));
    }

    /// 相对位移灵敏度/加速：`acceleration=0` 时保持原来的线性缩放。
    fn scaled_delta(&self, dx: i32, dy: i32) -> (i32, i32) {
        let speed = (dx as f64).hypot(dy as f64);
        let accel = if self.acceleration > 0.0 {
            1.0 + self.acceleration * (speed / 50.0).min(2.0)
        } else {
            1.0
        };
        let scale = self.sensitivity * accel;
        (
            (dx as f64 * scale).round() as i32,
            (dy as f64 * scale).round() as i32,
        )
    }

    /// 相对位移：CH9329 单帧位移是 i8，超过 ±120 分帧发送。
    pub fn mouse_rel(&mut self, buttons: u8, dx: i32, dy: i32) {
        self.buttons = buttons & 0x07;
        self.last_move_relative = true;
        let (dx, dy) = self.scaled_delta(dx, dy);
        let mut remain_x = dx.clamp(-MAX_REL, MAX_REL);
        let mut remain_y = dy.clamp(-MAX_REL, MAX_REL);
        loop {
            let step_x = remain_x.clamp(-CHUNK, CHUNK);
            let step_y = remain_y.clamp(-CHUNK, CHUNK);
            if step_x == 0 && step_y == 0 {
                break;
            }
            self.send_mouse(buttons, step_x, step_y, 0);
            remain_x -= step_x;
            remain_y -= step_y;
            if remain_x == 0 && remain_y == 0 {
                break;
            }
        }
        if dx == 0 && dy == 0 {
            // 仅按键变化时也要发一帧
            self.send_mouse(buttons, 0, 0, 0);
        }
    }

    fn update_auto_resolution(&mut self, size: Option<(usize, usize)>) {
        if !self.auto_resolution {
            return;
        }
        if let Some((width, height)) = size {
            if width > 1
                && height > 1
                && (self.width != width as i32 || self.height != height as i32)
            {
                self.width = width as i32;
                self.height = height as i32;
                log::info!("CH9329 absolute size -> {width}x{height} (auto-resolution)");
            }
        }
    }

    /// 绝对坐标报文（CMD 0x04）：0..4095 线性映射到被控机分辨率
    fn send_abs(&mut self, buttons: u8, x: i32, y: i32, wheel: i32) {
        self.update_auto_resolution(capture_size());
        let w = self.width.max(2) - 1;
        let h = self.height.max(2) - 1;
        let ax = ((x.clamp(0, w) as f64) * ABS_MAX / w as f64).round() as u16;
        let ay = ((y.clamp(0, h) as f64) * ABS_MAX / h as f64).round() as u16;
        let mut data = [0u8; 7];
        data[0] = 0x02;
        data[1] = buttons & 0x07;
        data[2..4].copy_from_slice(&ax.to_le_bytes());
        data[4..6].copy_from_slice(&ay.to_le_bytes());
        data[6] = wheel as u8;
        self.write(build_frame(CMD_MS_ABS, &data));
    }

    pub fn mouse_abs(&mut self, buttons: u8, x: i32, y: i32) {
        self.buttons = buttons & 0x07;
        self.last_abs = Some((x, y));
        self.last_move_relative = false;
        if self.absolute {
            self.send_abs(buttons, x, y, 0);
        } else {
            // mouse_abs_to_rel 内部会调用 mouse_rel，届时会重新标记为相对模式。
            self.mouse_abs_to_rel(buttons, x, y);
        }
    }

    pub fn mouse_wheel(&mut self, buttons: u8, delta: i32) {
        self.buttons = buttons & 0x07;
        // 只有“绝对模式 + 最近一次确实是绝对移动”时才复用 last_abs；
        // 相对模式或最近一次是相对移动时，滚轮必须走相对报文，否则会跳到
        // 旧的绝对坐标（典型现象：滚轮一滚鼠标飞到屏幕最右）。
        if self.absolute && !self.last_move_relative {
            let (x, y) = self.last_abs.unwrap_or((0, 0));
            self.send_abs(buttons, x, y, delta.clamp(-CHUNK, CHUNK));
            return;
        }
        let mut remain = delta.clamp(-CHUNK * 4, CHUNK * 4);
        while remain != 0 {
            let step = remain.clamp(-CHUNK, CHUNK);
            self.send_mouse(buttons, 0, 0, step);
            remain -= step;
        }
    }

    /// 绝对坐标（客户端没开相对模式时）：按与上一次位置的差值转相对。
    pub fn mouse_abs_to_rel(&mut self, buttons: u8, x: i32, y: i32) {
        let (dx, dy) = match self.last_pos {
            Some((lx, ly)) => (x - lx, y - ly),
            None => (0, 0),
        };
        self.last_pos = Some((x, y));
        self.mouse_rel(buttons, dx, dy);
    }

    fn send_keyboard(&mut self) {
        let mut data = [0u8; 8];
        data[0] = self.modifiers;
        data[1] = 0x00;
        data[2..8].copy_from_slice(&self.keys);
        self.write(build_frame(CMD_KB_GENERAL, &data));
        if debug_enabled() {
            log::info!(
                "KVM kb frame: mods=0x{:02x} keys=[{}] connected={}",
                self.modifiers,
                keys_debug(&self.keys),
                self.is_connected()
            );
        }
    }

    /// 键盘三态：`down` = 按下，`press` = 客户端自动重复（一次“点击”），其余 = 松开。
    ///
    /// 按住时直接把键放进报文，让被控机自己做自动重复。松开时：
    /// - 短按（< `HOLD_FOR_REPEAT`）立即上报，不额外延长按键；
    /// - 长按后的松开才进合并窗口，用来吸收 X11 自动重复的“松开+按下”对。
    /// 这样普通点按不会被 60ms 窗口推过被控机的重复延迟，长按又能保持连续。
    pub fn key(&mut self, usage: u8, down: bool, press: bool, modifiers: u8) {
        let seq = if debug_enabled() {
            DEBUG_SEQ.fetch_add(1, Ordering::Relaxed)
        } else {
            0
        };
        if debug_enabled() {
            log::info!(
                "KVM key evt #{seq}: usage=0x{usage:02x} down={down} press={press} mods=0x{modifiers:02x} keys=[{}] pending={:?}",
                keys_debug(&self.keys),
                self.pending_release.keys().collect::<Vec<_>>()
            );
        }
        let was = self.keys;
        let had = was.contains(&usage);
        let now = std::time::Instant::now();
        if down {
            self.pending_release.remove(&usage);
            if !had {
                self.down_at.insert(usage, now);
                if let Some(slot) = self.keys.iter_mut().find(|k| **k == 0) {
                    *slot = usage;
                }
            }
        } else if press {
            // 客户端自己发的重复事件：键还按着就什么都不用做（被控机会重复），
            // 没收到按下时（点按/移动端点键盘）则补一次完整点击。
            if had {
                if debug_enabled() {
                    log::info!("KVM key evt #{seq}: repeat ignored, key already held");
                }
                return;
            }
            self.down_at.remove(&usage);
            if let Some(slot) = self.keys.iter_mut().find(|k| **k == 0) {
                *slot = usage;
            }
            self.modifiers = modifiers;
            self.send_keyboard();
            for slot in self.keys.iter_mut() {
                if *slot == usage {
                    *slot = 0;
                }
            }
            self.send_keyboard();
            if debug_enabled() {
                log::info!("KVM key evt #{seq}: press-only -> synthesized click");
            }
            return;
        } else {
            // 松开：短按立即释放；只有按住超过 HOLD_FOR_REPEAT 的键，
            // 才需要合并窗口来吸收客户端自动重复的“松开+按下”对。
            if had {
                let held = self
                    .down_at
                    .remove(&usage)
                    .map(|t| now.duration_since(t))
                    .unwrap_or(Duration::MAX);
                self.modifiers = modifiers;
                if held >= HOLD_FOR_REPEAT {
                    self.pending_release.insert(usage, now);
                    if debug_enabled() {
                        log::info!(
                            "KVM key evt #{seq}: deferred release (held {}ms, merge window)",
                            held.as_millis()
                        );
                    }
                } else {
                    for slot in self.keys.iter_mut() {
                        if *slot == usage {
                            *slot = 0;
                        }
                    }
                    self.send_keyboard();
                    if debug_enabled() {
                        log::info!(
                            "KVM key evt #{seq}: immediate release (tap, held {}ms)",
                            held.as_millis()
                        );
                    }
                }
            } else if debug_enabled() {
                log::info!("KVM key evt #{seq}: release ignored, key not held");
            }
            return;
        }
        if self.modifiers != modifiers || was != self.keys {
            self.modifiers = modifiers;
            self.send_keyboard();
        }
    }

    /// 释放超过合并窗口的按键；同时清理超时的粘滞修饰键
    pub fn flush_pending(&mut self) {
        let now = std::time::Instant::now();
        if let Some((bit, at)) = self.sticky_modifier {
            if now.duration_since(at) >= Duration::from_millis(400) {
                self.modifiers &= !bit;
                self.sticky_modifier = None;
                self.send_keyboard();
            }
        }
        if self.pending_release.is_empty() {
            return;
        }
        let mut released = Vec::new();
        self.pending_release.retain(|usage, at| {
            if now.duration_since(*at) < release_merge() {
                return true;
            }
            self.down_at.remove(usage);
            for slot in self.keys.iter_mut() {
                if *slot == *usage {
                    *slot = 0;
                }
            }
            released.push(*usage);
            false
        });
        if !released.is_empty() {
            if debug_enabled() {
                log::info!(
                    "KVM key merge timeout: released [{}] keys=[{}]",
                    released
                        .iter()
                        .map(|u| format!("0x{u:02x}"))
                        .collect::<Vec<_>>()
                        .join(","),
                    keys_debug(&self.keys)
                );
            }
            self.send_keyboard();
        }
    }

    /// 修饰键按下/松开。
    ///
    /// 真按住过的组合键（Ctrl+A 等）松开时立即上报，和物理键盘一致；
    /// 只有在很短时间内“点一下”的修饰键才保留 400ms，供紧随其后的按键使用
    /// （移动端把 Shift/Ctrl 当点按发送的场景）。
    fn modifier(&mut self, bit: u8, down: bool, up: bool) {
        let idx = bit.trailing_zeros() as usize;
        if down {
            // 上一个“点按”的修饰键还没被用上就被新的修饰键取代：先回收它的位
            if let Some((prev, _)) = self.sticky_modifier.take() {
                self.modifiers &= !prev;
            }
            self.modifiers |= bit;
            self.modifier_down[idx] = Some(std::time::Instant::now());
            self.send_keyboard();
        } else if up {
            let held = self.modifier_down[idx]
                .take()
                .map(|t| t.elapsed())
                .unwrap_or(Duration::MAX);
            if held < MODIFIER_CLICK {
                self.sticky_modifier = Some((bit, std::time::Instant::now()));
            } else {
                self.modifiers &= !bit;
                self.send_keyboard();
            }
        }
    }

    fn set_buttons(&mut self, down: bool, changed: u8) {
        if down {
            self.buttons |= changed;
        } else {
            self.buttons &= !changed;
        }
    }

    /// 文本输入：只展开 ASCII 可打印字符，非 ASCII 跳过。
    /// 每个字符按一下 + 立即释放，再恢复 base 修饰位，避免 Shift 粘住。
    fn type_text(&mut self, text: &str, base_mods: u8) {
        let mut typed = 0usize;
        let mut skipped = 0usize;
        for c in text.chars() {
            let Some((usage, shift)) = ascii_usage(c) else {
                skipped += 1;
                continue;
            };
            let mods = base_mods | if shift { 0x02 } else { 0 };
            self.key(usage, true, false, mods);
            self.release_now(usage);
            self.set_mods(base_mods);
            typed += 1;
            std::thread::sleep(Duration::from_millis(12));
        }
        log::info!("KVM text: typed {typed}, skipped {skipped}");
    }

    /// 独立组合键：先清掉当前按键状态，再按 mods + usage 点一下。
    /// 用于 Ctrl+Alt+Del、Win+L 这类需要精确修饰位图的操作。
    fn send_combo(&mut self, mods: u8, usage: u8) {
        self.keys = [0; 6];
        self.modifiers = mods;
        self.pending_release.clear();
        self.down_at.clear();
        self.sticky_modifier = None;
        self.modifier_down = [None; 8];
        self.keys[0] = usage;
        if debug_enabled() {
            log::info!("KVM combo: mods=0x{mods:02x} usage=0x{usage:02x}");
        }
        self.send_keyboard();
        self.keys = [0; 6];
        self.modifiers = 0;
        self.send_keyboard();
    }

    pub fn release_all(&mut self) {
        self.release_all_reason("unspecified");
    }

    /// 释放所有键/修饰键/鼠标键。`reason` 只用于日志，方便定位“谁把键放掉了”。
    pub fn release_all_reason(&mut self, reason: &str) {
        // 断开/抢占时丢掉还没写出的移动，避免释放后光标又被带一下。
        PENDING_MOUSE.lock().unwrap().take();
        if debug_enabled() || reason != "unspecified" {
            log::info!(
                "KVM release_all: reason={reason} keys=[{}] mods=0x{:02x} buttons=0x{:02x}",
                keys_debug(&self.keys),
                self.modifiers,
                self.buttons
            );
        }
        self.keys = [0; 6];
        self.modifiers = 0;
        self.pending_release.clear();
        self.down_at.clear();
        self.sticky_modifier = None;
        self.modifier_down = [None; 8];
        self.send_keyboard();
        // 鼠标按键也要显式抬起，否则断线时正在拖拽/按住的状态会留在被控机上
        if self.buttons != 0 {
            self.buttons = 0;
            match self.last_abs {
                Some((x, y)) => self.send_abs(0, x, y, 0),
                None => self.send_mouse(0, 0, 0, 0),
            }
        }
    }

    // ─── 供本机脚本注入用（hid_api）──────────────────

    /// 当前修饰键位图
    pub fn mods(&self) -> u8 {
        self.modifiers
    }

    /// 直接设置修饰键位图并上报（跳过远程路径里的粘滞/点按逻辑）
    pub fn set_mods(&mut self, bits: u8) {
        if self.modifiers != bits {
            self.modifiers = bits;
            self.send_keyboard();
        }
    }

    /// 立即松开某个键，不等合并窗口 —— 外部注入的“点按”用它，
    /// 否则每个字符都要多等一个合并窗口。
    pub fn release_now(&mut self, usage: u8) {
        self.pending_release.remove(&usage);
        self.down_at.remove(&usage);
        let mut changed = false;
        for slot in self.keys.iter_mut() {
            if *slot == usage {
                *slot = 0;
                changed = true;
            }
        }
        if changed {
            self.send_keyboard();
        }
    }

    /// (串口是否已连上, 修饰键, 按键, 鼠标按键)
    pub fn state_bits(&self) -> (bool, u8, [u8; 6], u8) {
        (self.is_connected(), self.modifiers, self.keys, self.buttons)
    }
}

lazy_static! {
    pub static ref CH9329: Mutex<Ch9329> = Mutex::new(Ch9329::new());
}

/// 远程输入前的租约判定（只有 Linux 的 KVM 模式才有 hid_api）
#[cfg(target_os = "linux")]
fn lease_ok(conn_id: i32) -> bool {
    crate::server::hid_api::on_remote_input(conn_id)
}

#[cfg(not(target_os = "linux"))]
fn lease_ok(_conn_id: i32) -> bool {
    true
}

/// 启动本机注入接口（非 Linux 平台是空实现）
#[cfg(target_os = "linux")]
fn start_hid_api() {
    crate::server::hid_api::start();
}

#[cfg(not(target_os = "linux"))]
fn start_hid_api() {}

/// 5ms 定时器：写出合并后的鼠标移动，并处理松开合并窗口和粘滞修饰键超时。
fn start_flusher() {
    if FLUSHER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| loop {
        std::thread::sleep(Duration::from_millis(5));
        {
            if let Ok(mut ch) = CH9329.try_lock() {
                if ch.is_connected() {
                    ch.flush_pending();
                }
            }
        }
        flush_pending_mouse();
    });
}

/// 串口断开/启动时未插入时的后台重连。
fn start_reconnect_loop() {
    std::thread::spawn(|| {
        let mut next_log = std::time::Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs(2));
            let cfg = SERIAL_CFG.lock().unwrap().clone();
            let Some(cfg) = cfg else {
                continue;
            };
            let mut ch = CH9329.lock().unwrap();
            if ch.is_connected() {
                continue;
            }
            let ok = ch.connect(&cfg.name, cfg.baud, cfg.sensitivity);
            if ok {
                SERIAL_RECONNECTS.fetch_add(1, Ordering::Relaxed);
            }
            if !ok && std::time::Instant::now() >= next_log {
                log::warn!("CH9329 {} still unavailable; retrying every 2s", cfg.name);
                next_log = std::time::Instant::now() + Duration::from_secs(30);
            }
        }
    });
}

/// 启动时按 KVM 配置连接串口（`VC_KVM_SERIAL` / `VC_KVM_BAUD`）
pub fn init_from_env() {
    if !crate::common::kvm_mode() {
        return;
    }
    // 即使串口没打开也要起接口：脚本能通过它查到状态。
    start_hid_api();
    start_flusher();
    let name = std::env::var("VC_KVM_SERIAL").unwrap_or_default();
    if name.trim().is_empty() {
        log::warn!("KVM: no kvm-serial configured, CH9329 disabled");
        return;
    }
    let baud = std::env::var("VC_KVM_BAUD")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(115200);
    let sensitivity = std::env::var("VC_KVM_SENSITIVITY")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(1.0);
    let cfg = SerialConfig {
        name: name.trim().to_owned(),
        baud,
        sensitivity,
    };
    *SERIAL_CFG.lock().unwrap() = Some(cfg.clone());
    let connected = CH9329
        .lock()
        .unwrap()
        .connect(&cfg.name, cfg.baud, cfg.sensitivity);
    if !connected {
        log::warn!(
            "CH9329 {} not ready at startup; background reconnect enabled",
            cfg.name
        );
    }
    start_reconnect_loop();
}

/// X11 keycode（evdev + 8）→ 动作
enum KeyAction {
    Usage(u8),
    Modifier(u8),
}

/// 标准 105 键盘：X11 keycode = evdev + 8，按 evdev 表映射到 HID usage。
fn x11_keycode(kc: u32) -> Option<KeyAction> {
    use KeyAction::*;
    let evdev = kc.checked_sub(8)? as u8;
    if let Some(bit) = MATCH_MODIFIER.get(&evdev) {
        return Some(Modifier(*bit));
    }
    MATCH_USAGE.get(&evdev).map(|u| Usage(*u))
}

lazy_static! {
    static ref MATCH_USAGE: std::collections::HashMap<u8, u8> = {
        let mut m = std::collections::HashMap::new();
        m.insert(1, 41);
        m.insert(2, 30);
        m.insert(3, 31);
        m.insert(4, 32);
        m.insert(5, 33);
        m.insert(6, 34);
        m.insert(7, 35);
        m.insert(8, 36);
        m.insert(9, 37);
        m.insert(10, 38);
        m.insert(11, 39);
        m.insert(12, 45);
        m.insert(13, 46);
        m.insert(14, 42);
        m.insert(15, 43);
        m.insert(16, 20);
        m.insert(17, 26);
        m.insert(18, 8);
        m.insert(19, 21);
        m.insert(20, 23);
        m.insert(21, 28);
        m.insert(22, 24);
        m.insert(23, 12);
        m.insert(24, 18);
        m.insert(25, 19);
        m.insert(26, 47);
        m.insert(27, 48);
        m.insert(28, 40);
        m.insert(30, 4);
        m.insert(31, 22);
        m.insert(32, 7);
        m.insert(33, 9);
        m.insert(34, 10);
        m.insert(35, 11);
        m.insert(36, 13);
        m.insert(37, 14);
        m.insert(38, 15);
        m.insert(39, 51);
        m.insert(40, 52);
        m.insert(41, 53);
        m.insert(43, 49);
        m.insert(44, 29);
        m.insert(45, 27);
        m.insert(46, 6);
        m.insert(47, 25);
        m.insert(48, 5);
        m.insert(49, 17);
        m.insert(50, 16);
        m.insert(51, 54);
        m.insert(52, 55);
        m.insert(53, 56);
        m.insert(55, 85);
        m.insert(57, 44);
        m.insert(58, 57);
        m.insert(59, 58);
        m.insert(60, 59);
        m.insert(61, 60);
        m.insert(62, 61);
        m.insert(63, 62);
        m.insert(64, 63);
        m.insert(65, 64);
        m.insert(66, 65);
        m.insert(67, 66);
        m.insert(68, 67);
        m.insert(69, 83);
        m.insert(70, 71);
        m.insert(71, 95);
        m.insert(72, 96);
        m.insert(73, 97);
        m.insert(74, 86);
        m.insert(75, 92);
        m.insert(76, 93);
        m.insert(77, 94);
        m.insert(78, 87);
        m.insert(79, 89);
        m.insert(80, 90);
        m.insert(81, 91);
        m.insert(82, 98);
        m.insert(83, 99);
        m.insert(86, 100);
        m.insert(87, 68);
        m.insert(88, 69);
        m.insert(96, 88);
        m.insert(98, 84);
        m.insert(99, 70);
        m.insert(102, 74);
        m.insert(103, 82);
        m.insert(104, 75);
        m.insert(105, 80);
        m.insert(106, 79);
        m.insert(107, 77);
        m.insert(108, 81);
        m.insert(109, 78);
        m.insert(110, 73);
        m.insert(111, 76);
        m.insert(119, 72);
        m.insert(127, 101);
        // 媒体键
        m.insert(113, 0x7F); // Mute
        m.insert(114, 0x81); // VolumeDown
        m.insert(115, 0x80); // VolumeUp
        m.insert(163, 0xB5); // NextSong
        m.insert(164, 0xCD); // PlayPause
        m.insert(165, 0xB6); // PreviousSong
        m.insert(166, 0xB7); // Stop
        // 国际键
        m.insert(90, 0x88); // Katakana
        m.insert(91, 0x88); // Hiragana
        m.insert(92, 0x8A); // Henkan
        m.insert(94, 0x8B); // Muhenkan
        m.insert(122, 0x90); // Hangeul
        m.insert(123, 0x91); // Hanja
        // F13–F24
        for (evdev, usage) in (183u8..=194).zip(0x68u8..=0x73) {
            m.insert(evdev, usage);
        }
        m
    };
    static ref MATCH_MODIFIER: std::collections::HashMap<u8, u8> = {
        let mut m = std::collections::HashMap::new();
        m.insert(29, 1);
        m.insert(42, 2);
        m.insert(54, 32);
        m.insert(56, 4);
        m.insert(97, 16);
        m.insert(100, 64);
        m.insert(125, 8);
        m.insert(126, 128);
        m
    };
}

/// 修饰键位图（HID）
fn modifier_bits(modifiers: &[EnumOrUnknown<ControlKey>]) -> u8 {
    let mut bits = 0u8;
    for m in modifiers {
        match m.enum_value_or_default() {
            ControlKey::Control => bits |= 0x01,
            ControlKey::Shift => bits |= 0x02,
            ControlKey::Alt | ControlKey::Option => bits |= 0x04,
            ControlKey::Meta => bits |= 0x08,
            ControlKey::RControl => bits |= 0x10,
            ControlKey::RShift => bits |= 0x20,
            ControlKey::RAlt => bits |= 0x40,
            ControlKey::RWin => bits |= 0x80,
            _ => {}
        }
    }
    bits
}

/// ControlKey 里的修饰键 → HID 修饰位图；非修饰键返回 None。
/// 修饰键必须走 `modifier()`，不能当普通 usage 放进 keys 数组。
fn control_key_modifier(key: ControlKey) -> Option<u8> {
    Some(match key {
        ControlKey::Control => 0x01,
        ControlKey::Shift => 0x02,
        ControlKey::Alt | ControlKey::Option => 0x04,
        ControlKey::Meta => 0x08,
        ControlKey::RControl => 0x10,
        ControlKey::RShift => 0x20,
        ControlKey::RAlt => 0x40,
        ControlKey::RWin => 0x80,
        _ => return None,
    })
}

/// ControlKey → HID usage
fn control_key_usage(key: ControlKey) -> Option<u8> {
    Some(match key {
        ControlKey::Alt | ControlKey::Option => 0xE2,
        ControlKey::Control => 0xE0,
        ControlKey::Shift => 0xE1,
        ControlKey::Meta => 0xE3,
        ControlKey::RShift => 0xE5,
        ControlKey::RControl => 0xE4,
        ControlKey::RAlt => 0xE6,
        ControlKey::Backspace => 0x2A,
        ControlKey::CapsLock => 0x39,
        ControlKey::Delete => 0x4C,
        ControlKey::DownArrow => 0x51,
        ControlKey::End => 0x4D,
        ControlKey::Escape => 0x29,
        ControlKey::Home => 0x4A,
        ControlKey::LeftArrow => 0x50,
        ControlKey::PageDown => 0x4E,
        ControlKey::PageUp => 0x4B,
        ControlKey::Return => 0x28,
        ControlKey::RightArrow => 0x4F,
        ControlKey::Space => 0x2C,
        ControlKey::Tab => 0x2B,
        ControlKey::UpArrow => 0x52,
        ControlKey::Insert => 0x49,
        ControlKey::Snapshot | ControlKey::Print => 0x46,
        ControlKey::Scroll => 0x47,
        ControlKey::Pause => 0x48,
        ControlKey::NumpadEnter => 0x58,
        ControlKey::Equals => 0x2E,
        ControlKey::F1 => 0x3A,
        ControlKey::F2 => 0x3B,
        ControlKey::F3 => 0x3C,
        ControlKey::F4 => 0x3D,
        ControlKey::F5 => 0x3E,
        ControlKey::F6 => 0x3F,
        ControlKey::F7 => 0x40,
        ControlKey::F8 => 0x41,
        ControlKey::F9 => 0x42,
        ControlKey::F10 => 0x43,
        ControlKey::F11 => 0x44,
        ControlKey::F12 => 0x45,
        ControlKey::Numpad0 => 0x62,
        ControlKey::Numpad1 => 0x59,
        ControlKey::Numpad2 => 0x5A,
        ControlKey::Numpad3 => 0x5B,
        ControlKey::Numpad4 => 0x5C,
        ControlKey::Numpad5 => 0x5D,
        ControlKey::Numpad6 => 0x5E,
        ControlKey::Numpad7 => 0x5F,
        ControlKey::Numpad8 => 0x60,
        ControlKey::Numpad9 => 0x61,
        ControlKey::VolumeMute => 0x7F,
        ControlKey::VolumeUp => 0x80,
        ControlKey::VolumeDown => 0x81,
        ControlKey::Sleep => 0x32,
        ControlKey::NumLock => 0x53,
        ControlKey::RWin => 0xE7,
        ControlKey::Apps | ControlKey::Menu => 0x65,
        ControlKey::Clear => 0x9C,
        ControlKey::Cancel => 0x9B,
        ControlKey::Select => 0x9A,
        ControlKey::Execute => 0x9D,
        ControlKey::Help => 0x95,
        ControlKey::Separator => 0x9F,
        ControlKey::Kana => 0x88,
        ControlKey::Hangul => 0x90,
        ControlKey::Hanja => 0x91,
        ControlKey::Junja => 0x8B,
        ControlKey::Final | ControlKey::Kanji | ControlKey::Convert => 0x8A,
        _ => return None,
    })
}

/// 可打印 ASCII → (HID usage, 是否需要 Shift)
pub(crate) fn ascii_usage(ch: char) -> Option<(u8, bool)> {
    let (usage, shift) = match ch {
        'a'..='z' => (0x04 + (ch as u8 - b'a'), false),
        'A'..='Z' => (0x04 + (ch as u8 - b'A'), true),
        '1'..='9' => (0x1E + (ch as u8 - b'1'), false),
        '0' => (0x27, false),
        ' ' => (0x2C, false),
        '-' => (0x2D, false),
        '=' => (0x2E, false),
        '[' => (0x2F, false),
        ']' => (0x30, false),
        '\\' => (0x31, false),
        ';' => (0x33, false),
        '\'' => (0x34, false),
        '`' => (0x35, false),
        ',' => (0x36, false),
        '.' => (0x37, false),
        '/' => (0x38, false),
        '!' => (0x1E, true),
        '@' => (0x1F, true),
        '#' => (0x20, true),
        '$' => (0x21, true),
        '%' => (0x22, true),
        '^' => (0x23, true),
        '&' => (0x24, true),
        '*' => (0x25, true),
        '(' => (0x26, true),
        ')' => (0x27, true),
        '_' => (0x2D, true),
        '+' => (0x2E, true),
        '{' => (0x2F, true),
        '}' => (0x30, true),
        '|' => (0x31, true),
        ':' => (0x33, true),
        '"' => (0x34, true),
        '~' => (0x35, true),
        '<' => (0x36, true),
        '>' => (0x37, true),
        '?' => (0x38, true),
        '\n' | '\r' => (0x28, false),
        '\t' => (0x2B, false),
        '\u{8}' => (0x2A, false),
        '\u{1b}' => (0x29, false),
        _ => return None,
    };
    Some((usage, shift))
}

/// PC 扫描码（set 1）→ HID usage，兜底处理客户端发 scancode 的情况
fn scancode_usage(code: u32) -> Option<u8> {
    Some(match code as u8 {
        0x01 => 0x29,
        0x02..=0x0A => 0x1E + (code as u8 - 0x02),
        0x0B => 0x27,
        0x0C => 0x2D,
        0x0D => 0x2E,
        0x0E => 0x2A,
        0x0F => 0x2B,
        0x10..=0x19 => 0x14 + (code as u8 - 0x10),
        0x1A => 0x2F,
        0x1B => 0x30,
        0x1C => 0x28,
        0x1E..=0x26 => 0x04 + (code as u8 - 0x1E),
        0x27 => 0x33,
        0x28 => 0x34,
        0x29 => 0x35,
        0x2B => 0x31,
        0x2C => 0x1D, // Z
        0x2D => 0x1B, // X
        0x2E => 0x06, // C
        0x2F => 0x19, // V
        0x30 => 0x05, // B
        0x31 => 0x11, // N
        0x32 => 0x10, // M
        0x33 => 0x36,
        0x34 => 0x37,
        0x35 => 0x38,
        0x39 => 0x2C,
        0x3B => 0x3A,
        0x3C => 0x3B,
        0x3D => 0x3C,
        0x3E => 0x3D,
        0x3F => 0x3E,
        0x40 => 0x3F,
        0x41 => 0x40,
        0x42 => 0x41,
        0x43 => 0x42,
        0x44 => 0x43,
        0x1D => 0xE0,
        0x2A => 0xE1,
        0x36 => 0xE1,
        0x38 => 0xE2,
        0x48 => 0x52,
        0x4B => 0x50,
        0x4D => 0x4F,
        0x50 => 0x51,
        0x47 => 0x4A,
        0x4F => 0x4D,
        0x49 => 0x4B,
        0x51 => 0x4E,
        0x53 => 0x4C,
        _ => return None,
    })
}

/// 把一条鼠标事件真正写进 CH9329（调用方持有 CH9329 锁）。
fn apply_mouse(ch: &mut Ch9329, evt: &MouseEvent) {
    // DOWN/UP 里带的是“本次变化/释放的键”，不是完整的按下状态。
    let changed = ((evt.mask >> 3) & 0x07) as u8;
    let evt_type = evt.mask & MOUSE_TYPE_MASK;
    match evt_type {
        MOUSE_TYPE_DOWN => {
            ch.set_buttons(true, changed);
            let b = ch.buttons;
            ch.mouse_abs(b, evt.x, evt.y);
        }
        MOUSE_TYPE_UP => {
            ch.set_buttons(false, changed);
            let b = ch.buttons;
            ch.mouse_abs(b, evt.x, evt.y);
        }
        MOUSE_TYPE_MOVE => {
            let b = ch.buttons;
            ch.mouse_abs(b, evt.x, evt.y);
        }
        MOUSE_TYPE_MOVE_RELATIVE => {
            let b = ch.buttons;
            ch.mouse_rel(b, evt.x, evt.y);
        }
        MOUSE_TYPE_WHEEL => {
            let b = ch.buttons;
            ch.mouse_wheel(b, evt.y);
        }
        _ => {}
    }
}

/// 把移动事件放进待写槽：绝对坐标 latest-wins，相对位移累加。
/// 返回 true 表示发生了合并（旧事件被替换/累加）。
fn coalesce_mouse(slot: &mut Option<(i32, MouseEvent)>, evt: &MouseEvent, conn_id: i32) -> bool {
    let evt_type = evt.mask & MOUSE_TYPE_MASK;
    match slot.as_mut() {
        Some((_, pending))
            if (pending.mask & MOUSE_TYPE_MASK) == MOUSE_TYPE_MOVE_RELATIVE
                && evt_type == MOUSE_TYPE_MOVE_RELATIVE =>
        {
            pending.x = pending.x.saturating_add(evt.x);
            pending.y = pending.y.saturating_add(evt.y);
            pending.mask = evt.mask;
            true
        }
        Some(_) => {
            *slot = Some((conn_id, evt.clone()));
            true
        }
        None => {
            *slot = Some((conn_id, evt.clone()));
            false
        }
    }
}

fn queue_mouse(evt: &MouseEvent, conn_id: i32) {
    let mut slot = PENDING_MOUSE.lock().unwrap();
    if coalesce_mouse(&mut slot, evt, conn_id) {
        MOUSE_COALESCED.fetch_add(1, Ordering::Relaxed);
    }
}

/// 把待写鼠标移动真正发出去。由 5ms 定时器和按键/滚轮事件调用。
pub fn flush_pending_mouse() {
    let pending = PENDING_MOUSE.lock().unwrap().take();
    let Some((_conn_id, evt)) = pending else {
        return;
    };
    MOUSE_FLUSHED.fetch_add(1, Ordering::Relaxed);
    let mut ch = CH9329.lock().unwrap();
    if ch.is_connected() {
        apply_mouse(&mut ch, &evt);
    }
}

pub fn mouse_stats() -> (u64, u64) {
    (
        MOUSE_COALESCED.load(Ordering::Relaxed),
        MOUSE_FLUSHED.load(Ordering::Relaxed),
    )
}

pub fn serial_stats() -> (u64, u64, u64, Option<String>) {
    (
        SERIAL_FRAMES.load(Ordering::Relaxed),
        SERIAL_ERRORS.load(Ordering::Relaxed),
        SERIAL_RECONNECTS.load(Ordering::Relaxed),
        LAST_SERIAL_ERROR.lock().unwrap().clone(),
    )
}

/// KVM 模式：处理一条鼠标事件（相对位移 / 绝对转相对 / 按键 / 滚轮）
pub fn handle_mouse(evt: &MouseEvent, conn_id: i32) {
    // 租约判定要在拿锁之前：抢占时会调用 release_all()，那里也会拿同一把锁。
    if !lease_ok(conn_id) {
        return;
    }
    let evt_type = evt.mask & MOUSE_TYPE_MASK;
    if debug_enabled() && evt_type != MOUSE_TYPE_MOVE && evt_type != MOUSE_TYPE_MOVE_RELATIVE {
        log::info!(
            "KVM mouse: conn={} type={} mask=0x{:02x} x={} y={}",
            conn_id,
            evt_type,
            evt.mask,
            evt.x,
            evt.y
        );
    }
    // 高频移动合并到 5ms 定时器；按键/滚轮必须先把之前的移动写出去，保证顺序。
    if evt_type == MOUSE_TYPE_MOVE || evt_type == MOUSE_TYPE_MOVE_RELATIVE {
        queue_mouse(evt, conn_id);
        return;
    }
    flush_pending_mouse();
    let mut ch = CH9329.lock().unwrap();
    if ch.is_connected() {
        apply_mouse(&mut ch, evt);
    }
}

/// KVM 模式：处理一条键盘事件
pub fn handle_key(evt: &KeyEvent, conn_id: i32) {
    if !lease_ok(conn_id) {
        return;
    }
    let mut ch = CH9329.lock().unwrap();
    if !ch.is_connected() {
        if debug_enabled() {
            log::info!(
                "KVM key: conn={} dropped, CH9329 not connected (down={} press={} union={:?})",
                conn_id,
                evt.down,
                evt.press,
                evt.union
            );
        }
        return;
    }
    if debug_enabled() {
        log::info!(
            "KVM key: conn={} down={} press={} union={:?} mods={:?}",
            conn_id,
            evt.down,
            evt.press,
            evt.union,
            evt.modifiers
        );
    }
    let mut modifiers = modifier_bits(&evt.modifiers);
    let down = evt.down;
    let press = evt.press;
    let up = !down && !press;
    // 需要精确修饰位图的特殊组合键，不能走普通按键路径。
    if let Some(hbb_common::message_proto::key_event::Union::ControlKey(k)) = evt.union {
        let key = k.enum_value_or_default();
        if let Some(bit) = control_key_modifier(key) {
            ch.modifier(bit, down, up);
            return;
        }
        match key {
            ControlKey::CtrlAltDel => {
                if down || press {
                    ch.send_combo(0x05, 0x4C); // Ctrl+Alt+Delete
                }
                return;
            }
            ControlKey::LockScreen => {
                if down || press {
                    ch.send_combo(0x08, 0x0F); // Win+L
                }
                return;
            }
            _ => {}
        }
    }
    // 文本输入：input_string/移动端软键盘用 Seq + press=true；Translate 模式的
    // 逐键 Seq 是 down=true、press=false，必须跳过，否则会和 Chr 重复。
    if let Some(hbb_common::message_proto::key_event::Union::Seq(seq)) = &evt.union {
        if press {
            ch.type_text(seq, modifiers);
        }
        return;
    }
    // 客户端（Linux/macOS）发的是 X11 keycode：修饰键要先更新状态
    if let Some(hbb_common::message_proto::key_event::Union::Chr(kc)) = evt.union {
        match x11_keycode(kc) {
            Some(KeyAction::Modifier(bit)) => {
                ch.modifier(bit, down, up);
                return;
            }
            Some(KeyAction::Usage(usage)) => {
                let mods = ch.modifiers;
                ch.key(usage, down, press, mods);
                return;
            }
            None => {}
        }
    }
    let usage = match evt.union {
        Some(hbb_common::message_proto::key_event::Union::ControlKey(k)) => {
            control_key_usage(k.enum_value_or_default())
        }
        Some(hbb_common::message_proto::key_event::Union::Unicode(u)) => char::from_u32(u)
            .and_then(|c| {
                let (usage, shift) = ascii_usage(c)?;
                if shift {
                    modifiers |= 0x02;
                }
                Some(usage)
            }),
        Some(hbb_common::message_proto::key_event::Union::Chr(code)) => scancode_usage(code),
        _ => None,
    };
    if let Some(usage) = usage {
        ch.key(usage, down, press, modifiers);
    }
}

pub fn release_all() {
    release_all_reason("external");
}

pub fn release_all_reason(reason: &str) {
    CH9329.lock().unwrap().release_all_reason(reason);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const UP: u8 = 0x52; // 方向键“上”

    /// 测试用串口：把所有写出的帧收进内存。
    struct MockSink(Arc<Mutex<Vec<Vec<u8>>>>);

    impl FrameSink for MockSink {
        fn write_frame(&mut self, frame: &[u8]) -> std::io::Result<()> {
            self.0.lock().unwrap().push(frame.to_vec());
            Ok(())
        }
    }

    fn mock() -> (Ch9329, Arc<Mutex<Vec<Vec<u8>>>>) {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut ch = Ch9329::new();
        ch.port = Some(Box::new(MockSink(frames.clone())));
        (ch, frames)
    }

    /// 解析键盘帧：返回 (mods, keys)，并校验 HEAD/CMD/LEN/checksum。
    fn kb_frame(frame: &[u8]) -> (u8, [u8; 6]) {
        assert_eq!(frame.len(), 14, "keyboard frame length");
        assert_eq!(frame[0], HEAD[0]);
        assert_eq!(frame[1], HEAD[1]);
        assert_eq!(frame[2], ADDR);
        assert_eq!(frame[3], CMD_KB_GENERAL);
        assert_eq!(frame[4], 8, "keyboard data length");
        let sum = frame[..13].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        assert_eq!(frame[13], sum, "checksum");
        let mut keys = [0u8; 6];
        keys.copy_from_slice(&frame[7..13]);
        (frame[5], keys)
    }

    fn held(ch: &Ch9329, usage: u8) -> bool {
        ch.keys.contains(&usage)
    }

    fn wait_and_flush(ch: &mut Ch9329) {
        std::thread::sleep(release_merge() + Duration::from_millis(20));
        ch.flush_pending();
    }

    #[test]
    fn tap_releases_immediately() {
        let mut ch = Ch9329::new();
        ch.key(UP, true, false, 0);
        assert!(held(&ch, UP));
        ch.key(UP, false, false, 0);
        assert!(
            !held(&ch, UP),
            "短按必须立即释放，不能把 60ms 合并窗口加到按键时长上"
        );
        assert!(ch.pending_release.is_empty());
        wait_and_flush(&mut ch);
        assert!(!held(&ch, UP));
    }

    #[test]
    fn held_key_repeat_pair_keeps_key_held() {
        let mut ch = Ch9329::new();
        ch.key(UP, true, false, 0);
        // 模拟已经按住超过 HOLD_FOR_REPEAT；Linux/X11 的自动重复是“松开+按下”成对到达
        ch.down_at.insert(
            UP,
            std::time::Instant::now() - HOLD_FOR_REPEAT - Duration::from_millis(10),
        );
        ch.key(UP, false, false, 0);
        assert!(held(&ch, UP), "长按后的松开先进入合并窗口");
        ch.key(UP, true, false, 0);
        wait_and_flush(&mut ch);
        assert!(held(&ch, UP), "自动重复对不能被拆成点按");
        ch.key(UP, false, false, 0);
        wait_and_flush(&mut ch);
        assert!(!held(&ch, UP));
    }

    #[test]
    fn repeat_without_down_is_a_click() {
        let mut ch = Ch9329::new();
        ch.key(UP, false, true, 0);
        assert!(!held(&ch, UP));
        assert!(ch.pending_release.is_empty());
    }

    #[test]
    fn mouse_click_releases_button() {
        let mut ch = Ch9329::new();
        // DOWN 事件带的是“按下的键”，UP 事件带的是“抬起的键”
        ch.set_buttons(true, 0x01);
        assert_eq!(ch.buttons, 0x01);
        ch.set_buttons(false, 0x01);
        assert_eq!(ch.buttons, 0, "抬起后必须立即释放，不能等后续鼠标事件");
    }

    #[test]
    fn mouse_buttons_track_multiple() {
        let mut ch = Ch9329::new();
        ch.set_buttons(true, 0x01);
        ch.set_buttons(true, 0x02);
        assert_eq!(ch.buttons, 0x03);
        ch.set_buttons(false, 0x01);
        assert_eq!(ch.buttons, 0x02);
    }

    /// HID API 直接传当前按键位图，也必须同步到 `buttons`，
    /// 否则脚本按住鼠标键后断线，`release_all()` 不会补发抬起帧。
    #[test]
    fn api_mouse_buttons_are_tracked() {
        let mut ch = Ch9329::new();
        ch.mouse_abs(0x01, 10, 10);
        assert_eq!(ch.buttons, 0x01);
        ch.mouse_rel(0x03, 5, 5);
        assert_eq!(ch.buttons, 0x03);
        ch.mouse_wheel(0x02, 1);
        assert_eq!(ch.buttons, 0x02);
        ch.mouse_abs(0, 10, 10);
        assert_eq!(ch.buttons, 0);
    }

    #[test]
    fn held_modifier_releases_immediately() {
        let mut ch = Ch9329::new();
        ch.modifier(0x01, true, false);
        std::thread::sleep(MODIFIER_CLICK + Duration::from_millis(20));
        ch.modifier(0x01, false, true);
        assert_eq!(ch.modifiers & 0x01, 0, "Ctrl 松开后必须立刻释放，不能粘住");
        assert!(ch.sticky_modifier.is_none());
    }

    #[test]
    fn modifier_click_is_sticky_but_not_leaked() {
        let mut ch = Ch9329::new();
        ch.modifier(0x02, true, false);
        ch.modifier(0x02, false, true);
        assert_eq!(ch.modifiers & 0x02, 0x02);
        assert!(ch.sticky_modifier.is_some());
        // 下一个修饰键按下时，上一个点按的修饰位必须被回收
        ch.modifier(0x01, true, false);
        assert_eq!(ch.modifiers & 0x02, 0);
    }

    /// 真机端到端：走生产的 handle_key 路径发 Ctrl+A（需 `VC_KVM_TEST_SERIAL`）。
    #[test]
    #[ignore = "needs real CH9329 hardware"]
    fn hw_ctrl_a() {
        let Ok(port) = std::env::var("VC_KVM_TEST_SERIAL") else {
            return;
        };
        let baud = std::env::var("VC_KVM_TEST_BAUD")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(115200);
        {
            let mut ch = CH9329.lock().unwrap();
            assert!(ch.connect(port.trim(), baud, 1.0), "connect {port} failed");
        }
        let ev = |kc: u32, down: bool| {
            let mut e = KeyEvent::new();
            e.set_chr(kc);
            e.down = down;
            e
        };
        std::thread::sleep(Duration::from_millis(300));
        handle_key(&ev(37, true), 1); // Ctrl down
        std::thread::sleep(Duration::from_millis(150));
        handle_key(&ev(38, true), 1); // A down
        std::thread::sleep(Duration::from_millis(200));
        handle_key(&ev(38, false), 1); // A up
        std::thread::sleep(Duration::from_millis(30));
        handle_key(&ev(37, false), 1); // Ctrl up
        for _ in 0..60 {
            std::thread::sleep(Duration::from_millis(10));
            if let Ok(mut ch) = CH9329.try_lock() {
                ch.flush_pending();
            }
        }
        CH9329.lock().unwrap().disconnect();
    }

    #[test]
    fn control_key_modifiers_are_bits() {
        assert_eq!(control_key_modifier(ControlKey::Control), Some(0x01));
        assert_eq!(control_key_modifier(ControlKey::Shift), Some(0x02));
        assert_eq!(control_key_modifier(ControlKey::Meta), Some(0x08));
        assert_eq!(control_key_modifier(ControlKey::RWin), Some(0x80));
        assert_eq!(control_key_modifier(ControlKey::Escape), None);
    }

    #[test]
    fn media_and_function_key_mapping() {
        assert_eq!(MATCH_USAGE.get(&113), Some(&0x7F), "Mute");
        assert_eq!(MATCH_USAGE.get(&115), Some(&0x80), "VolumeUp");
        assert_eq!(MATCH_USAGE.get(&183), Some(&0x68), "F13");
        assert_eq!(MATCH_USAGE.get(&194), Some(&0x73), "F24");
        assert_eq!(control_key_usage(ControlKey::VolumeUp), Some(0x80));
        assert_eq!(control_key_usage(ControlKey::NumLock), Some(0x53));
        assert_eq!(control_key_usage(ControlKey::RWin), Some(0xE7));
        assert_eq!(control_key_usage(ControlKey::Kana), Some(0x88));
    }

    #[test]
    fn acceleration_scales_delta() {
        let mut ch = Ch9329::new();
        ch.sensitivity = 1.0;
        ch.acceleration = 0.0;
        assert_eq!(ch.scaled_delta(10, -5), (10, -5));
        ch.acceleration = 0.2;
        let (x, y) = ch.scaled_delta(100, 0);
        assert!(x > 100);
        assert_eq!(y, 0);
        assert_eq!(ch.scaled_delta(0, 0), (0, 0));
    }

    #[test]
    fn auto_resolution_is_opt_in() {
        let mut ch = Ch9329::new();
        ch.auto_resolution = true;
        ch.update_auto_resolution(Some((1280, 720)));
        assert_eq!((ch.width, ch.height), (1280, 720));
        ch.auto_resolution = false;
        ch.update_auto_resolution(Some((800, 600)));
        assert_eq!((ch.width, ch.height), (1280, 720));
        ch.update_auto_resolution(None);
        assert_eq!((ch.width, ch.height), (1280, 720));
    }

    #[test]
    fn text_input_leaves_no_stuck_state() {
        let mut ch = Ch9329::new();
        ch.type_text("Ab!\n", 0);
        assert!(ch.keys.iter().all(|k| *k == 0));
        assert_eq!(ch.modifiers, 0);
        assert!(ch.pending_release.is_empty());
    }

    #[test]
    fn tap_frames_are_press_then_release() {
        let (mut ch, frames) = mock();
        ch.key(UP, true, false, 0);
        ch.key(UP, false, false, 0);
        let frames = frames.lock().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(kb_frame(&frames[0]), (0, [UP, 0, 0, 0, 0, 0]));
        assert_eq!(kb_frame(&frames[1]), (0, [0; 6]));
    }

    #[test]
    fn combo_frames_use_modifier_bits() {
        let (mut ch, frames) = mock();
        ch.send_combo(0x05, 0x4C);
        let frames = frames.lock().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(kb_frame(&frames[0]), (0x05, [0x4C, 0, 0, 0, 0, 0]));
        assert_eq!(kb_frame(&frames[1]), (0, [0; 6]));
    }

    #[test]
    fn held_key_skips_release_between_repeat_pair() {
        let (mut ch, frames) = mock();
        ch.key(UP, true, false, 0);
        assert_eq!(frames.lock().unwrap().len(), 1);
        // 模拟已经按住超过 HOLD_FOR_REPEAT 后的第一组“松开+按下”
        ch.down_at.insert(
            UP,
            std::time::Instant::now() - HOLD_FOR_REPEAT - Duration::from_millis(10),
        );
        ch.key(UP, false, false, 0);
        assert_eq!(frames.lock().unwrap().len(), 1, "长按松开应进入合并窗口");
        ch.key(UP, true, false, 0);
        ch.flush_pending();
        assert_eq!(
            frames.lock().unwrap().len(),
            1,
            "重复对之间的按下应取消释放"
        );
        ch.key(UP, false, false, 0);
        wait_and_flush(&mut ch);
        let frames = frames.lock().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(kb_frame(&frames[1]), (0, [0; 6]));
    }

    #[test]
    fn mouse_relative_frame_layout() {
        let (mut ch, frames) = mock();
        let mut evt = MouseEvent::new();
        evt.mask = MOUSE_TYPE_MOVE_RELATIVE;
        evt.x = 3;
        evt.y = -4;
        apply_mouse(&mut ch, &evt);
        let frames = frames.lock().unwrap();
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert_eq!(frame.len(), 11);
        assert_eq!(frame[3], CMD_MS_REL);
        assert_eq!(frame[4], 5);
        assert_eq!(frame[7], 3);
        assert_eq!(frame[8], (-4i8) as u8);
        let sum = frame[..10].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        assert_eq!(frame[10], sum);
    }

    #[test]
    fn mouse_move_coalescing() {
        let evt = |kind: i32, x: i32, y: i32| {
            let mut e = MouseEvent::new();
            e.mask = kind;
            e.x = x;
            e.y = y;
            e
        };

        // 绝对坐标 latest-wins
        let mut slot = None;
        assert!(!coalesce_mouse(&mut slot, &evt(MOUSE_TYPE_MOVE, 10, 20), 1));
        assert!(coalesce_mouse(&mut slot, &evt(MOUSE_TYPE_MOVE, 30, 40), 1));
        let (_, pending) = slot.as_ref().unwrap();
        assert_eq!((pending.x, pending.y), (30, 40));

        // 相对位移累加
        let mut slot = None;
        assert!(!coalesce_mouse(
            &mut slot,
            &evt(MOUSE_TYPE_MOVE_RELATIVE, 3, 4),
            1
        ));
        assert!(coalesce_mouse(
            &mut slot,
            &evt(MOUSE_TYPE_MOVE_RELATIVE, 5, -2),
            1
        ));
        let (_, pending) = slot.as_ref().unwrap();
        assert_eq!((pending.x, pending.y), (8, 2));

        // 绝对/相对类型切换时不能错误累加
        let mut slot = Some((1, evt(MOUSE_TYPE_MOVE, 100, 100)));
        assert!(coalesce_mouse(
            &mut slot,
            &evt(MOUSE_TYPE_MOVE_RELATIVE, 1, 1),
            1
        ));
        let (_, pending) = slot.as_ref().unwrap();
        assert_eq!((pending.x, pending.y), (1, 1));
    }
}
