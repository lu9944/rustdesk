//! KVM 面板状态：普通 RustDesk 进程查询本地采集卡、CH9329 和 KVM agent。
//!
//! KVM agent 仍是独立的 RustDesk 设备（独立进程/设备 ID），这里只负责：
//! - 探测 PCIe/USB 采集卡；
//! - 通过 `/run/video-console/hid.sock` 读取 CH9329/agent 状态；
//! - 通过 systemd 启停 `vconsole-server`，供桌面端开关使用。

use hbb_common::log;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::time::{Duration, Instant};

const DEFAULT_SOCK: &str = "/run/video-console/hid.sock";
const SERVICE: &str = "vconsole-server";

/// agent 的 HID socket 路径；优先使用环境变量，保持和 HID API 一致。
fn sock_path() -> String {
    std::env::var("VC_HID_SOCK")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_SOCK.to_owned())
}

/// 向 KVM agent 发一条命令并读取 JSON 应答；agent 未运行时返回 None。
fn agent_call(req: Value) -> Option<Value> {
    let mut stream = UnixStream::connect(sock_path()).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(800)))
        .ok()?;
    stream
        .set_write_timeout(Some(Duration::from_millis(800)))
        .ok()?;
    stream
        .write_all(format!("{req}\n").as_bytes())
        .ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

/// 查询 KVM agent 的 `state`；agent 未运行时返回 None。
fn query_agent() -> Option<Value> {
    agent_call(json!({ "op": "state" }))
}

fn service_active() -> bool {
    Command::new("systemctl")
        .args(["is-active", "--quiet", SERVICE])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn capture_status(agent: Option<&Value>) -> Value {
    let device = scrap::kvm::detect_capture_device();
    let name = device
        .as_deref()
        .map(scrap::kvm::device_name)
        .unwrap_or_default();
    let usb = device
        .as_deref()
        .map(scrap::kvm::is_usb_device)
        .unwrap_or(false);
    let _ = agent;
    json!({
        "device": device,
        "name": name,
        "usb": usb,
        "format": if usb { "mjpg" } else { "yuyv" },
    })
}

fn hid_status(agent: Option<&Value>) -> Value {
    let Some(agent) = agent else {
        return json!({ "connected": false });
    };
    json!({
        "connected": agent.get("connected").cloned().unwrap_or(Value::Bool(false)),
        "model": agent.get("model").cloned().unwrap_or(Value::Null),
        "firmware": agent.get("firmware").cloned().unwrap_or(Value::Null),
        "usb_enum": agent.get("usb_enum").cloned().unwrap_or(Value::Null),
        "baud": agent.get("baud").cloned().unwrap_or(Value::Null),
        "temporary_password": agent.get("temporary_password").cloned().unwrap_or(Value::Null),
        "permanent_password_set": agent.get("permanent_password_set").cloned().unwrap_or(Value::Bool(false)),
        "verification_method": agent.get("verification_method").cloned().unwrap_or(Value::Null),
        "owner": agent.get("owner").cloned().unwrap_or(Value::Null),
        "remote_conn": agent.get("remote_conn").cloned().unwrap_or(Value::Null),
        "lease_ms_left": agent.get("lease_ms_left").cloned().unwrap_or(Value::Null),
        "serial_frames": agent.get("serial_frames").cloned().unwrap_or(Value::Null),
        "serial_device_errors": agent.get("serial_device_errors").cloned().unwrap_or(Value::Null),
        "last_serial_error": agent.get("last_serial_error").cloned().unwrap_or(Value::Null),
    })
}

fn status_value() -> Value {
    let agent = query_agent();
    let active = agent.is_some() || service_active();
    json!({
        "supported": true,
        "available": scrap::kvm::detect_capture_device().is_some(),
        "service_active": active,
        "device_id": agent
            .as_ref()
            .and_then(|a| a.get("device_id"))
            .and_then(|v| v.as_str())
            .unwrap_or_default(),
        "capture": capture_status(agent.as_ref()),
        "hid": hid_status(agent.as_ref()),
        "config": {
            "width": agent.as_ref().and_then(|a| a.get("kvm_width")).cloned().unwrap_or(Value::Null),
            "height": agent.as_ref().and_then(|a| a.get("kvm_height")).cloned().unwrap_or(Value::Null),
            "fps": agent.as_ref().and_then(|a| a.get("kvm_fps")).cloned().unwrap_or(Value::Null),
            "format": agent.as_ref().and_then(|a| a.get("kvm_format")).cloned().unwrap_or(Value::Null),
        },
    })
}

/// 桌面端 KVM 面板轮询的 JSON 状态。
pub fn status_json() -> String {
    status_value().to_string()
}

fn op_result(resp: Option<Value>) -> String {
    let err = match resp {
        Some(v) if v.get("ok").and_then(|b| b.as_bool()) == Some(true) => None,
        Some(v) => v
            .get("error")
            .and_then(|e| e.as_str())
            .map(|s| s.to_owned()),
        None => Some("KVM agent 未运行".to_owned()),
    };
    let mut value = status_value();
    if let Some(e) = err {
        value["error"] = json!(e);
    }
    value.to_string()
}

/// 设置 KVM agent 的永久连接密码（由 agent 写入自己的配置）。
pub fn set_password(password: &str) -> String {
    op_result(agent_call(
        json!({ "op": "set_password", "password": password }),
    ))
}

/// 重新生成 KVM agent 的一次性密码。
pub fn update_temporary_password() -> String {
    op_result(agent_call(json!({ "op": "update_password" })))
}

fn systemctl(action: &str) -> Result<(), String> {
    // GUI 一般以普通用户运行；机器已配置免密 sudo。若当前是 root，直接调用。
    if Command::new("systemctl")
        .args([action, SERVICE])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        return Ok(());
    }
    let status = Command::new("sudo")
        .args(["-n", "systemctl", action, SERVICE])
        .status()
        .map_err(|e| format!("sudo 启动失败: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("systemctl {action} {SERVICE} 失败（退出码 {:?}）", status.code()))
    }
}

/// 启动/停止 KVM agent，并等待 socket 状态切换。
pub fn set_enabled(enabled: bool) -> String {
    let action = if enabled { "start" } else { "stop" };
    let result = systemctl(action);
    if let Err(e) = &result {
        log::warn!("KVM toggle: {action} {SERVICE}: {e}");
    }
    // 等 agent 的 socket 真正出现/消失，避免 UI 立刻回读旧状态。
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        let running = query_agent().is_some();
        if running == enabled {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let mut value = status_value();
    value["toggled"] = json!(result.is_ok());
    if let Err(e) = result {
        value["error"] = json!(e);
    }
    value.to_string()
}