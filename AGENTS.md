# OpenDive 外部 Agent 监督接口指南 (`AGENTS.md`)

本文档面向外部 AI Agent（如 Codex、Claude Code、Antigravity 或自动化监督脚本），说明如何通过 OpenDive 内嵌的本地 HTTP API 读取对话历史、监控桌面 Agent 实时执行进度、实时纠偏发消息、控制会话启停与检查本地录像，从而实现 **外部 Agent 监督闭环**。

---

## 1. 服务地址与访问约束

- **默认基地址**：`http://127.0.0.1:17891`（启动时若指定 `--panel-port <PORT>` 则使用对应端口）。
- **Host / Origin 校验**：
  - 仅允许 `Host` 为 `127.0.0.1[:port]`、`localhost[:port]` 或 Tailscale `*.ts.net`；
  - 命令行 / 脚本直接发起请求时 **不要伪造跨站 `Origin`**（省略 `Origin` 头即可通过）；
  - **代理避坑**：若本机配置了全局 HTTP 代理（如 `127.0.0.1:7072`），请求本机面板时务必绕过代理（`curl --noproxy '*'` 或设置 `NO_PROXY=127.0.0.1,localhost`）。
- **数据格式**：除流式接口（SSE）和 MP4 下载外，请求与响应均为 `application/json; charset=utf-8`。

---

## 2. 核心监督 API 一览

### 2.1 获取对话历史与实时状态（核心轮询接口）

```http
GET /api/agent/history
```

返回当前选中的逻辑会话 ID、所有会话列表、实时运行状态（`live`）以及最多最近 300 条持久化消息（`messages`）：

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

#### `messages[].role` 字段含义
| `role` | 含义 | 监督判断要点 |
| --- | --- | --- |
| `user` | 人类或外部监督 Agent 发出的指令（若附加了 Skill，文本会包含 `<skill name="...">...</skill>` 与 `User request:`） | 确认任务目标与纠偏指令是否已送达 |
| `agent` | Skydive 桌面 Agent 的输出；以 `执行：` 开头的是具体键鼠动作（如 `执行：click(leftx1@800,270)`），其余为 Agent 发出的文字汇报（`ink`） | 观察动作轨迹是否陷入死循环、是否点错窗口、是否汇报阶段进展 |
| `auto` | OpenDive 自动续跑发出的「继续」（如静默 15 秒唤醒、阶段性汇报续跑） | 监控是否连续多次自动继续却无进展 |
| `system` | 会话错误（`错误：...`）或自动停止原因（如 `Idle 60s, stopped`、`无法继续：...`） | 捕获异常并决定是否纠偏重启 |
| `recording` | 录像落盘完成事件，内容为 JSON（`{name, dir, has_mp4, mp4_bytes, h264_bytes}`） | 获取录像标识，供后续检查或复盘 |

#### `live.state` 常见值
- `Idle` / `Done` / `Stopped` / `Disconnected`：当前无活跃实时推流会话；
- `Connecting`：正在握手建连；
- `Live`：正在实时推送桌面画面并执行指令；
- `Error`：上一次会话启动或运行异常结束。

---

### 2.2 发送任务 / 实时插话纠偏

```http
POST /api/agent/message
Content-Type: application/json
```

请求体：
```json
{
  "text": "当前没有切到游戏窗口，请先点击任务栏上的游戏图标再开始操作。",
  "skills": ["multi-pond-fishing"],
  "record": true
}
```

- `text`（必填，1–4000 字符）：要发送给桌面 Agent 的任务或纠偏指令。
- `skills`（可选，`string[]`，默认 `[]`）：要附加的本地 Skill 短名列表（不含 `.md` 后缀，可先通过 `GET /api/agent/skills` 查询）。
- `record`（可选，`bool`，默认 `false`）：
  - 设为 `true` 时，若当前正在录像会**先停止并后台封装上一份录像为 MP4**，并**立即开启一份新录像**保存推送给 Skydive 的直播流到本地；
  - 设为 `false` 时，若在活跃会话中发送且全局未开 Debug 录制，会自动结束临时录像。

行为说明：
- **当前对话处于 `Live` 状态时**：通过 WebRTC DataChannel (`input.text.append`) **实时插话纠偏（steer）**，不会中断当前直播；
- **当前空闲或切换了对话时**：自动启动一个新的 Skydive 实时会话，并自动拼接当前逻辑对话的最近历史作为上下文；
- **超长文本自动分段**：当附带 Skill 或上下文超过 Skydive `2048 UTF-8 bytes` 限制时，后端会自动按段落切分并分批投递，外部调用方无需手动截断。

响应（`202 Accepted`）：
```json
{
  "queued": true,
  "record": true,
  "attached_skills": ["multi-pond-fishing"],
  "prompt_chars": 2825
}
```

---

### 2.3 管理逻辑会话（新建 / 切换）

```http
POST /api/agent/new-session
```
创建并切换到一个全新空对话，返回 `{ "conversation_id": "<uuid>" }`。

```http
POST /api/agent/select-session
Content-Type: application/json

{ "conversation_id": "<uuid>" }
```
切换到已有对话。注意 `POST /api/agent/message` 始终作用于当前选中的 `conversation_id`。

---

### 2.4 停止当前实时任务

```http
POST /api/agent/stop
```
请求立即停止当前运行中的 Skydive 实时会话（`202 Accepted`）。若当前开启了录像，停止后会自动封装 `recording.mp4` 并在聊天记录追加一条 `role = "recording"` 的消息。

---

### 2.5 辅助观测接口（总览 / Skill / 录像 / 日志）

| 方法与路径 | 用途 |
| --- | --- |
| `GET /api/overview` | 查看面板地址、数据目录、`live` 状态、运行参数 `settings` 及脱敏账号池 `accounts` |
| `GET /api/agent/skills` | 获取本地可用 Skill 名称列表 `{ "skills": [...] }` |
| `GET /api/agent/models` | 获取可用于 Skill 提取的模型列表 |
| `POST /api/agent/extract-skill` | 对当前 `conversation_id` 流式提取并保存 Skill（SSE，`{"model":"gpt-6.3-astra"}`） |
| `GET /api/recordings` | 列出最近 30 份本地录像（含目录、MP4 大小、帧数、原始 prompt 与是否录制中） |
| `GET /api/recordings/<name>/mp4` | 下载或 Range 流式读取对应录像的 `recording.mp4` |
| `POST /api/recordings/<name>/reveal` | 在 Windows 资源管理器中定位并高亮该录像文件 |
| `GET /api/logs` | 读取最近 120 行脱敏运行日志（`path` 与 `tail`） |

---

## 3. 快速调用示例

### Bash / curl

```bash
# 1. 拉取当前对话历史与实时状态
curl --noproxy '*' -s http://127.0.0.1:17891/api/agent/history

# 2. 新建一个监督会话
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/agent/new-session \
  -H 'Content-Type: application/json' -d '{}'

# 3. 带 Skill 并开启录像模式发送指令
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/agent/message \
  -H 'Content-Type: application/json' \
  -d '{"text":"开始钓鱼","skills":["multi-pond-fishing"],"record":true}'

# 4. 实时纠偏（在 Live 期间直接插话）
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/agent/message \
  -H 'Content-Type: application/json' \
  -d '{"text":"鼠标偏左了，往右移 200 像素再按住左键","record":false}'

# 5. 停止当前任务
curl --noproxy '*' -s -X POST http://127.0.0.1:17891/api/agent/stop \
  -H 'Content-Type: application/json' -d '{}'
```

### PowerShell

```powershell
$base = "http://127.0.0.1:17891"

# 获取对话历史（建议记录 lastId 增量轮询）
$hist = Invoke-RestMethod "$base/api/agent/history" -NoProxy
$convId = $hist.conversation_id
$hist.messages | Where-Object { $_.conversation_id -eq $convId } | Select-Object -Last 10 id, role, text

# 发送消息（带 Skill 与录像）
$body = @{
  text   = "开始钓鱼"
  skills = @("multi-pond-fishing")
  record = $true
} | ConvertTo-Json -Compress
Invoke-RestMethod "$base/api/agent/message" -Method Post -ContentType "application/json; charset=utf-8" -Body ([System.Text.Encoding]::UTF8.GetBytes($body)) -NoProxy

# 查看最近录像与日志
Invoke-RestMethod "$base/api/recordings" -NoProxy
Invoke-RestMethod "$base/api/logs" -NoProxy
```

> 提示：PowerShell 发送中文 JSON 时建议像上面那样转为 UTF-8 字节数组，避免 Windows PowerShell 5.1 编码乱码。

---

## 4. 外部 Agent 监督推荐循环

外部监督 Agent 可以按以下闭环自治监督 OpenDive 桌面执行器：

1. **初始化检查**：调用 `GET /api/overview` 确认账号池至少有 1 个 `ready` 账号；如需隔离上下文，调用 `POST /api/agent/new-session`。
2. **下发任务**：调用 `POST /api/agent/message` 发送目标指令（调试阶段建议 `"record": true`），记下当前最新消息 `last_id`。
3. **增量巡检（每 3–5 秒）**：轮询 `GET /api/agent/history`，只处理 `conversation_id == 当前会话 && id > last_id` 的新增消息：
   - **正常推进**：看到合理的 `执行：...` 动作或阶段进展 `agent` 文本，继续等待；
   - **偏离目标 / 无效循环**：连续出现重复无意义点击、切错窗口、或多次 `auto` 自动继续后仍无实质进展，直接再调 `POST /api/agent/message` 下发精准纠偏指令（运行中会自动 `steer`）；
   - **异常中止**：遇到 `role == "system"` 且内容含 `错误：` / `Idle ... stopped` / `无法继续：` 时，先查 `GET /api/logs` 和最新录像目录的 `events.jsonl` 定位原因，再决定是修正指令重试还是向人类汇报；
   - **目标完成**：确认任务达成后，若 `live.state == "Live"` 则调用 `POST /api/agent/stop` 及时收尾释放额度与保存最终 MP4 录像。
4. **事后复盘与沉淀**：通过 `GET /api/recordings` 找到本次录像目录（含 `recording.mp4`、`events.jsonl`、`manifest.json`）进行复盘，若流程稳定可调用 `POST /api/agent/extract-skill` 沉淀为新 Skill。
