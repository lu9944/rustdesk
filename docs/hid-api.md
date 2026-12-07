# CH9329 / CH9329F HID API 使用文档

面向需要在 KVM 主机上注入键鼠的第三方程序（自动化脚本、测试工具、自研中控等）。

本文对应 `kvm` 分支的实现：

- 接口实现：`src/server/hid_api.rs`
- 串口协议与按键状态机：`src/server/ch9329.rs`
- 采集源：`libs/scrap/src/common/kvm.rs`

---

## 1. 整体结构

KVM 模式下，RustDesk 同时承担三件事：

```text
                        ┌──────────────────────────────┐
   RustDesk 控制端 ────▶│ rustdesk --server (VC_KVM=1) │
                        │                              │
                        │  采集卡 /dev/video0 ──▶ 视频 │
                        │  CH9329F /dev/ttyACM0 ─▶ 被控机键鼠 │
                        └──────────────┬───────────────┘
                                       │ Unix socket，行分隔 JSON
                        ┌──────────────▼───────────────┐
                        │ 第三方程序（本机）            │
                        └──────────────────────────────┘
```

- 被控机通过 USB 看到的是 CH9329/CH9329F 模拟出来的键盘和鼠标。
- RustDesk 进程独占 CH9329 串口，同时接受远程观众和本机脚本的输入。
- 本机第三方程序**不能直接打开串口**，只能通过本文描述的 Unix socket 注入。

## 2. 为什么不能直接打开 `/dev/ttyUSB0` / `/dev/ttyACM0`

`serialport` 打开串口时会设置 `TIOCEXCL`（独占）。RustDesk 运行期间，第二个进程再 `open()` 会直接得到 `EBUSY`。

即使能打开，也会有两个问题：

1. CH9329 内部只有一份按键/修饰键/鼠标按键状态。两个进程各发各的报文会互相覆盖，出现“Ctrl 卡住”“鼠标键抬不起来”。
2. 远程观众和本机脚本需要仲裁，不能让两边同时写。

所以第三方程序统一走 HID API：

- 报文由 RustDesk 串行化后逐帧写出，不会交织；
- 用「租约」决定当前谁能操作；
- 脚本崩溃/断线/超时后，RustDesk 会自动释放按键，避免被控机卡键。

## 3. 启用前提

1. RustDesk 使用带 `kvm` feature 的构建，运行在 Linux 上，并以服务端模式启动。
2. 进程环境变量 `VC_KVM=1`（必须由启动环境设置，配置文件里的 `kvm-*` 不能代替它）。
3. CH9329 / CH9329F 已连接。串口可以显式配置，也可以留空自动扫描：

```bash
# CH9329F 常见路径与速率；首次连接会通过 GET_INFO 自动识别
VC_KVM=1 \
VC_KVM_SERIAL=/dev/ttyACM0 \
VC_KVM_BAUD=921600 \
./rustdesk --server

# 也可以完全交给自动探测：
VC_KVM=1 ./rustdesk --server
```

也可以在 RustDesk 配置文件的 `[options]` 中设置（服务启动时由 `kvm_apply_options()` 写入环境变量，非空时优先于同名环境变量）：

```toml
[options]
kvm-device = "auto"                # auto/留空 = 扫描采集卡；也可固定 /dev/videoN
kvm-width = "1920"                 # 请求分辨率；驱动会在 CPU 上缩放到该尺寸
kvm-height = "1080"
kvm-fps = ""                       # 留空/0 = 跟随 HDMI 输入帧率
kvm-format = "auto"                # auto/留空 = PCIe 先 YUYV、USB 先 MJPG，失败再回退
kvm-full-range = "1"               # PCIe 卡输出 Full Range，需要重新标记
kvm-serial = ""                    # 留空/路径不存在时自动扫描
kvm-baud = "921600"                # 首选速率，自动探测会继续尝试其他速率
kvm-auto-baud = "1"                # 1=自动探测；探测到 CH9329F 时自动提速到 921600
kvm-mouse = "absolute"   # absolute（默认）或 relative
kvm-release-merge-ms = "60"  # 松开合并窗口，10–200ms
kvm-acceleration = "0.0"     # 相对鼠标加速，0 = 关闭
kvm-auto-resolution = "0"    # 1 = 用采集卡实际帧尺寸更新绝对坐标
```

画面侧：PCIe 卡由 `hwsvideo` 驱动提供 `/dev/video*`，像素格式为 YUYV，
管线为 `v4l2src → capsfilter → capssetter(Full Range) → videoconvert(RGBA)`；
不需要 X11 / Wayland。运行 RustDesk 的用户需要对 `/dev/video*` 有读写权限
（通常加入 `video` 组）。

`kvm-device` 留空或设为 `auto` 时，启动会扫描 `/sys/class/video4linux`，
优先选择 `hwsvideo`/PCIe、`UVC`/USB 采集卡，普通摄像头排在最后；
`kvm-format` 留空或设为 `auto` 时，PCIe 卡先试 YUYV、USB 卡先试 MJPG，
管线 3 秒内收不到首帧就自动换下一种格式。固定设备/格式时直接填具体值即可，
显式配置只尝试该设备/格式。

串口设备建议使用 `/dev/serial/by-id/...` 稳定路径；CH9329F 通常枚举为
`/dev/ttyACM*`，普通 CH9329 常见 `/dev/ttyUSB*`。运行 RustDesk 的用户需要对
串口有读写权限（通常加入 `dialout` 组）。

### 3.0 CH9329 与 CH9329F 的差异

- 连接时先发 `GET_INFO`（CMD 0x01）探活：`variant == 0x46`（'F'）即 CH9329F。
- CH9329F 支持 921600bps；普通 CH9329 最高 115200bps。
- 自动模式下按“首选速率 → 921600 → 115200 → 57600 → 9600”依次尝试。
- 在低于 921600 的速率上发现 CH9329F 时，会读出 50 字节配置、把波特率字段
  改成 921600、写回并复位芯片；配置保存在芯片 flash，后续启动直接高速连接。
- 自动提速失败会把旧波特率写回去，并按原速率继续使用；可用
  `kvm-auto-baud = "0"` 完全关闭探测/提速，严格使用 `kvm-baud`。
- CH9329F 的配置应答有一个固件怪癖：`LEN` 仍为 50，但实际返回 65 字节数据；
  读取逻辑同时兼容 50/65 字节。
- 运行时会排空芯片 ACK，避免高速模式下应答堆积；错误码计入
  `serial_device_errors`。

### 3.1 socket 路径

服务启动时按以下顺序尝试绑定，成功即停止，日志里会打印实际路径：

1. `$VC_HID_SOCK`
2. `/run/video-console/hid.sock`
3. `$HOME/.video-console-hid.sock`
4. `$TMPDIR/video-console-hid.sock`（通常是 `/tmp/video-console-hid.sock`）

建议的生产环境做法是指定固定路径：

```bash
VC_HID_SOCK=/run/video-console/hid.sock
```

路径在服务启动时确定，运行中不会改变。客户端也可以先连上后调用 `state`，返回里的 `sock` 字段就是实际路径。

### 3.2 权限

- socket 默认权限 `0660`，可以用 `VC_HID_SOCK_MODE=0666` 之类的八进制值修改。
- socket 的属主/属组继承 RustDesk 进程；如果目录是接口自己新建的，会设为 `2775`（组读写 + setgid）。
- 第三方程序和 RustDesk 不是同一个用户时，推荐预先建好目录并设置组：

```bash
sudo groupadd --system vc-hid
sudo usermod -aG vc-hid youruser        # 第三方程序运行用户
sudo install -d -m 2775 -g vc-hid /run/video-console
```

之后 RustDesk 在该目录下创建的 socket 会继承 `vc-hid` 组，组内用户即可连接。

> 安全提示：能连接这个 socket 就等于能完全控制被控机的键盘和鼠标。它没有任何认证，不要通过 TCP 转发、不要把 socket 放到所有人可写的目录，也不要把 `VC_HID_SOCK_MODE` 设成 `0666` 除非你明确知道风险。

## 4. 传输协议

- Unix domain socket，`SOCK_STREAM`。
- UTF-8 文本，**一行一个 JSON 对象**，以 `\n` 结尾；JSON 字符串里的换行必须写成 `\n`，不能直接换行。
- 客户端发请求，服务端回响应；事件会异步插入，所以**不能假设“发一条就一定读到一条响应”**。
- 连接建立后服务端不发送欢迎帧，客户端可以直接发 `state` 或 `ping`。

请求：

```json
{"op":"state"}
```

响应：

```json
{"ok":true,"connected":true,"owner":"none","remote_conn":0,"lease_ms_left":null,
 "mods":0,"keys":[0,0,0,0,0,0],"media":0,"buttons":0,
 "model":"CH9329F","firmware":"V1.0","usb_enum":1,"baud":921600,
 "mouse_coalesced":0,"mouse_flushed":0,
 "serial_frames":0,"serial_errors":0,"serial_reconnects":0,
 "serial_acks":0,"serial_device_errors":0,"last_serial_error":null,
 "sock":"/run/video-console/hid.sock","preempt":true}
```

事件（没有 `ok` 字段，用 `event` 区分）：

```json
{"event":"preempted","by":"remote"}
{"event":"lease_expired"}
```

### 4.1 最小客户端（Python）

```python
#!/usr/bin/env python3
import json
import socket


class HidClient:
    def __init__(self, path="/run/video-console/hid.sock", timeout=5):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(timeout)
        self.sock.connect(path)
        self.buf = b""
        self.events = []

    def _read_line(self):
        while b"\n" not in self.buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise ConnectionError("HID API 连接已关闭")
            self.buf += chunk
        line, self.buf = self.buf.split(b"\n", 1)
        return json.loads(line.decode("utf-8"))

    def call(self, op, **kwargs):
        req = {"op": op, **kwargs}
        self.sock.sendall((json.dumps(req, separators=(",", ":")) + "\n").encode())
        while True:
            msg = self._read_line()
            if "event" in msg:
                self.events.append(msg)   # preempted / lease_expired
                continue
            return msg

    def close(self):
        self.sock.close()


if __name__ == "__main__":
    hid = HidClient()
    print(hid.call("state"))
    print(hid.call("claim", ttl_ms=60000))
    hid.call("key_press", usage=0x04, mods=0x01)  # Ctrl+A
    hid.call("text", text="hello from hid api\n")
    hid.call("mouse_abs", x=960, y=540)
    hid.call("release")
    hid.close()
```

### 4.2 命令行快速验证

```bash
python3 - <<'PY'
import json, socket
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect("/run/video-console/hid.sock")
s.sendall(b'{"op":"state"}\n')
print(s.recv(4096).decode())
PY
```

## 5. 租约模型

CH9329 只有一份全局状态，所以同一时刻只允许一个来源写：

| owner | 含义 |
| --- | --- |
| `none` | 空闲 |
| `remote` | RustDesk 远程有人操作过，直到该连接断开 |
| `api` | 某个本机脚本持有租约 |

### 5.1 基本流程

```text
connect → claim → (key / mouse / text ...) → release → close
                 ↑                              │
                 └──────── renew / 任意写操作 ───┘
```

- `claim` 获取租约，默认 30 秒，`ttl_ms` 可指定 5000–300000。
- 参数校验通过的 `key`、`key_press`、`mouse_*`、`wheel` 和 `renew` 会把剩余时间重置为 **30 秒**；`text` 在整段完成后重置；`state`、`ping` 不会（注意：不是重置成 claim 时指定的 TTL）。
- `state`、`ping` **不会**续租。
- 超时后看门狗（500ms 周期）会调用 `release_all()`，广播 `lease_expired`，owner 变为 `none`。
- 脚本进程退出/连接断开时，如果它持有租约，服务端会释放按键并把 owner 置为 `none`。

### 5.2 远程抢占

默认「人优先」：

- 远程观众一旦产生真实的键鼠事件，如果当前是 `api` 租约，服务端会：
  1. 立即释放脚本按下的所有键和鼠标键；
  2. 广播 `{"event":"preempted","by":"remote"}`；
  3. 把 owner 设为 `remote`。
- 之后脚本的写操作会得到 `busy`，`claim` 也会得到 `busy`。
- owner 为 `remote` 后是**粘性**的：远程即使停止操作，也要等该远程连接断开，owner 才会回到 `none`。脚本应在收到 `preempted` 后停止操作，等远程断开后再重新 `claim`。

如果希望脚本持有租约时**拒绝**远程输入（远程画面里能看到但操作无效），启动时设置：

```bash
VC_HID_PREEMPT=0
```

此时远程事件会被直接丢弃，owner 保持 `api`，直到脚本 `release`、超时或断线。

### 5.3 多个脚本

- 同一时刻只有一个脚本能持有租约。
- 其他脚本的 `claim` 返回 `busy`，带 `owner` 和 `hint`。
- 只有持有租约的连接能写、`renew`、`release`。
- 非持有者调用 `release` 不会释放别人的租约，只返回当前 owner。
- `release_all` 是例外：任何连接都能调用，见下文。

## 6. 命令参考

所有请求都是 JSON 对象，`op` 必填。成功响应包含 `"ok": true`；失败响应包含 `"ok": false` 和 `error`。

### 6.1 `ping`

```json
{"op":"ping"}
```

```json
{"ok":true,"pong":true}
```

不需要租约，用于探活。

### 6.2 `state`

```json
{"op":"state"}
```

```json
{
  "ok": true,
  "connected": true,
  "owner": "api",
  "lease_ms_left": 28431,
  "mods": 1,
  "keys": [4,0,0,0,0,0],
  "media": 0,
  "buttons": 0,
  "model": "CH9329F",
  "firmware": "V1.0",
  "usb_enum": 1,
  "baud": 921600,
  "device_id": "1772879437",
  "temporary_password": "vc79zh",
  "permanent_password_set": true,
  "verification_method": "",
  "kvm_device": "auto",
  "kvm_width": "1920",
  "kvm_height": "1080",
  "kvm_fps": "60",
  "kvm_format": "auto",
  "mouse_coalesced": 0,
  "mouse_flushed": 0,
  "serial_frames": 0,
  "serial_errors": 0,
  "serial_reconnects": 0,
  "serial_acks": 0,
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
| `lease_ms_left` | 租约剩余毫秒；非 `api` owner 时为 `null` |
| `mods` | 当前修饰键位图（见第 7 节） |
| `keys` | 当前按下的 6 个 HID usage，未占用为 0 |
| `media` | 当前媒体键位图（CMD 0x03） |
| `buttons` | 当前鼠标按键位图：左 1 / 右 2 / 中 4 |
| `model` | `CH9329F` / `CH9329` / `unknown`（GET_INFO 探活结果） |
| `firmware` | 芯片版本，例如 `V1.0` |
| `usb_enum` | 芯片 USB 端是否已被被控机枚举：1 是 |
| `baud` | 实际连接的波特率 |
| `device_id` | KVM agent 的 RustDesk 设备 ID |
| `temporary_password` | 当前一次性密码（面板显示，可刷新） |
| `permanent_password_set` | 是否已设置永久密码（只存哈希，不能反显） |
| `verification_method` | `""`（一次性 + 永久都可用）/ `use-permanent-password` / `use-temporary-password` |
| `kvm_device` | 采集设备配置（`auto` 或 `/dev/videoN`） |
| `kvm_width` / `kvm_height` / `kvm_fps` | 采集目标分辨率/帧率 |
| `kvm_format` | 像素格式配置（`auto` / `yuyv` / `mjpg` …） |
| `serial_acks` | 芯片正常应答帧数 |
| `serial_device_errors` | 芯片返回错误码（0xE1–0xE6）的次数 |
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

- `ttl_ms` 可省略，默认 30000；会被夹到 5000–300000。
- 当前连接已经持有租约时再次 `claim` 会按新 TTL 续期。

### 6.4 `renew`

```json
{"op":"renew"}
```

```json
{"ok":true,"owner":"api"}
```

需要持有租约。把剩余时间重置为 30 秒。

### 6.5 `release`

```json
{"op":"release"}
```

```json
{"ok":true,"owner":"none"}
```

- 持有者调用：释放所有按键，owner 变为 `none`。
- 非持有者调用：不做任何操作，返回当前 owner（仍是 `ok: true`）。

### 6.6 `release_all`

```json
{"op":"release_all"}
```

```json
{"ok":true}
```

立即释放所有键盘键、修饰键和鼠标按键。**不需要租约**，任何连接都可以调用，用于紧急复位/收尾。

注意：

- 它不会改变租约 owner（如果当前是 `api`，仍然是 `api`）；
- 如果另一个脚本正在按住键，调用它会打断对方，请只在自己的租约内或紧急情况下使用。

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
| `mods` | 否 | 修饰键位图，0–255 |

行为细节：

- `down=true` 把键加入 6 键数组；已经按住则无变化。数组满 6 个时新键会被忽略。
- `mods` 是**完整状态**而不是增量：`key` 每次调用都会把芯片的修饰键设置为该值（松开时也一样）。按住组合键时请每次带上当前 `mods`，或者直接用 `key_press`。
- `down=false, press=true`（且该键当前没被按住）会先按下再立即抬起，等于一次点击；如果键已经按住，则什么都不做（用于兼容客户端自动重复）。
- `down=false, press=false` 是普通松开：短按（按住 <250ms）立即上报；按住超过 250ms 的键才进入最多 60ms 的合并窗口，用于把 Linux 客户端的「松开+按下」自动重复对合并成长按。需要立即抬起时用 `key_press` 或 `release_all`。
- `down=true` 和 `press=true` 同时出现时按 `down` 处理。
- 修饰键不要用 `usage=0xE0–0xE7` 发送，使用 `mods` 位图。
- 媒体键（`0x7F` 静音、`0x80` 音量+、`0x81` 音量-、`0xCD` 播放/暂停、`0xB5` 下一首、`0xB6` 上一首、`0xB7` 停止）会自动走 CH9329 的 CMD 0x03 媒体报文，不会进入 6 键数组；`key_press` 同样适用。

### 6.8 `key_press`

一次完整的「按下 + 立即抬起」，适合点击和一次性组合键。

```json
{"op":"key_press","usage":4,"mods":1}
```

```json
{"ok":true}
```

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `usage` | 是 | HID usage，1–231 |
| `mods` | 否 | 本次按键期间使用的修饰键位图 |

特点：

- 立即抬起，不经过 60ms 合并窗口，适合打字和单次快捷键。
- 结束后会恢复调用前的修饰键状态，不会把 Ctrl/Shift 粘住。
- `mods` 只对这一次按键有效。

示例：`Ctrl+A` 就是 `{"op":"key_press","usage":4,"mods":1}`。

### 6.9 `text`

按 ASCII 逐字符输入。

```json
{"op":"text","text":"Hello, world!\n","mods":0}
```

```json
{"ok":true,"typed":14,"skipped":[]}
```

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `text` | 是 | 要输入的字符串 |
| `mods` | 否 | 基础修饰键位图，会与 Shift 组合 |

说明：

- 支持可打印 ASCII、`\n`、`\r`、`\t`、退格、Esc；其他字符会放进 `skipped` 返回，不会输入。
- 每个字符间隔约 12ms，长文本会比较慢。
- 租约只在整段文本结束后才续期；非常长的文本可能在中途租约到期。建议分块发送，或先 `claim` 较大的 TTL 并在块之间 `renew`。
- 中文/emoji 等非 ASCII 字符无法通过这个接口输入（没有 IME 支持）。

### 6.10 `mouse_rel`

相对移动，适合游戏、拖拽和无法确定绝对分辨率的场景。

```json
{"op":"mouse_rel","dx":120,"dy":-40,"buttons":0}
```

```json
{"ok":true}
```

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `dx` / `dy` | 否 | 相对位移，会被夹到 ±32767，再乘灵敏度 |
| `buttons` | 否 | **当前**鼠标按键状态位图，0–7 |

说明：

- 单次调用总位移会被夹到 ±10000（乘灵敏度之后），并按 ±120 分帧发送。
- `buttons` 是无状态的：每次都要传当前按下的键。例如拖拽时每一帧都要带 `buttons:1`。
- 只改变按键、不移动时传 `dx=0, dy=0` 也会发一帧。

### 6.11 `mouse_abs`

绝对定位，默认模式。

```json
{"op":"mouse_abs","x":960,"y":540,"buttons":0}
```

```json
{"ok":true}
```

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `x` / `y` | 是 | 坐标，范围是 `0..kvm_width-1` / `0..kvm_height-1` |
| `buttons` | 否 | 当前鼠标按键状态位图，0–7 |

说明：

- 坐标空间是采集/被控机分辨率，由 `kvm-width` / `kvm-height` 决定（默认 1920×1080）。被控机实际分辨率不一致时，指针会按比例偏移。
- 内部会映射到 CH9329 的 0–4095 绝对坐标。
- `VC_KVM_MOUSE=relative` 时，这个命令会按“与上一次位置之差”转成相对移动；首次调用没有参考点，不推荐这种用法。相对场景请直接用 `mouse_rel`。

### 6.12 `wheel`

滚轮。

```json
{"op":"wheel","delta":-3,"buttons":0}
```

```json
{"ok":true}
```

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `delta` | 否 | 正数向上、负数向下；绝对值越大滚动越多 |
| `buttons` | 否 | 当前鼠标按键状态位图，0–7 |

说明：

- 绝对鼠标模式下，单次 `delta` 会被夹到 ±120。
- 相对鼠标模式下，单次最多 ±480，并按 ±120 分帧。
- **绝对模式下，调用 `wheel` 前至少先调用一次 `mouse_abs`**，否则内部没有“上一次绝对坐标”，会把滚轮帧发到 (0,0)，可能让指针跳到左上角。
- 只滚轮、不移动的脚本，建议使用 `VC_KVM_MOUSE=relative`。

### 6.13 `update_password`

重新生成 KVM agent 的一次性密码。

```json
{"op":"update_password"}
```

返回新的 `state`，其中 `temporary_password` 已更新。不需要租约。

### 6.14 `set_password`

设置 KVM agent 的永久连接密码。

```json
{"op":"set_password","password":"my-secret"}
```

```json
{"ok": true, "temporary_password": "...", "permanent_password_set": true, ...}
```

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `password` | 是 | 新永久密码，不能为空 |

说明：

- 永久密码只以哈希形式保存在 agent 自己的配置里，**不能通过 API 反显**；面板显示“Permanent: Set”，并可再次覆盖设置。
- 设置成功后会把 `verification-method` 恢复为默认（一次性 + 永久都可用）。
- 该命令不需要租约；socket 文件权限就是访问控制。

## 7. 键码与坐标参考

### 7.1 常用 HID usage

完整表见 USB HID Usage Tables（Keyboard/Keypad Page 0x07）。

| 键 | usage | 键 | usage |
| --- | --- | --- | --- |
| `a`–`z` | `0x04`–`0x1D` | `1`–`9` | `0x1E`–`0x26` |
| `0` | `0x27` | Enter | `0x28` |
| Esc | `0x29` | Backspace | `0x2A` |
| Tab | `0x2B` | Space | `0x2C` |
| `-` | `0x2D` | `=` | `0x2E` |
| `[` | `0x2F` | `]` | `0x30` |
| `\` | `0x31` | `;` | `0x33` |
| `'` | `0x34` | `` ` `` | `0x35` |
| `,` | `0x36` | `.` | `0x37` |
| `/` | `0x38` | Caps Lock | `0x39` |
| F1–F12 | `0x3A`–`0x45` | Print Screen | `0x46` |
| Scroll Lock | `0x47` | Pause | `0x48` |
| Insert | `0x49` | Home | `0x4A` |
| Page Up | `0x4B` | Delete | `0x4C` |
| End | `0x4D` | Page Down | `0x4E` |
| Right | `0x4F` | Left | `0x50` |
| Down | `0x51` | Up | `0x52` |
| Num Lock | `0x53` | Numpad `/` | `0x54` |
| Numpad `*` | `0x55` | Numpad `-` | `0x56` |
| Numpad `+` | `0x57` | Numpad Enter | `0x58` |
| Numpad 1–9 | `0x59`–`0x61` | Numpad 0 | `0x62` |
| Numpad `.` | `0x63` | Numpad `=` | `0x67` |
| 静音 | `0x7F` | 音量 + | `0x80` |
| 音量 - | `0x81` | 播放/暂停 | `0xCD` |
| 上一首 | `0xB6` | 下一首 | `0xB5` |
| 停止 | `0xB7` | F13–F24 | `0x68`–`0x73` |

> `Ctrl+Alt+Del`、`LockScreen`（Win+L）由 KVM 模式内部展开成组合键，不经过 `key` 接口。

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

多个修饰键相加即可，例如 `Ctrl+Shift` = `0x03`。

### 7.3 鼠标按键位图

| 位 | 值 | 键 |
| --- | --- | --- |
| 0 | `0x01` | 左键 |
| 1 | `0x02` | 右键 |
| 2 | `0x04` | 中键 |

API 只接受 0–7，即左/右/中三键；侧键不在当前接口范围内。

## 8. 常见操作配方

以下示例都假设已经 `claim` 成功，并持有租约。

### 8.1 左键单击

```json
{"op":"mouse_abs","x":960,"y":540,"buttons":1}
{"op":"mouse_abs","x":960,"y":540,"buttons":0}
```

先移动再按下/抬起也可以；`mouse_abs` 的 `buttons` 是当前状态，不是“本次变化的键”。

### 8.2 鼠标双击

两次间隔约 80–120ms：

```json
{"op":"mouse_abs","x":960,"y":540,"buttons":1}
{"op":"mouse_abs","x":960,"y":540,"buttons":0}
{"op":"mouse_abs","x":960,"y":540,"buttons":1}
{"op":"mouse_abs","x":960,"y":540,"buttons":0}
```

第二次抬起后建议在客户端 `sleep(100ms)`，再发第三次按下。

### 8.3 拖拽

```json
{"op":"mouse_abs","x":400,"y":300,"buttons":0}
{"op":"mouse_abs","x":400,"y":300,"buttons":1}
{"op":"mouse_rel","dx":50,"dy":20,"buttons":1}
{"op":"mouse_rel","dx":50,"dy":20,"buttons":1}
{"op":"mouse_abs","x":500,"y":340,"buttons":0}
```

### 8.4 输入文本

```json
{"op":"text","text":"ls -la\n"}
```

### 8.5 快捷键

```json
{"op":"key_press","usage":4,"mods":1}
{"op":"key_press","usage":6,"mods":1}
{"op":"key_press","usage":43,"mods":4}
```

依次是 `Ctrl+A`、`Ctrl+C`、`Alt+Tab`。

`Win` 键：`mods=8`。例如 `Win+R`（usage 21 = r）：

```json
{"op":"key_press","usage":21,"mods":8}
```

### 8.6 按住一个键

```json
{"op":"key","usage":26,"down":true}
{"op":"key","usage":26,"down":false}
```

上面是按住再松开 `W`；短按会立即释放，按住超过 250ms 的键在松开后最多再等 60ms 上报。

需要立即全部松开时调用：

```json
{"op":"release_all"}
```

### 8.7 按住修饰键 + 多个键

当前接口没有独立的“设置修饰键”命令。一次性组合键用 `key_press`；需要连续按住 Ctrl 时，可以用 `text` 的 `mods` 参数，或每次都用 `key_press` 带上 `mods`。不要试图用 `usage=0xE0` 当修饰键。

## 9. 事件与错误处理

### 9.1 事件

事件会广播给所有已连接客户端，可能出现在任意两次响应之间：

```json
{"event":"preempted","by":"remote"}
{"event":"lease_expired"}
```

- `preempted`：远程输入抢走了租约，脚本应立即停止发送。
- `lease_expired`：租约超时，服务端已释放按键。

客户端应把 `event` 消息单独处理，不要当成某个请求的响应；遇到未知事件忽略即可。

### 9.2 错误码

| `error` | 含义 | 处理建议 |
| --- | --- | --- |
| `no_lease` | 写操作前没有 `claim` | 先 `claim` |
| `busy` | 远程或另一个脚本持有租约 | 读 `owner`/`hint`，稍后重试 |
| `not_connected` | CH9329 串口没有打开 | 检查串口、权限、是否被其他程序占用 |
| `bad_request` | `usage` 不在 1–231 | 检查键码 |
| `bad_json` | 请求不是合法 JSON | 检查换行/转义 |
| `unknown_op` | `op` 不存在 | 检查拼写 |
| `preempted` | `text` 输入过程中租约被抢 | 停止，重新 `claim` |

### 9.3 断线与重连

- 客户端 socket 断开时，如果它持有租约，服务端会自动释放按键。
- 服务重启后 socket 文件会重新绑定；旧连接会失效。
- 建议客户端实现：连接失败/读到 EOF 后关闭 socket，等待 1 秒再重连；重连后重新 `claim`，不要假设旧租约还在。

## 10. 并发与性能

- 所有写操作共用一把全局锁，最终串行写到 CH9329；不会出现半帧交织。
- `key` 最多同时按 6 个键，超过的新键会被忽略。
- `text` 约 12ms/字符，且会阻塞该客户端的后续请求；其他客户端仍可 `state`，但写操作要等锁。
- 短按（按住 <250ms）松开立即上报；长按超过 250ms 的键，松开后最多有 `kvm-release-merge-ms`（默认 60ms）的合并窗口；对延迟敏感的点击请用 `key_press`。
- 鼠标移动会在服务端按 5ms 合并：绝对坐标 latest-wins，相对位移累加；按键/滚轮到达时先 flush 之前的移动，保证顺序。
- `state` 返回里的 `mouse_coalesced` / `mouse_flushed` 可以用来确认合并比例；合并计数远大于写出计数说明高频移动被有效压缩。
- `serial_frames` / `serial_errors` / `serial_reconnects` / `serial_acks` / `serial_device_errors` / `last_serial_error` 用来判断串口是否稳定；`serial_reconnects` 增长说明运行中发生过拔插或写失败，`serial_device_errors` 增长说明芯片拒绝了某条命令（通常是参数/状态竞争）。
- 相对模式默认是线性 `kvm-sensitivity`；设置 `kvm-acceleration > 0` 后，会按移动速度叠加一个加速因子（速度越快放大越多，最大 3 倍）。
- `kvm-auto-resolution=1` 时，绝对坐标会用采集卡实际帧尺寸更新；如果采集卡对目标分辨率做了缩放，保持 `0` 并使用 `kvm-width/height` 指定目标分辨率。
- 相对移动和滚轮会按 ±120 分帧；一次很大的移动会产生多帧串口数据。
- 串口默认优先 921600（CH9329F）；普通 CH9329 会自动回退到 115200/57600/9600。高频鼠标移动仍建议合并后再发。

## 11. 故障排查

### socket 找不到

- 确认进程环境有 `VC_KVM=1`，并且是以 `--server` 启动。
- 确认是带 `kvm` feature 的构建。
- 看日志里的 `HID API 已就绪: <path>`；路径可能回退到了 `$HOME` 或 `/tmp`。
- 用 `VC_HID_SOCK` 指定固定路径，避免猜。

### `Permission denied`

- 第三方用户不在 socket 所属组，或 socket 权限不是 `0660`/`0666`。
- 用 `ls -l` 看 socket 属主/属组，按 3.2 节配置组和 setgid 目录。

### `not_connected`

- `VC_KVM_SERIAL` 为空、路径错误、用户没有串口权限，或串口被别的程序占用。
- 串口支持后台自动重连：启动时不在/被占用，或运行中拔插、写失败，会每 2 秒重试一次；重连成功后会先发一帧全释放，避免被控机卡键。
- 日志里会有 `CH9329 connected: ...`、`CH9329 open ... failed` 或 `still unavailable; retrying every 2s`。
- 如果串口一直被别的程序占用，仍需先释放占用者；RustDesk 不会去抢已经打开的串口。

### `busy`

- `owner=remote`：远程会话操作过键鼠，且连接还没断开。等远程断开，或设置 `VC_HID_PREEMPT=0` 让脚本优先（需要重启服务）。
- `owner=api`：另一个脚本持有租约。等它 `release` 或超时。

### 按键/鼠标卡住

- 立即发送 `{"op":"release_all"}`。
- 检查脚本是否在按住键后异常退出；正常情况下断线会自动释放。
- `preempted` 事件出现后不要再继续发送，否则会得到 `busy`。

### 绝对坐标不准 / 指针跳左上角

- 确认 `kvm-width` / `kvm-height` 与被控机分辨率一致。
- 滚轮前先发一次 `mouse_abs`，或改用 `VC_KVM_MOUSE=relative` + `mouse_rel`。

### 键盘事件日志（定位 Esc / 重复键）

启动时设置 `VC_KVM_KEY_DEBUG=1`，会打印每条键事件、按键状态和实际发给 CH9329 的键盘帧：

```text
KVM key: conn=3 down=true press=false union=Chr(9) mods=[]
KVM key evt #12: usage=0x29 down=true press=false mods=0x00 keys=[] pending={}
KVM kb frame: mods=0x00 keys=[0x29] connected=true
KVM key evt #13: usage=0x29 down=false press=false mods=0x00 keys=[0x29] pending={}
KVM key merge timeout: released [0x29] keys=[]
```

- 一次正常轻点应看到一组 down/up；如果一次轻点出现多组 `down=true`，说明是客户端重复发送。
- 如果日志里只有一组 down/up，但目标机仍收到多次 Esc，说明是目标 OS 的自动重复（按住超过其重复延迟）或串口帧问题。
- `KVM release_all: reason=...` 会指出是谁释放了按键（连接断开、脚本抢占、租约超时等）；如果不是你预期的，重点看这个 reason。

## 12. 已知限制

- 文本输入只展开 ASCII 可打印字符；没有 IME/中文输入，非 ASCII 字符会被跳过。
- 支持键盘 usage 1–231 以及常用媒体键（静音/音量/播放/上一首/下一首/停止）、F13–F24、常用国际键；媒体键走 CH9329 独立的 CMD 0x03 报文，浏览器键（0x221 及以上）超出单字节 HID 报文，暂不支持。
- 没有独立的“设置修饰键”命令；鼠标操作也不能带修饰键（Ctrl+点击暂不支持）。
- 绝对鼠标坐标依赖 `kvm-width` / `kvm-height`，或开启 `kvm-auto-resolution` 后使用采集帧尺寸；`wheel` 在绝对模式下依赖最近一次 `mouse_abs`。
- `owner=remote` 是粘性的，远程不断开脚本就抢不回租约（除非 `VC_HID_PREEMPT=0`）。
- socket 没有认证，安全边界完全依赖文件系统权限。
- 一个进程只能接一个 CH9329/CH9329F；多台被控机需要多实例/多串口。
- `kvm-auto-baud=1` 时探测到 CH9329F 会写芯片配置并复位；如果主机/线材不支持
  921600，自动提速会失败并回退，必要时用 `kvm-auto-baud="0"` 固定旧速率。

## 13. 参考

- `src/server/hid_api.rs`：socket 服务、租约、JSON 协议。
- `src/server/ch9329.rs`：CH9329 帧格式、按键状态机、HID 映射。
- `src/server/connection.rs`、`src/server/input_service.rs`：远程输入如何接入/抢占。
- `libs/scrap/src/common/kvm.rs`：采集卡画面源（PCIe/hwsvideo，默认 YUYV）。