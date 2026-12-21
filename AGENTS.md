# OpenDive 外部 Agent 监督与图色键鼠接口指南 (`AGENTS.md`)

本文档面向外部 AI Agent（如 Codex、Claude Code、Antigravity 或自动化监督脚本），说明如何通过 OpenDive 内嵌的本地 **HTTP API** 与 **低延迟 WebSocket (`/ws`)** 读取对话历史、监控桌面 Agent 实时执行进度、实时插话纠偏、获取当前帧/像素颜色/区域找色、调用常驻 **PaddleOCR**，以及直接触发 OpenDive 已实现的全部 Win32 键鼠操作，从而构建完整的 **外部 Agent 监督 + 精准图色键鼠闭环**。

---

## 1. 服务地址与访问约束

- **HTTP 基地址**：`http://127.0.0.1:17891`（启动时若指定 `--panel-port <PORT>` 则使用对应端口）。
- **低延迟 WebSocket 地址**：`ws://127.0.0.1:17891/ws`（已开启 `TCP_NODELAY`，适合高频取色、低延迟键鼠触发与事件订阅）。
- **Host / Origin 校验**：
  - 仅允许 `Host` 为 `127.0.0.1[:port]`、`localhost[:port]` 或 Tailscale `*.ts.net`；
  - 命令行 / 脚本直接发起请求时 **不要伪造跨站 `Origin`**（省略 `Origin` 头即可通过）；
  - **代理避坑**：若本机配置了全局 HTTP 代理（如 `127.0.0.1:7072`），请求本机面板时务必绕过代理（`curl --noproxy '*'`、PowerShell `-NoProxy`，或设置 `NO_PROXY=127.0.0.1,localhost`）。
- **坐标系说明**：
  - 默认 `coord_space = "frame"`：统一采用与 Skydive 直播画面一致的 **`1280 × 720`** 逻辑坐标（图色、OCR 返回的 `center` / `bbox` 与键鼠 `click` / `move` 坐标直接互通，无需换算）；
  - 可选 `coord_space = "screen"`：使用主显示器原生分辨率坐标（如 `2560 × 1440`）。

---

## 2. Agent 对话监督 API

### 2.1 获取对话历史与实时状态

```http
GET /api/agent/history
```

返回当前选中的逻辑会话 `conversation_id`、所有 `sessions`、实时运行状态 `live` 以及最近 300 条持久化消息 `messages`：

```json
{
  "conversation_id": "42f0c290-b6a2-43c1-a7a0-d5621da22575",
  "sessions": ["1e230da3-...", "42f0c290-..."],
  "live": {
    "state": "Live",
    "active_account": "user@example.com",
    "session_id": "rtc_u166_...",
    "rtt_ms": 182.4,
    "last_action": "click(leftx1@800,270)",
    "recording": true,
    "recording_dir": "C:\\Users\\...\\OpenDive\\recordings\\session_...",
    "last_recording_dir": "C:\\Users\\...\\OpenDive\\recordings\\session_..."
  },
  "messages": [
    {
      "id": 92,
      "role": "user",
      "text": "开始钓鱼",
      "session_id": "rtc_u166_...",
      "conversation_id": "42f0c290-...",
      "timestamp_ms": 1797873572751
    }
  ]
}
```

| `messages[].role` | 含义 | 监督判断要点 |
| --- | --- | --- |
| `user` | 人类或外部 Agent 发出的指令（附带 Skill 时包含 `<skill name="...">`） | 确认目标与纠偏指令已送达 |
| `agent` | Skydive 桌面 Agent 输出；`执行：...` 为具体键鼠动作，其余为文字汇报 | 观察是否陷入死循环、点错窗口或阶段推进 |
| `auto` | OpenDive 自动续跑发出的「继续」（静默 15s 唤醒或阶段汇报续跑） | 监控是否多次自动继续仍无实质进展 |
| `system` | 会话错误（`错误：...`）或自动停止原因（`Idle 60s, stopped`、`无法继续：...`） | 捕获异常并决定纠偏或重启 |
| `recording` | 录像落盘事件 JSON（`{name, dir, has_mp4, mp4_bytes, h264_bytes}`） | 获取录像标识供回放/复盘 |

### 2.2 发送任务 / 实时插话纠偏

```http
POST /api/agent/message
Content-Type: application/json
```

```json
{
  "text": "当前没有切到游戏窗口，请先点击任务栏上的游戏图标再开始操作。",
  "skills": ["multi-pond-fishing"],
  "record": true
}
```

- 当前对话为 `Live` 时通过 DataChannel `input.text.append` **实时插话纠偏（steer）**；空闲或切换对话时自动启动新会话并拼接历史上下文；
- 超过 Skydive `2048 UTF-8 bytes` 限制时后端自动按段落分段投递；
- `record: true` 会在发消息时自动停止并封装上一份录像为 MP4，并立即开启新录像。

### 2.3 会话控制与观测辅助接口

| 方法与路径 | 用途 |
| --- | --- |
| `POST /api/agent/new-session` | 新建并切换逻辑对话 `{ "conversation_id": "<uuid>" }` |
| `POST /api/agent/select-session` | 切换到已有对话 `{"conversation_id": "..."}` |
| `POST /api/agent/stop` | 停止当前实时会话（并落盘封装录像） |
| `GET /api/overview` | 查看总览、账号池状态、`settings` 与 `live` 状态 |
| `GET /api/agent/skills` | 列出本地可用 Skill 名称 |
| `GET /api/agent/models` | 列出可用于 Skill 提取的模型 |
| `POST /api/agent/extract-skill` | 对当前对话流式提取并保存 Skill（SSE） |
| `GET /api/recordings` | 列出最近 30 份本地录像 |
| `GET /api/recordings/<name>/mp4` | 下载或 Range 流式读取 `recording.mp4` |
| `POST /api/recordings/<name>/reveal` | 在 Windows 资源管理器中定位高亮该录像 |
| `GET /api/logs` | 读取最近 120 行脱敏运行日志 |

### 2.4 后台目标窗口枚举与绑定（Window Target API）

OpenDive 支持将视频推流（WGC 后台采集 + `PrintWindow` 自动回退）、图色 / PaddleOCR 视觉取帧、直接键鼠控制（`PostMessageW` 客户区缩放/滚轮/扫描码）以及 Skydive Agent 会话绑定到单个后台 Win32 窗口（支持窗口被其他窗口遮挡，但目标窗口不可最小化）。

| 方法与路径 | 用途 |
| --- | --- |
| `GET /api/windows` | 枚举当前可见、非空标题、非零客户区的顶层窗口（自动过滤 OpenDive 自身悬浮窗），返回 `{ "windows": [...] }` |
| `GET /api/target/status` | 查询当前绑定目标与模式 `{ "bound": bool, "mode": "desktop"\|"wgc_msg"\|"native_hook", "effective_mode": ..., "note": ..., "target": ... }` |
| `POST /api/target/bind` | 绑定目标窗口：`{"hwnd": 12345, "mode": "wgc_msg"}`（可省略 `hwnd` 改传 `"title"` 子串匹配；省略 `mode` 默认 `"wgc_msg"`；Phase 1 中 `"native_hook"` 会自动平滑回退至 `"wgc_msg"` 并在 `note` 中说明） |
| `POST /api/target/unbind` | 解绑窗口并切回全屏桌面模式，返回 `{ "bound": false, "mode": "desktop", "target": null }` |

示例：
```bash
# 列出可用窗口
curl --noproxy '*' -s http://127.0.0.1:17891/api/windows

# 按 HWND 绑定（也可传 {"title": "Notepad", "mode": "wgc_msg"}）
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/target/bind \
  -H 'Content-Type: application/json' \
  -d '{"hwnd": 123456, "mode": "wgc_msg"}'

# 查询当前绑定状态 / 解绑切回桌面
curl --noproxy '*' -s http://127.0.0.1:17891/api/target/status
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/target/unbind -H 'Content-Type: application/json' -d '{}'
```

---

## 3. 图色与 PaddleOCR 接口（Vision API）

所有图色接口均采用 **智能取帧策略**：
- **若当前正在直播/录像**（且未传 `fresh: true`、`coord_space` 为默认 `"frame"`，且与当前绑定目标一致）：直接零拷贝取直播流最新一帧（**不含**黄色模拟准星，颜色 100% 真实，`source: "live_stream"`，延迟 `< 1 ms`）；
- **若已绑定后台窗口**（且 `coord_space != "screen"`）：自动通过 Windows Graphics Capture (WGC) 抓取该后台窗口当前帧（`source: "window_wgc"`），不可用时自动回退至 `PrintWindow(PW_RENDERFULLCONTENT)`（`source: "window_printwindow"`）；
- **若当前未在录像/直播且未绑定窗口**（或传 `fresh: true` / `coord_space: "screen"`）：自动执行 Win32 GDI 桌面实时截图（`source: "screenshot"`）。

### 3.1 获取当前帧图像

- `GET /api/vision/frame`：直接返回 `image/png` 二进制图像。
  - 可选 Query：`?fresh=1&coord_space=frame&roi=100,100,400,300&format=png|base64&save_path=C:\path\frame.png`
- `POST /api/vision/frame`：返回 JSON（含 `png_base64`、`source`、`recording`、`width`、`height`、`screen_width`、`screen_height`、`captured_at_ms`、`saved_path`）。
  ```json
  {
    "fresh": false,
    "coord_space": "frame",
    "roi": { "x": 800, "y": 500, "w": 480, "h": 220 },
    "include_image": true,
    "save_path": "C:\\temp\\current_frame.png"
  }
  ```
  > 提示：若外部 Agent 仅需把当前帧保存成文件以便通过读图工具查看，可传 `"include_image": false, "save_path": "..."` 避免大 Base64 响应。

### 3.2 获取指定像素颜色（单点 / 批量多点）

- `GET /api/vision/pixel?x=800&y=270`
- `POST /api/vision/pixel`：
  ```json
  {
    "points": [
      { "x": 1150, "y": 650 },
      { "x": 640, "y": 360 }
    ],
    "fresh": false,
    "coord_space": "frame"
  }
  ```
  返回每个点的 `r`, `g`, `b`, `hex` (`"#RRGGBB"`), `hsv` (`[h, s, v]`), 以及对应的 `screen_x`, `screen_y`：
  ```json
  {
    "source": "live_stream",
    "width": 1280,
    "height": 720,
    "pixel": { "x": 1150, "y": 650, "screen_x": 2300, "screen_y": 1300, "r": 238, "g": 42, "b": 36, "hex": "#EE2A24", "hsv": [2, 85, 93] },
    "pixels": [ ... ]
  }
  ```

### 3.3 区域找色（颜色匹配 / 占比 / 质心定位）

```http
POST /api/vision/find_color
```
```json
{
  "color": "#EE2A24",
  "tolerance": 25,
  "roi": { "x": 900, "y": 480, "w": 360, "h": 220 },
  "step": 2,
  "limit": 20,
  "fresh": false
}
```
- 也可传 `"r": 238, "g": 42, "b": 36` 代替 `"color"`；
- 返回 `matched` (`bool`)、`count`、`ratio`（匹配像素占比）、`center: {x, y}`、`bbox: {x, y, w, h}` 及前 `limit` 个匹配点，非常适合检测血条/鱼线变红/按钮高亮等高频视觉状态。

### 3.4 PaddleOCR 文字识别

```http
POST /api/vision/ocr
```
```json
{
  "roi": { "x": 0, "y": 0, "w": 1280, "h": 720 },
  "lang": "ch",
  "min_score": 0.5,
  "contains": "钓鱼",
  "fresh": false,
  "coord_space": "frame"
}
```
- 后端自动懒加载并复用一个**常驻 PaddleOCR Python 子进程**（首调用加载模型需数秒，后续调用约 100–300ms）；可通过环境变量 `OPENDIVE_PYTHON` 指定 Python 解释器。
- 若传入 `roi`，返回的 `box`、`bbox`、`center` 会**自动还原为全帧坐标**，可直接拿 `center.x / center.y` 调用键鼠点击。
- 响应示例：
  ```json
  {
    "ok": true,
    "engine": "paddleocr",
    "lang": "ch",
    "source": "screenshot",
    "width": 1280,
    "height": 720,
    "elapsed_ms": 135.2,
    "count": 1,
    "items": [
      {
        "text": "开始钓鱼",
        "score": 0.9912,
        "box": [[102, 410], [186, 410], [186, 434], [102, 434]],
        "bbox": { "x": 102, "y": 410, "w": 84, "h": 24 },
        "center": { "x": 144, "y": 422 }
      }
    ],
    "full_text": "开始钓鱼"
  }
  ```

---

## 4. 全量键鼠直接触发接口（Direct Input API）

OpenDive 将内置 Win32 `CommandExecutor`（虚拟桌面绝对坐标 `SendInput` + 硬件扫描码 `KEYEVENTF_SCANCODE` + 状态式按住跟踪）全部直接暴露出来，供外部 Agent 精准触发。

### 4.1 执行单条或批量键鼠指令

```http
POST /api/input/exec
```

单条示例：
```json
{ "type": "click", "x": 640, "y": 360, "button": "left", "count": 1 }
```

批量示例（支持 `coord_space`: `"frame"` | `"screen"`，`release_on_end`: `bool`）：
```json
{
  "coord_space": "frame",
  "release_on_end": false,
  "commands": [
    { "type": "move", "x": 800, "y": 270 },
    { "type": "hold", "button": "left", "ms": 800 },
    { "type": "press", "key": "tab" },
    { "type": "hotkey", "keys": ["ctrl", "c"] },
    { "type": "text", "text": "你好 OpenDive" },
    { "type": "scroll", "x": 640, "y": 360, "dy": -3 }
  ]
}
```

#### 支持的全部 `type` 指令（支持省略或保留 `computer.` 前缀）
| `type` | 参数说明 |
| --- | --- |
| `move` | `x`, `y`（支持绝对数值，或相对偏移 `{"relative": 100}` / `{"absolute": 640}`） |
| `click` / `double_click` / `right_click` / `middle_click` | 可选 `x`, `y`, `button` (`left`/`right`/`middle`), `count` (`1..5`), `modifiers` (`["ctrl","shift"]`) |
| `drag` | 路径拖拽：`path: [[x1,y1],[x2,y2]]` 或 `from`/`to` + `button`；**不传坐标**则进入状态式 `drag_hold(button)` 配合后续 `move` 与 `release` |
| `scroll` | 可选 `x`, `y`, `dx` / `dy`（正 `dy` 向上滚，正 `dx` 向右滚） |
| `press` / `key` | `key`（如 `"tab"`, `"enter"`, `"escape"`, `"w"`, `"f5"`）+ 可选 `modifiers`；或传 `keys: ["alt","tab"]` |
| `hotkey` / `keys` | `keys: ["ctrl", "shift", "s"]` |
| `hold` | 按住键盘 `key` / `keys` 或鼠标 `button`（可选 `x`, `y`）；传 `ms` / `duration_ms` (`20..5000`) 则定时自动释放，不传则持续按住直至 `release` |
| `release` | 释放指定 `key` 或 `button`；都不传则等价 `release_all()` 释放全部按住键鼠 |
| `text` / `type` | `text`（支持完整 UTF-16 Unicode，含中文与 Emoji） |
| `sleep` / `wait` | `ms` / `duration_ms` (`20..4000`) |
| `inspect` / `confirm` / `confirm.cancel` / `canvas.list` / `ink` / `stop` | 兼容全部 Skydive 协议扩展指令 |

### 4.2 释放所有按住键鼠 & 查询当前输入状态

- `POST /api/input/release`：紧急释放全部按住的键和鼠标按钮，防止卡键。
- `GET /api/input/state`：返回当前光标坐标 `cursor`（帧坐标）、`screen_cursor`（物理坐标）、屏幕分辨率、`held_buttons`、`held_keys_vks` 与 `supported_types`。

---

## 5. 低延迟 WebSocket 接口 (`ws://127.0.0.1:17891/ws`)

当外部 Agent 需要 **毫秒级高频取色循环、低延迟连续键鼠微操、或实时订阅对话事件** 时，强烈建议使用长连接 WebSocket，避免每次 HTTP 建连开销。

### 5.1 请求与响应协议

请求（JSON Text 帧，`params` 可嵌套也可直接平铺在顶层）：
```json
{ "id": 1, "op": "vision.pixel", "params": { "x": 1150, "y": 650 } }
```

响应：
```json
{ "id": 1, "op": "vision.pixel", "ok": true, "elapsed_ms": 0.35, "data": { ... } }
```

### 5.2 支持的全部 `op`

| 分类 | `op` | 说明 |
| --- | --- | --- |
| 连通性 | `ping` | 返回 `{"pong": true}`，用于测 RTT |
| 图色 & OCR | `vision.frame` | 获取当前帧（直播帧优先，无直播则截图），支持 `roi` / `save_path` / `include_image` |
| | `vision.pixel` | 单点或批量取像素 RGB / HEX / HSV |
| | `vision.find_color` | 区域找色，返回 `matched` / `count` / `ratio` / `center` / `bbox` |
| | `vision.ocr` | 常驻 PaddleOCR 文字识别，支持 `roi` / `lang` / `contains` / `min_score` |
| 键鼠触发 | `input.exec` | 执行单条或批量键鼠指令（全量指令支持；已绑定窗口且 `coord_space != "screen"` 时自动定向至该窗口） |
| | `input.release` | 一键释放全部按住键鼠 |
| | `input.state` | 查询当前光标、分辨率、绑定目标与按住状态 |
| 后台目标 | `windows.list` | 枚举当前可见顶层窗口列表 |
| | `target.status` | 查询当前绑定目标窗口及模式 |
| | `target.bind` | 绑定目标窗口（`hwnd` 或 `title` 子串 + 可选 `mode`） |
| | `target.unbind` | 解绑并切回全屏桌面模式 |
| Agent 监督 | `agent.history` | 拉取历史消息（支持 `since_id` 增量与 `conversation_id` 过滤） |
| | `agent.message` | 下发指令或实时插话纠偏（支持 `skills`, `record`） |
| | `agent.stop` | 停止当前实时会话 |
| | `agent.new_session` / `agent.select_session` / `agent.skills` | 会话管理与 Skill 列表 |
| 观测 | `recordings.list` / `overview` | 录像列表与面板总览 |
| 实时推送 | `subscribe` / `unsubscribe` | 订阅后服务端主动推送 `{"event":"agent.message","data":...}` 与 `{"event":"live.status","data":...}` |

---

## 6. 快速调用示例

### curl（HTTP）

```bash
# 1. 拉取当前帧并直接保存为 PNG（直播中零拷贝取直播帧，空闲自动截图）
curl --noproxy '*' -s 'http://127.0.0.1:17891/api/vision/frame' -o frame.png

# 2. 获取指定像素颜色
curl --noproxy '*' -s 'http://127.0.0.1:17891/api/vision/pixel?x=640&y=360'

# 3. 区域找色（例如检测鱼线是否变红）
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/vision/find_color \
  -H 'Content-Type: application/json' \
  -d '{"color":"#FF3030","tolerance":35,"roi":{"x":400,"y":200,"w":480,"h":320}}'

# 4. PaddleOCR 识别局部区域文字
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/vision/ocr \
  -H 'Content-Type: application/json' \
  -d '{"roi":{"x":0,"y":0,"w":1280,"h":720},"lang":"ch","min_score":0.6}'

# 5. 直接触发键鼠点击与长按
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/input/exec \
  -H 'Content-Type: application/json' \
  -d '{"commands":[{"type":"move","x":800,"y":270},{"type":"hold","button":"left","ms":600}]}'

# 6. Agent 对话监督（发送带 Skill 与录像的指令 / 停止）
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/agent/message \
  -H 'Content-Type: application/json' \
  -d '{"text":"开始钓鱼","skills":["multi-pond-fishing"],"record":true}'
curl --noproxy '*' -s http://127.0.0.1:17891/api/agent/history
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/agent/stop -H 'Content-Type: application/json' -d '{}'
```

### Python（低延迟 WebSocket 示例）

```python
import asyncio, json, websockets  # 或任意标准 RFC 6455 客户端

async def main():
    async with websockets.connect("ws://127.0.0.1:17891/ws", proxy=None) as ws:
        # 1. 订阅实时聊天/动作事件
        await ws.send(json.dumps({"id": 1, "op": "subscribe"}))
        print(await ws.recv())

        # 2. 低延迟取像素颜色（< 1ms）
        await ws.send(json.dumps({"id": 2, "op": "vision.pixel", "params": {"x": 640, "y": 360}}))
        print(await ws.recv())

        # 3. 调用常驻 PaddleOCR 查找按钮并直接点击
        await ws.send(json.dumps({"id": 3, "op": "vision.ocr", "params": {"contains": "开始"}}))
        ocr_resp = json.loads(await ws.recv())
        items = ocr_resp.get("data", {}).get("items", [])
        if items:
            c = items[0]["center"]
            await ws.send(json.dumps({
                "id": 4,
                "op": "input.exec",
                "params": {"type": "click", "x": c["x"], "y": c["y"]}
            }))
            print(await ws.recv())

asyncio.run(main())
```

---

## 7. 外部 Agent 监督推荐闭环

1. **初始化**：`GET /api/overview` 确认账号池就绪；建立 `ws://127.0.0.1:17891/ws` 长连接并发送 `{"op": "subscribe"}`。
2. **下发任务**：发送 `agent.message`（调试阶段建议 `"record": true`），Skydive 桌面 Agent 开始执行。
3. **视觉 + 轨迹双重监督**：
   - 实时接收 `agent.message` 事件流观察 Skydive 的操作轨迹与文字汇报；
   - 遇到关键画面判断（如是否卡在弹窗、图标是否变色、某段提示文字是否出现）时，通过 `vision.pixel` / `vision.find_color` / `vision.ocr` / `vision.frame` 直接核验真实画面；
   - 发现 Skydive 偏离目标或陷入死循环时：既可发 `agent.message` 实时插话纠偏，也可直接通过 `input.exec` 帮它精准补一刀键鼠操作（如点击特定 OCR 坐标、按 `alt+tab` 切回窗口、或 `input.release` 防卡键）！
4. **收尾与复盘**：目标完成后发 `agent.stop`，随后通过 `recordings.list` / `recording` 事件获取 `recording.mp4` 和 `events.jsonl` 复盘，稳定后可用 `POST /api/agent/extract-skill` 沉淀为 Skill。
