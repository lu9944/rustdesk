//! 本机 HID 注入接口（Unix socket + 行分隔 JSON）。
//!
//! CH9329 串口被本进程独占：`serialport` 打开时设了 TIOCEXCL，第二个进程再 open
//! 会直接拿到 `EBUSY`。所以本机的自动化脚本不能自己去开串口，只能通过这里间接注入。
//!
//! 与 RustDesk 远程输入的关系：
//! - 两边最终都走 `ch9329::CH9329` 这一把锁，一帧一帧完整写出去，报文不会交织；
//! - 用「租约」保证同一时刻只有一个来源在写，避免两边的按键/修饰键互相顶掉
//!   （芯片侧只有一份 `keys`/`modifiers`/`buttons` 状态）。
//! - 远程只观看时不会产生输入事件，所以不会抢租约；一旦真的操作，默认抢占脚本
//!   （人优先），想反过来就设 `VC_HID_PREEMPT=0`。
//!
//! 协议见 `docs/hid-api.md`。路径按以下顺序选取，日志里会打印实际路径：
//! `$VC_HID_SOCK` → `/run/video-console/hid.sock` → `$HOME/.video-console-hid.sock`
//! → `$TMPDIR/video-console-hid.sock`。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hbb_common::lazy_static::lazy_static;
use hbb_common::log;
use serde_json::{json, Value};

use super::ch9329;

/// 默认租约时长：脚本需要在这个时间内至少发一次请求（或显式 renew）
const DEFAULT_TTL: Duration = Duration::from_secs(30);
const MAX_TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Owner {
    None = 0,
    Remote = 1,
    Api = 2,
}

impl Owner {
    fn as_str(self) -> &'static str {
        match self {
            Owner::None => "none",
            Owner::Remote => "remote",
            Owner::Api => "api",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Owner::Remote,
            2 => Owner::Api,
            _ => Owner::None,
        }
    }
}

struct Client {
    id: u64,
    tx: Sender<String>,
}

static OWNER: AtomicU8 = AtomicU8::new(0);
/// 持有租约的连接 id（只有它自己能写入/续租/释放）
static LEASE_ID: AtomicU64 = AtomicU64::new(0);
/// 最近一次产生远程输入的连接 id；只有这个连接断开才释放远程按键
static REMOTE_CONN: AtomicI32 = AtomicI32::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

lazy_static! {
    static ref DEADLINE: Mutex<Option<Instant>> = Mutex::new(None);
    static ref CLIENTS: Mutex<Vec<Client>> = Mutex::new(Vec::new());
    static ref SOCK_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
    static ref PREEMPT: bool = std::env::var("VC_HID_PREEMPT")
        .map(|v| v.trim() != "0")
        .unwrap_or(true);
}

fn owner() -> Owner {
    Owner::from_u8(OWNER.load(Ordering::SeqCst))
}

fn set_owner(o: Owner) {
    OWNER.store(o as u8, Ordering::SeqCst);
}

/// 启动接口。只在 KVM 模式下调用；重复调用无副作用。
pub fn start() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        let (listener, path, mode) = match bind() {
            Some(v) => v,
            None => {
                log::error!("HID API: 没有可用的 socket 路径，脚本注入不可用");
                return;
            }
        };
        log::info!(
            "HID API 已就绪: {} (mode {:o}, 远程抢占={})",
            path.display(),
            mode,
            *PREEMPT
        );
        *SOCK_PATH.lock().unwrap() = Some(path);
        spawn_watchdog();
        for stream in listener.incoming() {
            match stream {
                Ok(s) => spawn_client(s),
                Err(e) => log::warn!("HID API accept 失败: {e}"),
            }
        }
    });
}

/// 远程输入到达前调用。返回 false 表示这次输入应当丢弃（脚本持有租约且禁止抢占）。
///
/// 必须在拿 `CH9329` 锁**之前**调用：抢占时会调用 `release_all()`，那里也会拿锁。
pub fn on_remote_input(conn_id: i32) -> bool {
    if owner() == Owner::Api {
        if !*PREEMPT {
            return false;
        }
        // 先让出租约再释放按键，避免脚本在这中间又发一帧
        set_owner(Owner::None);
        LEASE_ID.store(0, Ordering::SeqCst);
        ch9329::release_all_reason(&format!("preempted by remote conn {conn_id}"));
        broadcast(&json!({ "event": "preempted", "by": "remote" }));
        log::warn!("HID API: 租约被远程输入抢占，已释放脚本按下的键");
    }
    let previous = REMOTE_CONN.swap(conn_id, Ordering::SeqCst);
    if owner() == Owner::Remote && previous != conn_id {
        log::debug!(
            "HID API: remote input owner changed from conn {} to {}",
            previous,
            conn_id
        );
    }
    set_owner(Owner::Remote);
    true
}

/// 远程连接断开时调用（替代原来无条件的 `release_all()`）。
///
/// 只释放「产生远程输入的那个连接」的按键状态：观看者/文件传输/摄像头
/// 连接断开，不应该把正在操作的控制连接按住的键冲掉。
pub fn on_remote_disconnect(conn_id: i32) {
    if owner() != Owner::Remote {
        return;
    }
    let remote_conn = REMOTE_CONN.load(Ordering::SeqCst);
    if remote_conn != conn_id && remote_conn != 0 {
        log::debug!(
            "HID API: ignore disconnect of conn {} (remote input owner is {})",
            conn_id,
            remote_conn
        );
        return;
    }
    set_owner(Owner::None);
    LEASE_ID.store(0, Ordering::SeqCst);
    REMOTE_CONN.store(0, Ordering::SeqCst);
    ch9329::release_all_reason(&format!("remote conn {conn_id} disconnected"));
}

// ─── socket 创建 ─────────────────────────────────────

fn candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(p) = std::env::var_os("VC_HID_SOCK") {
        let p = PathBuf::from(p);
        if !p.as_os_str().is_empty() {
            v.push(p);
        }
    }
    v.push(PathBuf::from("/run/video-console/hid.sock"));
    if let Some(home) = std::env::var_os("HOME") {
        v.push(PathBuf::from(home).join(".video-console-hid.sock"));
    }
    v.push(std::env::temp_dir().join("video-console-hid.sock"));
    v
}

fn bind() -> Option<(UnixListener, PathBuf, u32)> {
    let mode = std::env::var("VC_HID_SOCK_MODE")
        .ok()
        .and_then(|s| {
            let s = s.trim();
            u32::from_str_radix(s.trim_start_matches("0o"), 8).ok()
        })
        .unwrap_or(0o660);
    for path in candidates() {
        if let Some(dir) = path.parent() {
            if !dir.exists() {
                if std::fs::create_dir_all(dir).is_err() {
                    continue;
                }
                // 只给“我们自己新建的目录”加组读写+setgid，别去改 /tmp 这类现成目录
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o2775));
            }
        }
        let _ = std::fs::remove_file(&path);
        match UnixListener::bind(&path) {
            Ok(l) => {
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
                return Some((l, path, mode));
            }
            Err(e) => log::warn!("HID API: 绑定 {} 失败: {e}", path.display()),
        }
    }
    None
}

// ─── 连接处理 ───────────────────────────────────────

fn spawn_client(stream: UnixStream) {
    let read = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = channel::<String>();
    CLIENTS.lock().unwrap().push(Client {
        id,
        tx: tx.clone(),
    });

    // 写线程：请求响应和事件推送都从这里出去，保证一行一条不会交错
    std::thread::spawn(move || {
        let mut w = stream;
        for line in rx {
            if w.write_all(line.as_bytes()).is_err() || w.write_all(b"\n").is_err() {
                break;
            }
            let _ = w.flush();
        }
    });

    // 读线程：一行一个请求
    std::thread::spawn(move || {
        let reader = BufReader::new(read);
        for line in reader.lines() {
            let line = match line {
                Ok(l) => l,
                Err(_) => break,
            };
            if line.trim().is_empty() {
                continue;
            }
            if tx.send(handle_line(&line, id)).is_err() {
                break;
            }
        }
        CLIENTS.lock().unwrap().retain(|c| c.id != id);
        // 脚本进程退出/断线：它若持有租约，必须把按下的键放掉，否则被控机卡键。
        // 只处理自己的租约，别把另一个脚本的会话打断。
        if owner() == Owner::Api && LEASE_ID.load(Ordering::SeqCst) == id {
            set_owner(Owner::None);
            LEASE_ID.store(0, Ordering::SeqCst);
            ch9329::release_all_reason("api client disconnected");
            log::info!("HID API: 客户端断开，已释放租约");
        }
    });
}

fn broadcast(v: &Value) {
    let line = v.to_string();
    let mut dead = Vec::new();
    {
        let clients = CLIENTS.lock().unwrap();
        for c in clients.iter() {
            if c.tx.send(line.clone()).is_err() {
                dead.push(c.id);
            }
        }
    }
    if !dead.is_empty() {
        CLIENTS.lock().unwrap().retain(|c| !dead.contains(&c.id));
    }
}

fn spawn_watchdog() {
    std::thread::spawn(|| loop {
        std::thread::sleep(Duration::from_millis(500));
        if owner() != Owner::Api {
            continue;
        }
        // 先放锁再动串口，避免和 state 查询形成锁序反转
        let expired = match *DEADLINE.lock().unwrap() {
            Some(d) => Instant::now() >= d,
            None => true,
        };
        if expired {
            set_owner(Owner::None);
            LEASE_ID.store(0, Ordering::SeqCst);
            ch9329::release_all_reason("lease expired");
            broadcast(&json!({ "event": "lease_expired" }));
            log::info!("HID API: 租约超时，已释放按键");
        }
    });
}

// ─── 协议 ───────────────────────────────────────────

fn handle_line(line: &str, client: u64) -> String {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return err("bad_json", &format!("JSON 解析失败: {e}")),
    };
    let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("");
    dispatch(op, &req, client)
}

fn dispatch(op: &str, req: &Value, client: u64) -> String {
    match op {
        "ping" => json!({ "ok": true, "pong": true }).to_string(),
        "state" => state(),
        "update_password" => {
            hbb_common::password_security::update_temporary_password();
            state()
        }
        "set_password" => {
            let password = req.get("password").and_then(|v| v.as_str()).unwrap_or("");
            if password.is_empty() {
                return err("bad_password", "密码不能为空");
            }
            if hbb_common::config::Config::set_permanent_password(password) {
                // 恢复默认（一次性 + 永久都可用），避免之前设置成仅永久密码后
                // 面板上的一次性密码不可用。
                hbb_common::config::Config::set_option(
                    "verification-method".to_owned(),
                    "".to_owned(),
                );
                state()
            } else {
                err("set_password_failed", "设置永久密码失败")
            }
        }
        "claim" => {
            let ttl = req
                .get("ttl_ms")
                .and_then(|v| v.as_u64())
                .map(Duration::from_millis)
                .unwrap_or(DEFAULT_TTL)
                .min(MAX_TTL)
                .max(Duration::from_secs(5));
            claim(ttl, client).to_string()
        }
        "renew" => {
            if let Err(e) = require_lease(client) {
                return e;
            }
            touch(client);
            json!({ "ok": true, "owner": "api" }).to_string()
        }
        "release" => {
            if owner() == Owner::Api && LEASE_ID.load(Ordering::SeqCst) == client {
                set_owner(Owner::None);
                LEASE_ID.store(0, Ordering::SeqCst);
                REMOTE_CONN.store(0, Ordering::SeqCst);
                *DEADLINE.lock().unwrap() = None;
                ch9329::release_all_reason("api release");
            }
            json!({ "ok": true, "owner": owner().as_str() }).to_string()
        }
        "release_all" => {
            ch9329::release_all_reason("api release_all");
            json!({ "ok": true }).to_string()
        }
        "key" => {
            if let Err(e) = require_lease(client) {
                return e;
            }
            let usage = int(req, "usage");
            if !(1..=0xE7).contains(&usage) {
                return err("bad_request", "usage 需为 1..=231 的 HID 键码");
            }
            let down = req.get("down").and_then(|v| v.as_bool()).unwrap_or(true);
            let press = req.get("press").and_then(|v| v.as_bool()).unwrap_or(false);
            let mods = int(req, "mods").clamp(0, 0xFF) as u8;
            touch(client);
            with_dev(|ch| {
                ch.key(usage as u8, down, press, mods);
                json!({ "ok": true })
            })
        }
        "key_press" => {
            if let Err(e) = require_lease(client) {
                return e;
            }
            let usage = int(req, "usage");
            if !(1..=0xE7).contains(&usage) {
                return err("bad_request", "usage 需为 1..=231 的 HID 键码");
            }
            let mods = int(req, "mods").clamp(0, 0xFF) as u8;
            touch(client);
            with_dev(|ch| {
                // 按下时的修饰位只对这一下有效，结束后恢复原状态，避免 Ctrl 粘住
                let saved = ch.mods();
                ch.key(usage as u8, true, false, mods);
                ch.release_now(usage as u8);
                ch.set_mods(saved);
                json!({ "ok": true })
            })
        }
        "text" => {
            if let Err(e) = require_lease(client) {
                return e;
            }
            let s = req.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let base = int(req, "mods").clamp(0, 0xFF) as u8;
            let mut typed = 0usize;
            let mut skipped = Vec::new();
            for c in s.chars() {
                // 中途被远程抢占就停手，别继续往被控机打字
                if owner() != Owner::Api {
                    return err("preempted", "租约已被远程抢占");
                }
                match ch9329::ascii_usage(c) {
                    Some((usage, shift)) => {
                        let mods = base | if shift { 0x02 } else { 0 };
                        let mut ch = ch9329::CH9329.lock().unwrap();
                        if !ch.is_connected() {
                            return err("not_connected", "CH9329 串口没有打开");
                        }
                        ch.key(usage, true, false, mods);
                        ch.release_now(usage);
                        ch.set_mods(base);
                        drop(ch);
                        typed += 1;
                        std::thread::sleep(Duration::from_millis(12));
                    }
                    None => skipped.push(c.to_string()),
                }
            }
            touch(client);
            json!({ "ok": true, "typed": typed, "skipped": skipped }).to_string()
        }
        "mouse_rel" => {
            if let Err(e) = require_lease(client) {
                return e;
            }
            let dx = int(req, "dx").clamp(-32767, 32767) as i32;
            let dy = int(req, "dy").clamp(-32767, 32767) as i32;
            let buttons = int(req, "buttons").clamp(0, 7) as u8;
            touch(client);
            with_dev(|ch| {
                ch.mouse_rel(buttons, dx, dy);
                json!({ "ok": true })
            })
        }
        "mouse_abs" => {
            if let Err(e) = require_lease(client) {
                return e;
            }
            let x = int(req, "x").clamp(0, 32767) as i32;
            let y = int(req, "y").clamp(0, 32767) as i32;
            let buttons = int(req, "buttons").clamp(0, 7) as u8;
            touch(client);
            with_dev(|ch| {
                ch.mouse_abs(buttons, x, y);
                json!({ "ok": true })
            })
        }
        "wheel" => {
            if let Err(e) = require_lease(client) {
                return e;
            }
            let delta = int(req, "delta").clamp(-32767, 32767) as i32;
            let buttons = int(req, "buttons").clamp(0, 7) as u8;
            touch(client);
            with_dev(|ch| {
                ch.mouse_wheel(buttons, delta);
                json!({ "ok": true })
            })
        }
        _ => err("unknown_op", "未知操作"),
    }
}

fn claim(ttl: Duration, client: u64) -> Value {
    match owner() {
        Owner::Remote => json!({
            "ok": false,
            "error": "busy",
            "owner": "remote",
            "hint": "远程有人正在操作，等他停止操作或断开后再 claim",
        }),
        Owner::Api if LEASE_ID.load(Ordering::SeqCst) != client => json!({
            "ok": false,
            "error": "busy",
            "owner": "api",
            "hint": "另一个脚本正持有租约，等它 release 或 30s 超时",
        }),
        _ => {
            set_owner(Owner::Api);
            REMOTE_CONN.store(0, Ordering::SeqCst);
            LEASE_ID.store(client, Ordering::SeqCst);
            *DEADLINE.lock().unwrap() = Some(Instant::now() + ttl);
            json!({ "ok": true, "owner": "api", "ttl_ms": ttl.as_millis() as u64 })
        }
    }
}

fn touch(client: u64) {
    if owner() == Owner::Api && LEASE_ID.load(Ordering::SeqCst) == client {
        if let Some(d) = DEADLINE.lock().unwrap().as_mut() {
            *d = Instant::now() + DEFAULT_TTL;
        }
    }
}

fn require_lease(client: u64) -> Result<(), String> {
    match owner() {
        Owner::Api if LEASE_ID.load(Ordering::SeqCst) == client => Ok(()),
        Owner::Api => Err(err("busy", "另一个脚本正持有租约")),
        Owner::Remote => Err(err("busy", "远程有人正在操作")),
        Owner::None => Err(err("no_lease", "先发送 {\"op\":\"claim\"} 取得租约")),
    }
}

fn state() -> String {
    let ch = ch9329::CH9329.lock().unwrap();
    let (connected, mods, keys, buttons) = ch.state_bits();
    let media = ch.media();
    let info = ch.device_info();
    let baud = ch.baud();
    drop(ch);
    let lease_left = if owner() == Owner::Api {
        match *DEADLINE.lock().unwrap() {
            Some(d) => d.checked_duration_since(Instant::now()).map(|d| d.as_millis() as u64),
            None => None,
        }
    } else {
        None
    };
    let sock = SOCK_PATH
        .lock()
        .unwrap()
        .as_ref()
        .map(|p| p.to_string_lossy().to_string());
    let (mouse_coalesced, mouse_flushed) = ch9329::mouse_stats();
    let (
        serial_frames,
        serial_errors,
        serial_reconnects,
        serial_acks,
        serial_device_errors,
        last_serial_error,
    ) = ch9329::serial_stats();
    json!({
        "ok": true,
        "connected": connected,
        "owner": owner().as_str(),
        "remote_conn": REMOTE_CONN.load(Ordering::SeqCst),
        "lease_ms_left": lease_left,
        "mods": mods,
        "keys": keys,
        "media": media,
        "buttons": buttons,
        "model": info.map(|i| i.model_text()).unwrap_or("unknown"),
        "firmware": info.map(|i| i.version_text()).unwrap_or_default(),
        "usb_enum": info.map(|i| i.usb_enum).unwrap_or(0),
        "baud": baud,
        "mouse_coalesced": mouse_coalesced,
        "mouse_flushed": mouse_flushed,
        "serial_frames": serial_frames,
        "serial_errors": serial_errors,
        "serial_reconnects": serial_reconnects,
        "serial_acks": serial_acks,
        "serial_device_errors": serial_device_errors,
        "last_serial_error": last_serial_error,
        "sock": sock,
        "preempt": *PREEMPT,
        // 供普通 RustDesk 的 KVM 面板显示
        "device_id": crate::ipc::get_id(),
        "temporary_password": hbb_common::password_security::temporary_password(),
        "permanent_password_set": hbb_common::config::Config::has_permanent_password(),
        "verification_method": hbb_common::config::Config::get_option("verification-method"),
        "kvm_device": std::env::var("VC_KVM_DEVICE").unwrap_or_default(),
        "kvm_width": std::env::var("VC_KVM_WIDTH").ok(),
        "kvm_height": std::env::var("VC_KVM_HEIGHT").ok(),
        "kvm_fps": std::env::var("VC_KVM_FPS").ok(),
        "kvm_format": std::env::var("VC_KVM_FORMAT").unwrap_or_else(|_| "auto".into()),
    })
    .to_string()
}

fn with_dev<F>(f: F) -> String
where
    F: FnOnce(&mut ch9329::Ch9329) -> Value,
{
    let mut ch = ch9329::CH9329.lock().unwrap();
    if !ch.is_connected() {
        return err(
            "not_connected",
            "CH9329 串口没有打开（可能被别的程序占用）",
        );
    }
    f(&mut ch).to_string()
}

fn int(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(|x| x.as_i64()).unwrap_or(0)
}

fn err(code: &str, msg: &str) -> String {
    json!({ "ok": false, "error": code, "detail": msg }).to_string()
}
#[cfg(test)]
mod tests {
    use super::*;

    fn call(op: &str, req: Value) -> Value {
        call_as(op, req, 1)
    }

    fn call_as(op: &str, req: Value, client: u64) -> Value {
        serde_json::from_str(&dispatch(op, &req, client)).unwrap()
    }

    /// 跑成一个测试函数，避免多个测试并行争同一组静态变量。
    #[test]
    fn lease_flow_and_guards() {
        // 没有租约的写操作一律拒绝
        assert_eq!(call("key", json!({ "usage": 4 }))["error"], "no_lease");
        assert_eq!(call("move", json!({}))["error"], "unknown_op");

        // 远程操作中不能拿租约
        set_owner(Owner::Remote);
        REMOTE_CONN.store(1, Ordering::SeqCst);
        assert_eq!(call("claim", json!({}))["error"], "busy");
        on_remote_disconnect(1);
        assert_eq!(owner(), Owner::None);

        // 正常取租约 → 串口没打开时写操作报 not_connected
        let r = call("claim", json!({ "ttl_ms": 60000 }));
        assert_eq!(r["owner"], "api");
        assert_eq!(r["ttl_ms"], 60000);
        assert_eq!(call("key", json!({ "usage": 4 }))["error"], "not_connected");

        // 状态查询能看到自己
        let st = call("state", json!({}));
        assert_eq!(st["owner"], "api");
        assert!(st["lease_ms_left"].as_u64().unwrap() > 0);

        // 参数越界
        assert_eq!(
            call("key", json!({ "usage": 0 }))["error"],
            "bad_request"
        );

        // 远程输入抢占：租约归远程，之后 claim 拿不到
        assert!(on_remote_input(1));
        assert_eq!(owner(), Owner::Remote);
        assert_eq!(
            call("state", json!({}))["remote_conn"],
            1,
            "state 要能看出是哪个连接在操作"
        );
        assert_eq!(call("claim", json!({}))["error"], "busy");

        // 别的连接（观看者/文件传输）断开不能释放正在操作的连接
        on_remote_disconnect(2);
        assert_eq!(owner(), Owner::Remote);
        assert_eq!(
            call("state", json!({}))["remote_conn"],
            1,
            "非 owner 断开不应改变远程 owner"
        );

        // 远程断开后租约清空，脚本可以重新拿
        on_remote_disconnect(1);
        assert_eq!(owner(), Owner::None);
        assert_eq!(call("claim", json!({}))["owner"], "api");

        // 另一个连接不能抢，也不能替别人释放
        assert_eq!(call_as("claim", json!({}), 2)["error"], "busy");
        assert_eq!(call_as("key", json!({ "usage": 4 }), 2)["error"], "busy");
        assert_eq!(call_as("release", json!({}), 2)["owner"], "api");
        assert_eq!(owner(), Owner::Api);
        // 自己续租和释放照常
        assert_eq!(call("renew", json!({}))["owner"], "api");
        assert_eq!(call("release", json!({}))["owner"], "none");
        assert_eq!(owner(), Owner::None);
    }
}
