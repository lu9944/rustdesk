//! CH9329 串口 HID：KVM 模式下把远端键鼠注入被控机。
//!
//! 与 `input_service` 里的 enigo 注入互斥：`VC_KVM=1` 时鼠标/键盘事件全部走这里。
//! 协议帧与被控机实测过的 video-console 实现一致（HEAD 0x57 0xAB、CMD 0x02 键盘、CMD 0x05 相对鼠标）。

use std::sync::Mutex;
use std::time::Duration;

use hbb_common::lazy_static::lazy_static;
use hbb_common::log;
use hbb_common::message_proto::{ControlKey, KeyEvent, MouseEvent};
use hbb_common::protobuf::EnumOrUnknown;
use serialport::SerialPort;

use crate::input::{
    MOUSE_BUTTON_LEFT, MOUSE_BUTTON_RIGHT, MOUSE_BUTTON_WHEEL, MOUSE_TYPE_DOWN, MOUSE_TYPE_MASK,
    MOUSE_TYPE_MOVE, MOUSE_TYPE_MOVE_RELATIVE, MOUSE_TYPE_UP, MOUSE_TYPE_WHEEL,
};

const HEAD: [u8; 2] = [0x57, 0xAB];
const ADDR: u8 = 0x00;
const CMD_KB_GENERAL: u8 = 0x02;
const CMD_MS_REL: u8 = 0x05;
const CMD_MS_ABS: u8 = 0x04;
const ABS_MAX: f64 = 4095.0;

const MAX_REL: i32 = 10000;
const CHUNK: i32 = 120;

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
    port: Option<Box<dyn SerialPort>>,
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
    /// 被控机分辨率（绝对坐标映射用）
    width: i32,
    height: i32,
    /// 鼠标模式：true=绝对（VNC 式精确），false=相对
    absolute: bool,
    /// 最近一次绝对坐标（滚轮事件复用）
    last_abs: Option<(i32, i32)>,
    /// 待释放的按键（Linux 客户端的自动重复是“松开+按下”成对到达，稍等再释放以合并）
    pending_release: std::collections::HashMap<u8, std::time::Instant>,
    /// 粘滞修饰键：客户端把 Ctrl/Shift 当点按发送时，让紧随其后的按键带上修饰位
    sticky_modifier: Option<(u8, std::time::Instant)>,
    /// 各修饰键按下的时刻（按位下标），用来区分“按住组合键”和“点一下修饰键”
    modifier_down: [Option<std::time::Instant>; 8],
}

/// 松开到真正上报之间的合并窗口：只用来把客户端自动重复的“松开+按下”对
/// （间隔通常不到 1ms，实测 30µs）重新合并成长按。
/// 必须明显小于被控机的按键重复延迟（Windows 最小约 250ms），
/// 否则单次点按也会被当成按住，触发一串自动重复。
const RELEASE_MERGE: Duration = Duration::from_millis(60);

/// 修饰键按下的时间短于该值才视为“点按”并保留 400ms；
/// 真正按住的组合键（Ctrl+A 等）在松开时立即上报，和物理键盘一致。
const MODIFIER_CLICK: Duration = Duration::from_millis(150);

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
            width: 1920,
            height: 1080,
            absolute: true,
            last_abs: None,
            pending_release: Default::default(),
            sticky_modifier: None,
            modifier_down: [None; 8],
        }
    }

    pub fn is_connected(&self) -> bool {
        self.port.is_some()
    }

    pub fn connect(&mut self, name: &str, baud: u32, sensitivity: f64) -> bool {
        match serialport::new(name, baud)
            .timeout(Duration::from_millis(20))
            .open()
        {
            Ok(port) => {
                self.port = Some(port);
                self.sensitivity = if sensitivity > 0.05 { sensitivity } else { 1.0 };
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
                log::info!(
                    "CH9329 connected: {name} @{baud} sensitivity={}",
                    self.sensitivity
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
        self.release_all();
        self.port = None;
    }

    fn write(&mut self, frame: Vec<u8>) {
        if let Some(port) = self.port.as_mut() {
            if let Err(e) = port.write_all(&frame) {
                log::warn!("CH9329 write failed: {e}");
            }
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

    /// 相对位移：CH9329 单帧位移是 i8，超过 ±120 分帧发送。
    pub fn mouse_rel(&mut self, buttons: u8, dx: i32, dy: i32) {
        self.buttons = buttons & 0x07;
        let dx = (dx as f64 * self.sensitivity).round() as i32;
        let dy = (dy as f64 * self.sensitivity).round() as i32;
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

    /// 绝对坐标报文（CMD 0x04）：0..4095 线性映射到被控机分辨率
    fn send_abs(&mut self, buttons: u8, x: i32, y: i32, wheel: i32) {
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
        if self.absolute {
            self.send_abs(buttons, x, y, 0);
        } else {
            self.mouse_abs_to_rel(buttons, x, y);
        }
    }

    pub fn mouse_wheel(&mut self, buttons: u8, delta: i32) {
        self.buttons = buttons & 0x07;
        if self.absolute {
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
    }

    /// 键盘三态：`down` = 按下，`press` = 客户端自动重复（一次“点击”），其余 = 松开。
    ///
    /// 按住时直接把键放进报文，让被控机自己做自动重复；松开只做很短的去抖后上报，
    /// 而不是像以前那样把可重复键按满几百毫秒——否则单点一下方向键也会被
    /// 被控机当成按住，触发一段自动重复。
    pub fn key(&mut self, usage: u8, down: bool, press: bool, modifiers: u8) {
        let was = self.keys;
        let had = was.contains(&usage);
        if down {
            self.pending_release.remove(&usage);
            if !had {
                if let Some(slot) = self.keys.iter_mut().find(|k| **k == 0) {
                    *slot = usage;
                }
            }
        } else if press {
            // 客户端自己发的重复事件：键还按着就什么都不用做（被控机会重复），
            // 没收到按下时（点按/移动端点键盘）则补一次完整点击。
            if had {
                return;
            }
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
            return;
        } else {
            // 松开：先记下时间，窗口内若又来按下就视为长按的自动重复。
            if had {
                self.pending_release
                    .insert(usage, std::time::Instant::now());
                self.modifiers = modifiers;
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
        let mut released = false;
        self.pending_release.retain(|usage, at| {
            if now.duration_since(*at) < RELEASE_MERGE {
                return true;
            }
            for slot in self.keys.iter_mut() {
                if *slot == *usage {
                    *slot = 0;
                }
            }
            released = true;
            false
        });
        if released {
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

    pub fn release_all(&mut self) {
        self.keys = [0; 6];
        self.modifiers = 0;
        self.pending_release.clear();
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

    /// 立即松开某个键，不等 60ms 合并窗口 —— 外部注入的“点按”用它，
    /// 否则每个字符都要多等一个合并窗口。
    pub fn release_now(&mut self, usage: u8) {
        self.pending_release.remove(&usage);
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
fn lease_ok() -> bool {
    crate::server::hid_api::on_remote_input()
}

#[cfg(not(target_os = "linux"))]
fn lease_ok() -> bool {
    true
}

/// 启动本机注入接口（非 Linux 平台是空实现）
#[cfg(target_os = "linux")]
fn start_hid_api() {
    crate::server::hid_api::start();
}

#[cfg(not(target_os = "linux"))]
fn start_hid_api() {}

/// 启动时按 KVM 配置连接串口（`VC_KVM_SERIAL` / `VC_KVM_BAUD`）
pub fn init_from_env() {
    if !crate::common::kvm_mode() {
        return;
    }
    // 即使串口没打开也要起接口：脚本能通过它查到状态。
    // 串口只在启动时尝试连接一次；启动时被占用/未插入的话，需要重启服务。
    start_hid_api();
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
    if CH9329
        .lock()
        .unwrap()
        .connect(name.trim(), baud, sensitivity)
    {
        std::thread::spawn(|| loop {
            std::thread::sleep(Duration::from_millis(10));
            if let Ok(mut ch) = CH9329.try_lock() {
                if ch.is_connected() {
                    ch.flush_pending();
                }
            }
        });
    }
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
            _ => {}
        }
    }
    bits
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

/// KVM 模式：处理一条鼠标事件（相对位移 / 绝对转相对 / 按键 / 滚轮）
pub fn handle_mouse(evt: &MouseEvent) {
    // 租约判定要在拿锁之前：抢占时会调用 release_all()，那里也会拿同一把锁。
    if !lease_ok() {
        return;
    }
    // DOWN/UP 里带的是“本次变化/释放的键”，不是完整的按下状态。
    let changed = ((evt.mask >> 3) & 0x07) as u8;
    let evt_type = evt.mask & MOUSE_TYPE_MASK;
    let mut ch = CH9329.lock().unwrap();
    if !ch.is_connected() {
        return;
    }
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

/// KVM 模式：处理一条键盘事件
pub fn handle_key(evt: &KeyEvent) {
    if !lease_ok() {
        return;
    }
    let mut ch = CH9329.lock().unwrap();
    if !ch.is_connected() {
        return;
    }
    if std::env::var("VC_KVM_KEY_DEBUG").ok().as_deref() == Some("1") {
        log::info!(
            "KVM key: down={} press={} union={:?} mods={:?}",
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
    } else if let Some(hbb_common::message_proto::key_event::Union::Seq(_)) = evt.union {
        // 文本输入（seq）暂不展开为逐键
    }
}

pub fn release_all() {
    CH9329.lock().unwrap().release_all();
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP: u8 = 0x52; // 方向键“上”

    fn held(ch: &Ch9329, usage: u8) -> bool {
        ch.keys.contains(&usage)
    }

    fn wait_and_flush(ch: &mut Ch9329) {
        std::thread::sleep(RELEASE_MERGE + Duration::from_millis(20));
        ch.flush_pending();
    }

    #[test]
    fn tap_is_not_held_after_release() {
        let mut ch = Ch9329::new();
        ch.key(UP, true, false, 0);
        assert!(held(&ch, UP));
        ch.key(UP, false, false, 0);
        assert!(held(&ch, UP), "松开后有一小段合并窗口");
        wait_and_flush(&mut ch);
        assert!(!held(&ch, UP), "单点必须在合并窗口后立即释放");
    }

    #[test]
    fn auto_repeat_pair_keeps_key_held() {
        let mut ch = Ch9329::new();
        ch.key(UP, true, false, 0);
        // Linux/X11 客户端的自动重复是“松开+按下”成对到达
        ch.key(UP, false, false, 0);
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
        handle_key(&ev(37, true)); // Ctrl down
        std::thread::sleep(Duration::from_millis(150));
        handle_key(&ev(38, true)); // A down
        std::thread::sleep(Duration::from_millis(200));
        handle_key(&ev(38, false)); // A up
        std::thread::sleep(Duration::from_millis(30));
        handle_key(&ev(37, false)); // Ctrl up
        for _ in 0..60 {
            std::thread::sleep(Duration::from_millis(10));
            if let Ok(mut ch) = CH9329.try_lock() {
                ch.flush_pending();
            }
        }
        CH9329.lock().unwrap().disconnect();
    }
}
