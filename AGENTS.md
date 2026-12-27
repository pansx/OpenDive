# OpenDive 外部 Agent 监督、后台窗口绑定与图色键鼠接口指南 (`AGENTS.md`)

本文档面向外部 AI Agent（如 Codex、Claude Code、Antigravity 或自动化监督脚本），说明如何通过 OpenDive 内嵌的本地 **HTTP API** 与 **低延迟 WebSocket (`/ws`)** 实现：

- **多会话并发与后台目标窗口绑定**（WGC 后台抓帧 + `PostMessageW` / 16 项纯 Rust Hook 含 Raw Input 键鼠、`WindowFromPoint` 与低级键鼠钩子重放，兼容 Qt5 / UU 远程等）
- **按需输入锁定与自动解锁**（平时待命不抢原生键鼠，仅在操作期间锁定，停止或确认后立即解锁以便人工介入）
- **Agent 对话监控、实时插话纠偏、录像落盘与 Skill 沉淀**
- **零拷贝直播帧 / 后台帧取图、取色、区域找色、常驻 PaddleOCR**
- **全量 Win32 / 后台键鼠指令直接触发**

---

## 0. 双运行模式速选（常驻 Skydive 监督 vs 纯前端脚本 CLI）

OpenDive 支持两种互补运行方式（同时已打包为标准 Agent Skill：[skills/opendive/SKILL.md](skills/opendive/SKILL.md)）：

1. **常驻 Skydive 监督模式（HTTP + WebSocket）**：正常启动 `opendive.exe`（浮窗在 Skydive 执行中会自动收起为极简「停止 + ×」小胶囊，鼠标移到停止按钮上才展开），外部 Agent 通过本地 `HTTP` / `WS` 控制多会话并发、实时插话纠偏、录像、图色与键鼠补刀。
2. **纯前端图色与键鼠脚本 CLI 模式（无浮窗、无输入框、执行完即退出）**：
   - 不弹出浮窗、不启动 Web 服务、不连 Skydive、不消耗 OpenAI 额度，日志输出至 `stderr`，**`stdout` 输出 100% 纯净 JSON**，执行完自动释放所有按键与后台 Hook 并立即退出（`0` 成功 / `1` 失败）；
   - 支持单条指令 JSON 对象或 **JSON 数组连续复杂脚本**（支持 `windows.list`、`target.bind/unbind`、`vision.frame/pixel/find_color/ocr`、`input.exec` 或顶层 `type` 简写、`sleep`、`wait_color`、`wait_ocr`、`click_color`、`click_ocr`、`$last.center.x` / `$steps.0.center.y` 变量引用、`optional: true` 与 `repeat`）：

```powershell
# 单条指令：列出窗口 / 后台截图 / 传图 GPU PaddleOCR (默认 medium) / 按键（执行完立刻关闭）
.\opendive.exe --cli '{"op":"windows.list"}'
.\opendive.exe --window-title "sora_2nd.exe" --cli '{"op":"vision.frame","save_path":"frame.png"}'
.\opendive.exe --ocr "C:\path\to\image.png" --gpu --ocr-model medium
.\opendive.exe --window-title "sora_2nd.exe" --mode native_hook --cli '{"type":"hold","key":"f","ms":100}'

# 连续复杂脚本：传入 JSON 数组文件（或 --script - 从 stdin 读取）
.\opendive.exe --script-file script.json
```

JSON 数组复杂脚本示例（`script.json`）：
```json
[
  { "op": "target.bind", "title": "sora_2nd.exe", "mode": "auto" },
  { "type": "hold", "key": "f", "ms": 100 },
  { "op": "wait_ocr", "contains": "购买", "timeout_ms": 4000, "interval_ms": 250 },
  { "type": "click", "x": "$last.center.x", "y": "$last.center.y" },
  { "op": "sleep", "ms": 300 },
  { "op": "click_ocr", "contains": "黄玉之盾", "timeout_ms": 3000, "optional": true },
  { "op": "vision.frame", "save_path": "after_buy.png" }
]
```

---

## 1. 服务地址与访问约束

- **HTTP 基地址**：`http://127.0.0.1:17891`（启动时若指定 `--panel-port <PORT>` 则使用对应端口）。
- **低延迟 WebSocket 地址**：`ws://127.0.0.1:17891/ws`（已开启 `TCP_NODELAY`，适合高频取色、低延迟键鼠触发与事件订阅）。
- **Host / Origin 与 Tailscale + API Key 鉴权**：
  - Web 面板与本地控制 API 默认监听 `0.0.0.0:17891`（可用 `--panel-bind` 覆盖），放行 `127.0.0.1[:port]`、`localhost[:port]`、Tailscale MagicDNS `*.ts.net` 以及 Tailscale CGNAT/IPv6 网段（`100.64.0.0/10`、`fd7a:115c:a1e0::/48`），并强制校验 `Origin` 同源；
  - 远端 CPA 中继端点（`/api/cpa/status`、`/api/cpa/skydive/offer`、`/api/cpa/codex/models`、`/api/cpa/codex/responses`）接受任意 Host，但**强制要求 `Authorization: Bearer <cpa_api_key>`（或 `X-API-Key`）鉴权**，明文 OAuth Token 永不离开 CPA 后端；
  - 命令行 / 脚本直接发起请求时 **不要伪造跨站 `Origin`**（省略 `Origin` 头即可通过）；
  - **代理避坑**：若本机配置了全局 HTTP 代理（如 `127.0.0.1:7072`），请求本机或 Tailscale 节点时务必绕过代理（`curl --noproxy '*'`、PowerShell `-NoProxy`，或设置 `NO_PROXY=127.0.0.1,localhost`；OpenDive 边缘前端连接远端 CPA 后端时已自动内置 `no_proxy`）。
- **坐标系说明（`coord_space`）**：
  - `"frame"`（默认）：统一采用与 Skydive 直播画面一致的 **`1280 × 720`** 逻辑坐标（图色、OCR 返回的 `center` / `bbox` 与键鼠 `click` / `move` 坐标直接互通，无需换算）；
  - `"client"`（别名 `"real"`）：当会话绑定后台窗口时，直接使用目标窗口**客户区 1:1 真实像素坐标**（例如 `2560 × 1440`），适合交互测试沙盒与高精度点击；未绑定窗口时等价于物理屏坐标；
  - `"screen"`：使用主显示器原生分辨率坐标（强制走全屏桌面截图/前台坐标语义）。

---

## 2. Agent 对话监督 API

### 2.1 获取对话历史与实时状态

```http
GET /api/agent/history?conversation_id=<可选>
```

返回当前（或指定）逻辑会话 `conversation_id`、所有 `sessions`、实时运行状态 `live`（以及并发状态映射 `live_sessions`）和最近 300 条持久化消息 `messages`：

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
  "conversation_id": "42f0c290-b6a2-43c1-a7a0-d5621da22575",
  "text": "当前商店列表未滚动到底部，请向下滚动后点击黄玉之盾。",
  "skills": ["multi-pond-fishing"],
  "record": true,
  "auto_continue": false
}
```

- `conversation_id`（可选）：指定目标逻辑会话（省略则使用当前选中会话）；**多个已绑定不同后台窗口的会话可同时并发运行**，仅前台桌面会话之间互斥；
- 目标对话为 `Live` 时通过 DataChannel `input.text.append` **实时插话纠偏（steer）**；空闲或新对话时自动启动会话并拼接历史上下文；
- 超过 Skydive `2048 UTF-8 bytes` 限制时后端自动按段落分段投递；
- `record: true` 会在发消息时自动停止并封装上一份录像为 MP4，并立即开启新录像；
- `auto_continue`（可选 `bool`）：按会话开关自动继续（`false` 关闭 2s 阶段汇报续跑与 15s 闲置唤醒，适合短任务省 Token；`true` 开启；省略时沿用设置页 `idle_continue_secs`），Live 会话下发消息时也可实时热切换。

### 2.3 会话控制与观测辅助接口

| 方法与路径 | 用途 |
| --- | --- |
| `POST /api/agent/new-session` | 新建并切换逻辑对话 `{ "conversation_id": "<uuid>" }` |
| `POST /api/agent/select-session` | 切换到已有对话 `{"conversation_id": "..."}` |
| `POST /api/agent/stop` | 停止指定会话 `{"conversation_id": "..."}`（默认仅停止当前选中会话；传 `{"all": true}` 停止全部并发会话），自动封装录像并解除后台输入锁 |
| `GET /api/overview` | 查看总览、账号池状态、`settings`、`live` 与多会话运行状态 |
| `GET /api/agent/skills` | 列出本地可用 Skill 名称 |
| `GET /api/agent/models` | 列出可用于 Skill 提取的模型 |
| `POST /api/agent/extract-skill` | 对当前对话流式提取并保存 Skill（SSE） |
| `GET /api/recordings` | 列出最近 30 份本地录像 |
| `GET /api/recordings/<name>/mp4` | 下载或 Range 流式读取 `recording.mp4` |
| `POST /api/recordings/<name>/reveal` | 在 Windows 资源管理器中定位高亮该录像 |
| `GET /api/logs` | 读取最近 120 行脱敏运行日志 |

### 2.3.1 前后端 CPA 分离中继接口（Tailscale + API Key）

边缘设备上的 OpenDive 负责本地会话存储、窗口绑定、WGC 抓帧、图色/OCR、后台键鼠与 WebRTC 媒体直连；远端服务器（如 3090）上的 OpenDive 作为 CPA 后端集中持有账号池并默认监听 `0.0.0.0:17891`：

| 方法与路径 | 鉴权 | 用途 |
| --- | --- | --- |
| `GET /api/cpa/status` | `Bearer <cpa_api_key>` | 查询远端 CPA 号池健康摘要（账号总数、启用数、就绪数、冷却数、策略，不含 Token） |
| `POST /api/cpa/skydive/offer` | `Bearer <cpa_api_key>` | 中继 Skydive SDP 握手：`{"prompt","offer_sdp","model","reasoning"}` → `{"sdp","session_id","account"}`（后端自动选号/刷新/429 切换） |
| `GET /api/cpa/codex/models` | `Bearer <cpa_api_key>` | 通过后端 CPA 号池拉取可用 Codex 模型列表 |
| `POST /api/cpa/codex/responses` | `Bearer <cpa_api_key>` | 流式透传 Codex Responses SSE（供边缘端自动继续分类器与 Skill 提取使用） |
| `POST /api/cpa/test-remote` | 本地/Tailscale 面板 | 边缘端测试到指定 `{url, api_key}` 远端 CPA 后端的连通性与 RTT |
| `POST /api/cpa/regenerate-key` | 本地/Tailscale 面板 | 重新生成本机 CPA 后端 `cpa_api_key`（`odk_...`） |

### 2.4 多会话并发、后台目标窗口绑定与按需锁定（Window Target & Lock API）

OpenDive 支持为**每个逻辑对话 (`conversation_id`) 独立绑定不同后台窗口并同时并发运行多个会话**（各自独立的 WGC 抓帧、`PostMessageW` / `BgHookController`、直播帧缓存、录像与对话历史，互不干扰；未绑定窗口的会话为前台全屏桌面模式）。

#### 运行模式

| `mode` | 机制与特性 | 适用场景 |
| --- | --- | --- |
| **`auto`**（默认） | 优先以 `native_hook` 注入 `opendive_hook.dll`；若目标为 32 位进程或无权限注入，平滑回退到 `wgc_msg` | 绝大多数后台窗口（推荐默认） |
| **`native_hook`** | 向 64 位非反作弊进程注入纯 Rust `opendive_hook.dll`（16 项 Hook，掩码 `0xFFFF`）：后台焦点伪装（含最深层子窗口）、虚拟光标/剪裁锁、**`WindowFromPoint` 遮挡伪装**、虚拟鼠标与按键状态、**`WM_INPUT` + `GetRawInputData` 虚拟键盘与鼠标注入**、**`SetWindowsHookExW`/`UnhookWindowsHookEx`（`WH_MOUSE_LL`/`WH_KEYBOARD_LL`）物理隔离与合成重放**、物理鼠标屏蔽与 5s 心跳看门狗自动卸载 | DX11/DX12/OpenGL/Vulkan 游戏、DirectInput/Raw Input 游戏、UU 远程（`GameViewer.exe`）等远程桌面客户端与失焦即暂停的桌面应用 |
| **`wgc_msg`** | 零注入后台：WGC 后台抓帧（回退 `PrintWindow`）+ 修复版 `PostMessageW`（客户区缩放、`MK_*` 掩码、硬件扫描码、`ClientToScreen` 滚轮） | 标准 Win32 控件应用、Electron/浏览器或不想注入 DLL 的窗口 |
| **`desktop`** | 不绑定窗口，作用于整个前台桌面（`SendInput` + 全屏 GDI 采集） | 跨多窗口桌面操作 |

#### 按需输入锁定（Standby Mode + RAII Lock）

为避免绑定窗口后锁死用户的原生鼠标与键盘操作，`native_hook` 采用 **待命注入 + 引用计数按需加锁** 设计：

1. **绑定默认待命解锁（`input_locked: false`, `FLAG_ACTIVE = 0`）**：DLL 已注入但所有 Hook 透明直通原生 Win32，用户可随时手动操作游戏/窗口。
2. **仅在实际接管时加锁（`input_locked: true`, `FLAG_ACTIVE = 1`）**：
   - **Skydive 会话进入 `Live`**：自动持有 `TargetInputLockGuard`，会话停止、完成、闲置或断线时 RAII 自动解锁；
   - **DirectInput API (`/api/input/exec`)**：仅在单批指令执行期间短暂加锁，执行完毕立即解锁；
   - **WebUI 预览测试沙盒**：切到 `native_hook` 选项卡时以 `lock_input: true` 临时加锁测试，点击「确认」/「取消」/返回/关闭或刷新页面时立即调用 `/api/target/lock {locked: false}` 解锁。
3. **心跳看门狗**：每 500ms 更新共享内存心跳，若 OpenDive 异常退出超过 5 秒，DLL 自动清理并安全卸载自身。

#### 窗口绑定与锁控制接口

| 方法与路径 | 用途 |
| --- | --- |
| `GET /api/windows` | 遍历当前可见顶层 HWND，返回含进程文件名 `exe_name`、窗口标题 `title`、`class_name`、`pid`、`client_w`/`client_h`、`is_minimized` 的列表 |
| `GET /api/target/status?conversation_id=...` | 查询指定会话（默认当前选中会话）的绑定目标、模式、Hook 掩码（`hook_mask`）与锁定状态（`input_locked`） |
| `GET /api/target/all` | 返回所有已绑定会话的 `{ "targets": { "<conversation_id>": {...} } }` |
| `POST /api/target/bind` | 为指定会话绑定窗口：`{"conversation_id": "...", "hwnd": 12345, "mode": "auto", "lock_input": false}`（`conversation_id` 省略默认当前会话；可传 `"title"` 子串匹配标题或 `exe_name`；`mode` 默认 `"auto"`；`lock_input` 默认 `false`） |
| `POST /api/target/lock` | 手动开关预览/外部测试输入锁：`{"conversation_id": "...", "locked": true\|false}`（设为 `false` 时立即释放所有虚拟键鼠并解除拦截） |
| `POST /api/target/unbind` | 解绑指定会话 `{"conversation_id": "..."}` 切回前台桌面模式（同进程最后一个绑定会话解绑时自动卸载 `opendive_hook.dll`） |

示例：
```bash
# 1. 列出所有可用窗口（含 exe_name / title / client_w / client_h / hwnd）
curl --noproxy '*' -s http://127.0.0.1:17891/api/windows

# 2. 按 HWND 绑定后台窗口（默认待命不锁输入；也可用 {"title": "sora_2nd.exe", "mode": "native_hook"}）
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/target/bind \
  -H 'Content-Type: application/json' \
  -d '{"hwnd": 123456, "mode": "auto"}'

# 3. 查询绑定与锁定状态（关注 hook_active / hook_mask / input_locked）
curl --noproxy '*' -s http://127.0.0.1:17891/api/target/status

# 4. 手动加锁测试 / 立即解锁归还人工操作
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/target/lock \
  -H 'Content-Type: application/json' -d '{"locked": false}'

# 5. 解绑切回前台桌面
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/target/unbind \
  -H 'Content-Type: application/json' -d '{}'
```

---

## 3. 图色与 PaddleOCR 接口（Vision API）

所有图色接口均支持可选 `conversation_id`（默认当前选中对话）并采用 **智能取帧策略**：

- **若该会话正在直播/录像**（且未传 `fresh: true`、`coord_space` 为 `"frame"`，且与当前绑定目标一致）：直接零拷贝取直播流最新一帧（**不含**黄色模拟准星，颜色 100% 真实，`source: "live_stream"`，延迟 `< 1 ms`）；
- **若该会话已绑定后台窗口**（且 `coord_space != "screen"`）：自动通过 Windows Graphics Capture (WGC) 抓取该后台窗口当前帧（`source: "window_wgc"`），不可用时自动回退至 `PrintWindow(PW_RENDERFULLCONTENT)`（`source: "window_printwindow"`）；
- **若未直播且未绑定窗口**（或传 `fresh: true` + `coord_space: "screen"`）：自动执行 Win32 GDI 桌面实时截图（`source: "screenshot"`）。

### 3.1 获取当前帧图像

- `GET /api/vision/frame`：直接返回二进制图像（默认 `image/png`）。
  - 可选 Query：`?conversation_id=...&fresh=1&coord_space=frame|client|screen&roi=100,100,400,300&format=png|bmp|base64&save_path=C:\path\frame.png`
  - **高频预览推荐 `format=bmp`**：返回零压缩自顶向下 24-bit BMP（无编码延迟，适合 8 FPS 实时预览），同时通过响应头返回几何信息：`X-Frame-Width`、`X-Frame-Height`、`X-Screen-Width`、`X-Screen-Height`、`X-Frame-Source`。
- `POST /api/vision/frame`：返回 JSON（含 `png_base64`、`source`、`recording`、`width`、`height`、`screen_width`、`screen_height`、`captured_at_ms`、`saved_path`）。
  ```json
  {
    "conversation_id": "可选",
    "fresh": false,
    "coord_space": "frame",
    "roi": { "x": 800, "y": 500, "w": 480, "h": 220 },
    "include_image": true,
    "save_path": "C:\\temp\\current_frame.png"
  }
  ```
  > 提示：若外部 Agent 仅需把当前帧保存成文件以便通过读图工具查看，可传 `"include_image": false, "save_path": "..."` 避免大 Base64 响应。

### 3.2 获取指定像素颜色（单点 / 批量多点）

- `GET /api/vision/pixel?x=800&y=270`（可选 `conversation_id`、`coord_space`、`fresh`）
- `POST /api/vision/pixel`：
  ```json
  {
    "conversation_id": "可选",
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
  "conversation_id": "可选",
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
  "conversation_id": "可选",
  "image_path": "可选：直接传入本地图片路径（PNG/JPG/BMP），传则无需截屏",
  "image_base64": "可选：直接传入 Base64 图片字节",
  "roi": { "x": 0, "y": 0, "w": 1280, "h": 720 },
  "lang": "ch",
  "model": "medium",
  "use_gpu": true,
  "min_score": 0.5,
  "contains": "黄玉之盾",
  "fresh": false,
  "coord_space": "frame"
}
```
- 后端自动优先发现本机支持 **CUDA GPU + PaddleOCR ≥ 3.7（PP-OCRv6）** 的 Python 环境（按 `GPU+v6 > GPU+旧版 > CPU+v6 > 其他` 排序，也可通过 `OPENDIVE_PYTHON` 指定解释器）；`model` 支持 PP-OCRv6 的 `"tiny"` / `"small"` / **`"medium"`（默认，`PP-OCRv6_medium_det` + `PP-OCRv6_medium_rec`）**，旧版 PaddleOCR 自动平滑回退 v5/v4，`use_gpu` 省略时自动启用 GPU；
- 传入 `image_path` 或 `image_base64` 时直接对传入图片进行 OCR（支持中文路径与 `roi` 裁剪），返回 `device`（`"gpu"` / `"cpu"`）、`model`（`"medium"` 等）、`items` 与 `full_text`；
- 若传入 `roi`，返回的 `box`、`bbox`、`center` 会**自动还原为全帧/原图坐标**，可直接拿 `center.x / center.y` 调用键鼠点击。
- 响应示例：
  ```json
  {
    "ok": true,
    "engine": "paddleocr",
    "lang": "ch",
    "source": "window_wgc",
    "width": 1280,
    "height": 720,
    "elapsed_ms": 135.2,
    "count": 1,
    "items": [
      {
        "text": "黄玉之盾",
        "score": 0.9912,
        "box": [[102, 410], [186, 410], [186, 434], [102, 434]],
        "bbox": { "x": 102, "y": 410, "w": 84, "h": 24 },
        "center": { "x": 144, "y": 422 }
      }
    ],
    "full_text": "黄玉之盾"
  }
  ```

---

## 4. 全量键鼠直接触发接口（Direct Input API）

OpenDive 将内置 `CommandExecutor` 完整暴露给外部 Agent：
- **前台模式（`desktop` 或 `coord_space = "screen"`）**：虚拟桌面绝对坐标 `SendInput` + 硬件扫描码 `KEYEVENTF_SCANCODE` + 状态式按住跟踪；
- **后台模式（`wgc_msg` / `native_hook`）**：自动定向到该会话绑定的 HWND，无需将窗口切到前台；在 `native_hook` 下执行命令期间自动加锁并走 **虚拟键鼠状态 + 合成 `WM_INPUT` (`GetRawInputData`) + `WM_KEYDOWN/UP`** 多通道投递，执行完毕立即自动解锁。

### 4.1 执行单条或批量键鼠指令

```http
POST /api/input/exec
```

单条示例：
```json
{ "type": "click", "x": 640, "y": 360, "button": "left", "count": 1 }
```

批量示例（支持 `conversation_id`、`coord_space`: `"frame"` | `"client"` | `"screen"`、`release_on_end`: `bool`）：
```json
{
  "conversation_id": "可选",
  "coord_space": "frame",
  "release_on_end": false,
  "commands": [
    { "type": "move", "x": 800, "y": 270 },
    { "type": "hold", "button": "left", "ms": 800 },
    { "type": "hold", "key": "f", "ms": 100 },
    { "type": "press", "key": "escape" },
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
| `press` / `key` | `key`（支持常规键、功能键、左右修饰键 `lshift`/`rshift`/`lctrl`/`rctrl`/`lalt`/`ralt`、小键盘 `numpad0`–`numpad9`、`contextmenu`、`pause` 等）+ 可选 `modifiers`；或传 `keys: ["alt","tab"]` |
| `hotkey` / `keys` | `keys: ["ctrl", "shift", "s"]` |
| `hold` | 按住键盘 `key` / `keys` 或鼠标 `button`（可选 `x`, `y`）；传 `ms` / `duration_ms` (`20..5000`) 则定时自动释放（游戏交互推荐 80–120ms），不传则持续按住直至 `release` |
| `release` | 释放指定 `key` 或 `button`；都不传则等价 `release_all()` 释放全部按住键鼠 |
| `text` / `type` | `text`（支持完整 UTF-16 Unicode，含中文与 Emoji） |
| `sleep` / `wait` | `ms` / `duration_ms` (`20..4000`) |
| `inspect` / `confirm` / `confirm.cancel` / `canvas.list` / `ink` / `stop` | 兼容全部 Skydive 协议扩展指令 |

### 4.2 释放所有按住键鼠 & 查询当前输入状态

- `POST /api/input/release`：紧急释放全部按住的键和鼠标按钮，防止卡键（可选传 `conversation_id`）。
- `GET /api/input/state?conversation_id=...`：返回当前光标坐标 `cursor`（帧坐标）、`screen_cursor`（物理坐标）、屏幕分辨率、`held_buttons`、`held_keys_vks`、当前绑定目标状态与 `supported_types`。

---

## 5. 低延迟 WebSocket 接口 (`ws://127.0.0.1:17891/ws`)

当外部 Agent 需要 **毫秒级高频取色循环、低延迟连续键鼠微操、或实时订阅对话事件** 时，强烈建议使用长连接 WebSocket，避免每次 HTTP 建连开销。

### 5.1 请求与响应协议

请求（JSON Text 帧，`params` 可嵌套也可直接平铺在顶层，按会话路由的指令均可传 `conversation_id`）：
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
| 图色 & OCR | `vision.frame` | 获取当前帧（直播帧 / 后台 WGC 帧 / 桌面截图），支持 `roi` / `save_path` / `include_image` / `coord_space` |
| | `vision.pixel` | 单点或批量取像素 RGB / HEX / HSV |
| | `vision.find_color` | 区域找色，返回 `matched` / `count` / `ratio` / `center` / `bbox` |
| | `vision.ocr` | 常驻 PaddleOCR 文字识别，支持 `roi` / `lang` / `contains` / `min_score` |
| 键鼠触发 | `input.exec` | 执行单条或批量键鼠指令（已绑定窗口且 `coord_space != "screen"` 时自动后台定向执行并按需加/解锁） |
| | `input.release` | 一键释放全部按住键鼠 |
| | `input.state` | 查询当前光标、分辨率、绑定目标、锁定状态与按住状态 |
| 后台目标 | `windows.list` | 枚举当前可见顶层窗口列表（含 `exe_name`） |
| | `target.status` | 查询指定会话绑定目标、模式、Hook 掩码与 `input_locked` |
| | `target.bind` | 绑定目标窗口（`hwnd` 或 `title` 子串 + 可选 `mode` / `lock_input` / `conversation_id`） |
| | `target.lock` | 开关后台输入锁定（`locked: true\|false` + 可选 `conversation_id`） |
| | `target.unbind` | 解绑并切回全屏桌面模式 |
| Agent 监督 | `agent.history` | 拉取历史消息（支持 `since_id` 增量与 `conversation_id` 过滤） |
| | `agent.message` | 下发指令或实时插话纠偏（支持 `conversation_id`, `skills`, `record`, `auto_continue`） |
| | `agent.stop` | 停止指定会话（或 `all: true` 停止全部）并自动解除输入锁 |
| | `agent.new_session` / `agent.select_session` / `agent.skills` | 会话管理与 Skill 列表 |
| 观测 | `recordings.list` / `overview` | 录像列表与面板总览 |
| 实时推送 | `subscribe` / `unsubscribe` | 订阅后服务端主动推送 `{"event":"agent.message","data":...}` 与 `{"event":"live.status","data":...}` |

---

## 6. 快速调用示例

### curl（HTTP）

```bash
# 1. 查找并绑定后台窗口（默认待命不锁输入）
curl --noproxy '*' -s http://127.0.0.1:17891/api/windows
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/target/bind \
  -H 'Content-Type: application/json' \
  -d '{"title":"sora_2nd.exe","mode":"native_hook"}'

# 2. 拉取后台当前帧（PNG 存档或零压缩 BMP 高频流）
curl --noproxy '*' -s 'http://127.0.0.1:17891/api/vision/frame' -o frame.png
curl --noproxy '*' -s 'http://127.0.0.1:17891/api/vision/frame?format=bmp' -o frame.bmp

# 3. 获取指定像素颜色 & 区域找色
curl --noproxy '*' -s 'http://127.0.0.1:17891/api/vision/pixel?x=640&y=360'
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/vision/find_color \
  -H 'Content-Type: application/json' \
  -d '{"color":"#FF3030","tolerance":35,"roi":{"x":400,"y":200,"w":480,"h":320}}'

# 4. PaddleOCR 识别局部区域文字
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/vision/ocr \
  -H 'Content-Type: application/json' \
  -d '{"roi":{"x":0,"y":0,"w":1280,"h":720},"lang":"ch","min_score":0.6}'

# 5. 后台直接触发按键与点击（执行期间自动加锁，完成后自动解锁归还人工输入）
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/input/exec \
  -H 'Content-Type: application/json' \
  -d '{"commands":[{"type":"hold","key":"f","ms":100},{"type":"sleep","ms":350},{"type":"click","x":640,"y":360}]}'

# 6. Agent 对话监督（启动任务自动加锁 / 停止自动解锁）
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/agent/message \
  -H 'Content-Type: application/json' \
  -d '{"text":"购买黄玉之盾","record":true,"auto_continue":false}'
curl --noproxy '*' -s http://127.0.0.1:17891/api/agent/history
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/agent/stop -H 'Content-Type: application/json' -d '{}'
```

### Python（低延迟 WebSocket 后台监督示例）

```python
import asyncio, json, websockets  # 或任意标准 RFC 6455 客户端

async def main():
    async with websockets.connect("ws://127.0.0.1:17891/ws", proxy=None) as ws:
        # 1. 绑定后台目标窗口（待命态，不锁原生键鼠）
        await ws.send(json.dumps({
            "id": 1, "op": "target.bind",
            "params": {"title": "sora_2nd.exe", "mode": "auto"}
        }))
        print(await ws.recv())

        # 2. 订阅实时聊天与运行状态事件
        await ws.send(json.dumps({"id": 2, "op": "subscribe"}))
        print(await ws.recv())

        # 3. 低延迟后台取像素颜色（< 1ms）
        await ws.send(json.dumps({"id": 3, "op": "vision.pixel", "params": {"x": 640, "y": 360}}))
        print(await ws.recv())

        # 4. 调用常驻 PaddleOCR 查找按钮并在后台直接点击
        await ws.send(json.dumps({"id": 4, "op": "vision.ocr", "params": {"contains": "商店"}}))
        ocr_resp = json.loads(await ws.recv())
        items = ocr_resp.get("data", {}).get("items", [])
        if items:
            c = items[0]["center"]
            await ws.send(json.dumps({
                "id": 5,
                "op": "input.exec",
                "params": {"type": "click", "x": c["x"], "y": c["y"]}
            }))
            print(await ws.recv())

asyncio.run(main())
```

---

## 7. 外部 Agent 监督推荐闭环

1. **初始化与绑定**：`GET /api/overview` 确认账号池就绪 → `GET /api/windows` 选择目标窗口 → `POST /api/target/bind` 绑定后台窗口（默认待命不锁输入）→ 建立 `ws://127.0.0.1:17891/ws` 长连接并发送 `{"op": "subscribe"}`。
2. **下发任务**：发送 `agent.message`（短任务建议 `"auto_continue": false`，调试阶段建议 `"record": true`）；Skydive 会话就绪后后端自动加锁后台输入，无需将窗口切到前台。
3. **视觉 + 轨迹双重监督**：
   - 实时接收 `agent.message` 事件流观察 Skydive 的操作轨迹与文字汇报；
   - 遇到关键画面判断（如弹窗、颜色变化、提示文字）时，通过 `vision.pixel` / `vision.find_color` / `vision.ocr` / `vision.frame` 直接从后台直播流/WGC 帧核验真实画面；
   - 发现偏离目标或卡住时：既可发 `agent.message` 实时插话纠偏，也可直接通过 `input.exec` 精准补发后台键鼠指令（或 `input.release` 防卡键）。
4. **收尾与人工接管**：目标完成后发 `agent.stop`，后端自动封装 MP4 录像并**立即解除后台输入锁**（用户可立刻接管目标窗口）；随后可通过 `recordings.list` 复盘，稳定后使用 `POST /api/agent/extract-skill` 沉淀为 Skill。
