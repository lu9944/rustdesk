# HID API 第三方调用文档

本文面向需要在本机向被控机注入键盘/鼠标的第三方程序（自动化脚本、测试工具、自研中控等）。

结论：**可以调用，但只能通过本机 Unix socket，不能直接打开 CH9329 串口，也不支持跨机/网络调用。**

---

## 1. 当前部署

| 项 | 值 |
| --- | --- |
| 服务 | `vconsole-server.service` |
| 运行用户 | `vconsole` |
| socket | `/run/video-console/hid.sock` |
| socket 权限 | `0660`，属主/属组 `vconsole:vconsole` |
| CH9329 / CH9329F 串口 | 自动探测（CH9329F 常见 `/dev/ttyACM0`，普通 CH9329 常见 `/dev/ttyUSB*`） |
| 串口速率 | 自动探测；CH9329F 会自动提速到 921600bps，普通 CH9329 最高 115200bps |
| 协议 | Unix `SOCK_STREAM`，UTF-8，一行一个 JSON |
| 认证 | 无；完全依赖 socket 文件权限 |

第三方程序不能直接打开 `/dev/ttyUSB*` / `/dev/ttyACM*`：`serialport` 打开时设置了 `TIOCEXCL`，RustDesk 运行期间第二个进程会拿到 `EBUSY`。即使能打开，CH9329 内部只有一份按键/修饰键/鼠标按键状态，两边会互相覆盖。所以统一走本文的 socket。

查看当前状态：

```bash
ls -l /run/video-console/hid.sock
```

正常应类似：

```text
srw-rw---- 1 vconsole vconsole 0 ... /run/video-console/hid.sock
```

---

## 2. 权限：第三方程序怎么连

### 方案 A：以 `vconsole` 用户运行第三方程序（推荐）

不需要改 socket 权限，也不会把 `vconsole` 的配置目录暴露给其他用户：

```bash
sudo -u vconsole /path/to/your_script.py
```

如果是 systemd 服务：

```ini
[Service]
User=vconsole
Group=vconsole
SupplementaryGroups=video dialout
ExecStart=/path/to/your_script.py
```

### 方案 B：把第三方用户加入 `vconsole` 组

```bash
sudo usermod -aG vconsole youruser
# 重新登录或 newgrp vconsole 后生效
newgrp vconsole
```

注意：`/var/lib/video-console` 是 `vconsole:vconsole 0750`，加入该组后也能读到 RustDesk 配置（包含密钥/密码等敏感信息）。只在你信任该用户时使用。

### 方案 C：临时放宽 socket 权限（不推荐）

```ini
# /etc/systemd/system/vconsole-server.service
Environment=VC_HID_SOCK_MODE=0666
```

然后：

```bash
sudo systemctl daemon-reload
sudo systemctl restart vconsole-server
```

`0666` 意味着本机任何用户都能完全控制被控机键鼠。不要在生产环境使用，也不要把 socket 通过 TCP/HTTP 转发出去。

> 如果需要“专用组”而不是 `vconsole` 组，需要同时调整 service 的 `Group=`、`RuntimeDirectory` 和目录权限，建议单独评估，不要直接改 `chmod 0666`。

---

## 3. 协议基础

- 连接方式：Unix domain socket，`SOCK_STREAM`。
- 编码：UTF-8 文本，一行一个 JSON 对象，以 `\n` 结尾。
- 客户端发请求，服务端回响应；事件会异步插入，所以**不能假设“发一条就一定读到一条响应”**。
- 连接建立后服务端不发送欢迎帧，可以直接发 `state` 或 `ping`。
- 响应成功：`{"ok":true,...}`；失败：`{"ok":false,"error":"...","detail":"..."}`。
- 事件：没有 `ok` 字段，用 `event` 区分，例如：

```json
{"event":"preempted","by":"remote"}
{"event":"lease_expired"}
```

同步客户端建议：发一条请求后循环读行，遇到 `event` 就记录/忽略，直到读到带 `ok` 的响应。不要流水线发送多条请求，因为协议没有请求 ID。

---

## 4. 最小 Python 客户端

```python
#!/usr/bin/env python3
import json
import socket
import time

SOCK = "/run/video-console/hid.sock"


class HID:
    def __init__(self, path=SOCK, timeout=3.0):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(timeout)
        self.sock.connect(path)
        self.file = self.sock.makefile("rwb")

    def close(self):
        try:
            self.file.close()
        finally:
            self.sock.close()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def request(self, op, **kwargs):
        req = {"op": op, **kwargs}
        self.file.write((json.dumps(req, ensure_ascii=False) + "\n").encode())
        self.file.flush()
        while True:
            line = self.file.readline()
            if not line:
                raise EOFError("HID API closed the connection")
            msg = json.loads(line.decode())
            if "event" in msg:
                print("event:", msg)
                continue
            return msg


def main():
    with HID() as hid:
        print("state:", hid.request("state"))

        r = hid.request("claim", ttl_ms=60000)
        print("claim:", r)
        if not r.get("ok"):
            raise SystemExit("claim failed: " + str(r))

        try:
            # 绝对移动 + 左键单击
            hid.request("mouse_abs", x=960, y=540, buttons=0)
            hid.request("mouse_abs", x=960, y=540, buttons=1)
            hid.request("mouse_abs", x=960, y=540, buttons=0)

            # Ctrl+A（usage 0x04 = a，mods 0x01 = 左 Ctrl）
            hid.request("key_press", usage=0x04, mods=0x01)

            # 输入 ASCII 文本（\n 可用）
            hid.request("text", text="hello\n")
        finally:
            hid.request("release")

    print("done")


if __name__ == "__main__":
    main()
```

运行：

```bash
sudo -u vconsole /path/to/this_script.py
```

---

## 5. 租约模型

HID API 允许多个客户端连接，但同一时刻只允许一个来源写键鼠。

| owner | 含义 |
| --- | --- |
| `none` | 空闲，可以 `claim` |
| `remote` | 远程 RustDesk 会话正在操作，脚本默认不能写 |
| `api` | 某个本机脚本持有租约 |

- `claim` 默认租约 30 秒，可传 `ttl_ms`，范围 5–300 秒。
- 每次写操作（`key`/`key_press`/`text`/`mouse_*`/`wheel`）都会把租约续到 30 秒。
- `renew` 显式续租到 30 秒。
- `release` 释放自己的租约并释放按键。
- 客户端 socket 断开时，如果它持有租约，服务端会自动释放它的按键。
- 远程有人操作时默认**人优先**：远程输入会抢占脚本租约，并广播 `{"event":"preempted","by":"remote"}`。
- 想让脚本优先，设置 `VC_HID_PREEMPT=0` 并重启服务；此时脚本持有租约期间远程输入会被丢弃。
- `release_all` 不需要租约，任何连接都能调用，用于紧急复位；它不会改变 owner。

典型流程：

```text
connect → state → claim → 若干输入命令 → release → close
```

`claim` 返回 `busy` 时：

- `owner=remote`：等远程停止/断开，或改用 `VC_HID_PREEMPT=0`。
- `owner=api`：另一个脚本持有租约，等它 `release` 或超时。
- 不要忙等重试；建议退避 0.5–2 秒。

---

## 6. 命令参考

### 6.1 `ping`

```json
{"op":"ping"}
```

```json
{"ok":true,"pong":true}
```

不需要租约。

### 6.2 `state`

```json
{"op":"state"}
```

当前部署实际返回示例：

```json
{
  "ok": true,
  "connected": true,
  "owner": "none",
  "remote_conn": 0,
  "lease_ms_left": null,
  "mods": 0,
  "keys": [0, 0, 0, 0, 0, 0],
  "media": 0,
  "buttons": 0,
  "model": "CH9329F",
  "firmware": "V1.0",
  "usb_enum": 1,
  "baud": 921600,
  "mouse_coalesced": 0,
  "mouse_flushed": 0,
  "serial_frames": 2,
  "serial_errors": 0,
  "serial_reconnects": 0,
  "serial_acks": 2,
  "serial_device_errors": 0,
  "last_serial_error": null,
  "sock": "/run/video-console/hid.sock",
  "preempt": true
}
```

| 字段 | 含义 |
| --- | --- |
| `connected` | CH9329 串口是否已打开且读线程正常 |
| `owner` | `none` / `remote` / `api` |
| `remote_conn` | 最近产生远程输入的连接 id；没有则为 0 |
| `lease_ms_left` | 租约剩余毫秒；非 `api` owner 时为 `null` |
| `mods` | 当前修饰键位图 |
| `keys` | 当前按下的 6 个 HID usage |
| `media` | 当前媒体键位图（CMD 0x03） |
| `buttons` | 当前鼠标按键位图 |
| `model` | `CH9329F` / `CH9329` / `unknown`（GET_INFO 探活） |
| `firmware` | 芯片版本，例如 `V1.0` |
| `usb_enum` | 芯片 USB 端是否已被被控机枚举：1 是 |
| `baud` | 实际连接的波特率 |
| `mouse_coalesced` / `mouse_flushed` | 鼠标移动合并计数 / 实际写出计数 |
| `serial_frames` / `serial_errors` / `serial_reconnects` | 串口帧数 / 写失败次数 / 自动重连次数 |
| `serial_acks` / `serial_device_errors` | 芯片正常应答 / 芯片错误码次数 |
| `last_serial_error` | 最近一次串口错误，正常为 `null` |
| `sock` | 实际 socket 路径 |
| `preempt` | 远程输入是否会抢占脚本 |

不需要租约，也不会续租。

### 6.3 `claim`

```json
{"op":"claim","ttl_ms":60000}
```

```json
{"ok":true,"owner":"api","ttl_ms":60000}
```

失败示例：

```json
{"ok":false,"error":"busy","owner":"remote","hint":"远程有人正在操作，等他停止操作或断开后再 claim"}
```

### 6.4 `renew`

```json
{"op":"renew"}
```

```json
{"ok":true,"owner":"api"}
```

需要持有租约；把剩余时间重置为 30 秒。

### 6.5 `release`

```json
{"op":"release"}
```

```json
{"ok":true,"owner":"none"}
```

- 持有者调用：释放按键，owner 变为 `none`。
- 非持有者调用：不做任何操作，返回当前 owner（仍是 `ok:true`）。

### 6.6 `release_all`

```json
{"op":"release_all"}
```

```json
{"ok":true}
```

立即释放所有键盘键、修饰键和鼠标按键。**不需要租约**，任何连接都可以调用，用于紧急复位/收尾。

注意：

- 不改变租约 owner。
- 会打断正在按住键的其他脚本；只在自己的租约内或紧急情况下使用。

### 6.7 `key`

按住/松开一个键，或发送一次按下+抬起（`press`）。

```json
{"op":"key","usage":26,"down":true,"mods":0}
```

```json
{"ok":true}
```

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `usage` | 是 | HID usage，1–231（0x01–0xE7） |
| `down` | 否 | 默认 `true`：按下；`false`：松开 |
| `press` | 否 | 默认 `false`；`down=false, press=true` 表示一次点击 |
| `mods` | 否 | 修饰键位图，0–255，完整状态 |

行为细节：

- `down=true` 把键加入 6 键数组；已经按住则无变化。数组满 6 个时新键会被忽略。
- `mods` 是完整状态，不是增量；按住组合键时每次都要带当前 `mods`，或直接用 `key_press`。
- `down=false, press=true` 且键未按住时，会先按下再立即抬起，等于一次点击。
- `down=false, press=false` 是普通松开：短按（按住 <250ms）立即上报；按住超过 250ms 的键才进入最多 60ms 的合并窗口。需要立即抬起用 `key_press` 或 `release_all`。
- 修饰键不要用 `usage=0xE0–0xE7` 发送，使用 `mods` 位图。

### 6.8 `key_press`

一次完整的“按下 + 立即抬起”，适合点击和一次性组合键。

```json
{"op":"key_press","usage":4,"mods":1}
```

```json
{"ok":true}
```

- 立即抬起，不经过合并窗口。
- 结束后恢复调用前的修饰键状态，不会把 Ctrl/Shift 粘住。
- `Ctrl+A` = `{"op":"key_press","usage":4,"mods":1}`。

### 6.9 `text`

按 ASCII 逐字符输入。

```json
{"op":"text","text":"Hello, world!\n","mods":0}
```

```json
{"ok":true,"typed":14,"skipped":[]}
```

- 支持可打印 ASCII、`\n`、`\r`、`\t`、退格、Esc；其他字符放进 `skipped`，不会输入。
- 每个字符约 12ms；长文本建议分块，并在块之间 `renew`。
- 不支持中文/emoji/IME。

### 6.10 `mouse_rel`

相对移动。

```json
{"op":"mouse_rel","dx":120,"dy":-40,"buttons":0}
```

```json
{"ok":true}
```

- `dx`/`dy` 夹到 ±32767，再乘灵敏度；总位移夹到 ±10000，按 ±120 分帧。
- `buttons` 是当前鼠标按键状态，0–7；拖拽时每一帧都要带 `buttons:1`。
- 只改变按键、不移动时传 `dx=0, dy=0` 也会发一帧。

### 6.11 `mouse_abs`

绝对定位，默认模式。

```json
{"op":"mouse_abs","x":960,"y":540,"buttons":0}
```

```json
{"ok":true}
```

- `x`/`y` 范围是 `0..kvm_width-1` / `0..kvm_height-1`，默认 1920×1080。
- 内部映射到 CH9329 的 0–4095 绝对坐标。
- `buttons` 是当前鼠标按键状态。
- `VC_KVM_MOUSE=relative` 时，会按与上一次位置之差转成相对移动；首次调用没有参考点，不推荐这种用法。

### 6.12 `wheel`

滚轮。

```json
{"op":"wheel","delta":-3,"buttons":0}
```

```json
{"ok":true}
```

- 正数向上、负数向下。
- 绝对鼠标模式下单次 `delta` 夹到 ±120；相对模式最多 ±480，并按 ±120 分帧。
- **绝对模式调用 `wheel` 前至少先调用一次 `mouse_abs`**，否则内部没有“上一次绝对坐标”，可能把指针带到左上角。

---

## 7. 键码与位图

### 7.1 常用 HID usage

| 键 | usage | 键 | usage |
| --- | --- | --- | --- |
| `a`–`z` | `0x04`–`0x1D` | `1`–`9` | `0x1E`–`0x26` |
| `0` | `0x27` | Enter | `0x28` |
| Esc | `0x29` | Backspace | `0x2A` |
| Tab | `0x2B` | Space | `0x2C` |
| F1–F12 | `0x3A`–`0x45` | Delete | `0x4C` |
| 左/右/上/下 | `0x50`/`0x4F`/`0x52`/`0x51` | Home/End | `0x4A`/`0x4D` |
| 静音 | `0x7F` | 音量 + | `0x80` |
| 音量 - | `0x81` | 播放/暂停 | `0xCD` |
| 上一首 | `0xB6` | 下一首 | `0xB5` |
| F13–F24 | `0x68`–`0x73` | 停止 | `0xB7` |

### 7.2 `mods` 修饰键位图

| 位 | 值 | 键 |
| --- | --- | --- |
| 0 | `0x01` | 左 Ctrl |
| 1 | `0x02` | 左 Shift |
| 2 | `0x04` | 左 Alt |
| 3 | `0x08` | 左 Meta/Win |
| 4 | `0x10` | 右 Ctrl |
| 5 | `0x20` | 右 Shift |
| 6 | `0x40` | 右 Alt |
| 7 | `0x80` | 右 Meta/Win |

例如 `Ctrl+Shift` = `0x03`。

### 7.3 鼠标按键位图

| 位 | 值 | 键 |
| --- | --- | --- |
| 0 | `0x01` | 左键 |
| 1 | `0x02` | 右键 |
| 2 | `0x04` | 中键 |

API 只接受 0–7，即左/右/中三键。

---

## 8. 常见操作配方

以下假设已 `claim` 成功。

### 左键单击

```json
{"op":"mouse_abs","x":960,"y":540,"buttons":0}
{"op":"mouse_abs","x":960,"y":540,"buttons":1}
{"op":"mouse_abs","x":960,"y":540,"buttons":0}
```

### 双击

两次间隔约 80–120ms：

```json
{"op":"mouse_abs","x":960,"y":540,"buttons":1}
{"op":"mouse_abs","x":960,"y":540,"buttons":0}
{"op":"mouse_abs","x":960,"y":540,"buttons":1}
{"op":"mouse_abs","x":960,"y":540,"buttons":0}
```

### 拖拽

```json
{"op":"mouse_abs","x":400,"y":300,"buttons":1}
{"op":"mouse_abs","x":800,"y":500,"buttons":1}
{"op":"mouse_abs","x":800,"y":500,"buttons":0}
```

### 输入文本

```json
{"op":"text","text":"Hello\n"}
```

### 快捷键

`Ctrl+A`：

```json
{"op":"key_press","usage":4,"mods":1}
```

`Ctrl+Alt+Del` 不在 HID API 的 `key` 接口里；可以发 Delete 并在 `mods` 里带 Ctrl+Alt：

```json
{"op":"key_press","usage":76,"mods":5}
```

（`76` = `0x4C` Delete，`5` = Ctrl(1) + Alt(4)。）

### 按住一个键

```json
{"op":"key","usage":0x04,"down":true,"mods":0}
{"op":"key","usage":0x04,"down":false,"mods":0}
```

### 滚轮

```json
{"op":"mouse_abs","x":960,"y":540,"buttons":0}
{"op":"wheel","delta":-3,"buttons":0}
```

---

## 9. 错误码与排查

| `error` | 含义 | 处理 |
| --- | --- | --- |
| `no_lease` | 没先 `claim` | 先 `claim` |
| `busy` | 远程或另一个脚本持有租约 | 等对方释放/超时，或调整 `VC_HID_PREEMPT` |
| `not_connected` | CH9329 串口没打开 | 检查串口/by-id/权限；看日志 |
| `bad_request` | `usage` 越界等 | 检查参数 |
| `bad_json` | 不是合法 JSON | 检查换行/转义 |
| `unknown_op` | `op` 不存在 | 检查拼写 |
| `preempted` | `text` 过程中租约被远程抢占 | 停止，重新 `claim` |

排障：

- socket 找不到：确认 `vconsole-server` 在跑，`state` 里的 `sock` 是实际路径。
- `Permission denied`：当前用户不在 socket 属组；用 `sudo -u vconsole` 或按第 2 节加组。
- `not_connected`：看 `state.connected`、`serial_errors`、`last_serial_error`；串口支持后台重连，拔插后等几秒。
- `busy`：看 `state.owner` 和 `remote_conn`。
- 按键/鼠标卡住：发 `{"op":"release_all"}`；检查脚本是否在按住键后异常退出。

---

## 10. 安全边界

- socket 没有认证：**能连上就等于能完全控制被控机的键盘和鼠标**。
- 不要通过 TCP/HTTP 转发 socket，不要把 socket 放进所有人可写的目录。
- 尽量用 `sudo -u vconsole` 或专用低权限用户运行脚本。
- 不建议把 `VC_HID_SOCK_MODE` 设为 `0666`。
- 远程输入默认优先；脚本长时间自动化时注意 `preempted` 事件，并在被抢占后重新 `claim`。

---

## 11. 参考

- 完整协议、更多键码和底层细节：`docs/hid-api.md`
- socket 服务与租约：`src/server/hid_api.rs`
- CH9329 帧格式与按键状态机：`src/server/ch9329.rs`
- 远程输入接入：`src/server/connection.rs`、`src/server/input_service.rs`
- 采集源：`libs/scrap/src/common/kvm.rs`