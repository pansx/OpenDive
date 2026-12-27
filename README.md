# OpenDive

[![GitHub](https://img.shields.io/badge/GitHub-MARYCOMPLEX%2FOpenDive-181717.svg?logo=github)](https://github.com/MARYCOMPLEX/OpenDive)
[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org/)
[![Platform: Windows x64 only](https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64%20Only-0078D6.svg)](https://www.microsoft.com/windows)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)
[![Linux DO](https://img.shields.io/badge/Community-Linux%20DO-2563EB.svg)](https://linux.do/)

**OpenDive**（`opendive.exe` + 纯 Rust 用户态后台引擎 `opendive_hook.dll`）是一款面向 OpenAI Skydive 计算机操控协议的高性能 **Windows x64** 客户端与桌面自动化引擎。

OpenDive 的核心能力在于**真正可用的纯后台窗口操作**：你可以把游戏或桌面应用留在后台（即使被浏览器、IDE 或其他窗口完全遮挡），让一个或多个 Skydive / 外部 Agent 会话在后台独立看画面、点鼠标、敲键盘，而你照常使用自己的真实鼠标、键盘和前台屏幕办公娱乐——**不抢焦点、不占鼠标、不切窗口，并在停止时立即自动解锁，随时无缝人工介入**。

> **平台支持说明**  
> OpenDive 仅支持 **Windows 10 / 11（64 位 x64）**，底层依赖原生 Win32 API、Windows Graphics Capture (WGC)、`SkydiveRTC.dll` 以及 64 位纯 Rust 用户态 `opendive_hook.dll`。

---

## 核心亮点：为什么选择 OpenDive 做后台操作？

- **纯后台抓帧 + 后台键鼠（不抢焦点、不被遮挡）**
  - **视觉采集**：基于 **Windows Graphics Capture (WGC)** 直接抓取目标窗口 GPU 合成帧（不可用时自动平滑回退 `PrintWindow(PW_RENDERFULLCONTENT)`），即使窗口被其他应用完全遮挡也能清晰采集 DX11/DX12/OpenGL/Vulkan 与常规桌面画面。
  - **输入注入**：内置 **零注入消息模式（`wgc_msg`）** 与 **完整纯 Rust Hook 模式（`native_hook`）**，覆盖传统 Win32 控件、Electron/浏览器、以及通过 `GetAsyncKeyState` / `GetCursorPos` / **Raw Input (`WM_INPUT` + `GetRawInputData`)** 轮询输入的 64 位现代游戏。
- **按需动态加锁 & 自动解锁（随时人工介入不卡手）**
  - 绑定后台窗口后，Hook 默认处于 **待命透传态（`FLAG_ACTIVE = 0`）**，完全不锁定原生键鼠；
  - 仅在 **Skydive 正在执行任务**、**测试沙盒交互期间** 或 **API 执行单批键鼠指令期间** 自动开启输入锁；
  - **点击确认、停止会话、任务完成、闲置超时、报错断线或关闭弹窗时立刻释放所有虚拟按键并解除锁定**，人工随时可以切回窗口接管；另有 5 秒心跳看门狗防止异常残留。
- **多会话并发 · 每窗口独立隔离**
  - 每个逻辑对话（`conversation_id`）独立绑定不同 `HWND`，各自拥有独立的 WGC 抓帧器、输入路由、直播帧缓存、录像文件与对话历史；
  - 支持同时并发运行多个后台窗口会话，互不串扰（仅前台全屏桌面会话之间互斥）。
- **可视化窗口绑定 & 8 FPS 实时交互测试沙盒**
  - 聊天界面支持按 **进程文件名（`exe_name`）与窗口标题** 实时检索当前所有顶层 `HWND`；
  - 选中窗口后进入 3 选项卡模式选择（前台全屏 / 零注入后台 / 完整 Hook 后台），即刻以浏览器可视区 **80% 等比缩放 + 8 FPS 零压缩 BMP** 展示实时画面，支持直接在画布上点击、拖拽、滚轮（自动换算为缩放前 1:1 真实坐标）以及全键盘透传验证，确认后立即解锁进入待命。
- **外部 Agent 监督闭环（HTTP + 低延迟 WebSocket）**
  - 内置 `http://127.0.0.1:17891` 与 `ws://127.0.0.1:17891/ws` 接口，开放零拷贝取帧、单点/批量取色、区域找色、常驻 **PaddleOCR** 文字识别、全量后台/前台键鼠直调、实时轨迹订阅与插话纠偏（详见 [AGENTS.md](AGENTS.md)）。
- **纯前端图色键鼠脚本 CLI 模式（无浮窗、无输入框、即跑即退）**
  - 通过 `--cli <JSON>` / `--script <JSON|->` / `--script-file <PATH>` 以纯前端脚本模式运行：不启动浮窗与 Web 服务、不连 Skydive、零额度消耗，支持单条指令或 **JSON 数组连续复杂脚本**（后台绑定、抓图、取色、找色、PaddleOCR、`wait_color`/`wait_ocr`/`click_ocr`/`$last.center` 坐标联动与全量键鼠），执行完自动解锁卸载并输出纯净 JSON 到 `stdout` 后立即退出；
  - 已内置标准 Agent Skill（[skills/opendive/SKILL.md](skills/opendive/SKILL.md)），同时覆盖「Skydive 视觉控制」与「纯图色键鼠脚本 CLI」两种用法。
- **执行中极简悬浮窗（不挡画面）**
  - Skydive 开始执行后，置顶悬浮窗自动收起隐藏输入框，仅保留紧凑的 **「停止按钮 + ×」**（其余区域完全透明鼠标穿透）；将鼠标移到停止按钮上才自动平滑展开完整输入框与状态栏。
- **前后端 CPA 分离（Tailscale + API Key）**
  - **后端（CPA 号池服务器）**：默认监听 `0.0.0.0:17891`（支持 `--cpa-server` 无头常驻且不弹 UAC），集中管理 CPA/Codex 账号池、OAuth 单点刷新与 429 冷却轮换，自动生成强随机 `cpa_api_key`（`odk_...`），明文 Token 永不离开服务器；
  - **前端（边缘自动化设备）**：在设置页填入远端 CPA 后端的 Tailscale 地址（`https://3090.xxx.ts.net` 或 `http://100.x.y.z:17891`）与 API Key，即可 0 账号运行——本地独立保存会话历史、执行后台抓帧/图色/OCR/键鼠与录像，建连后 WebRTC 媒体流本地直连 OpenAI，零服务器视频带宽开销。
- **开箱即用的多账号池、录像与 Token 控制**
  - 内置 CPA（`CLIProxyAPI`）/ Codex 多账号池（同邮箱多工作空间隔离、5h/7d 额度监控、OAuth 自动续期、`failover`/`round_robin`/`pinned` 轮换）、按会话开关「**自动继续**」（默认关闭，短任务省 Token）与一键 **录像模式**（自动封装 MP4 并在聊天内支持预览、下载与资源管理器定位）。

---

## 后台操作架构与实现原理

OpenDive 采用 Rust Workspace 多 Crate 架构，将主程序（`opendive`）、共享内存 IPC 控制器（`crates/opendive-bg-ipc`）与注入式用户态 Hook 动态库（`crates/opendive-hook`）清晰解耦：

```text
┌────────────────────────────────────────────────────────────────────────────┐
│                           OpenDive 主进程 (opendive.exe)                    │
│  WebUI 聊天 / 8FPS 交互沙盒 / Skydive 多会话并发 / HTTP + WS 外部监督 API    │
└───────────┬──────────────────────────────────────────────┬─────────────────┘
            │ Per-Session TargetManager (按 conversation_id 隔离)             │
            ▼                                              ▼
┌───────────────────────────┐                ┌───────────────────────────────┐
│   后台视觉采集 (WGC)       │                │   后台输入执行 (CommandExecutor) │
│ • Windows Graphics Capture│                │ • wgc_msg: 修复版 PostMessageW│
│ • 回退 PrintWindow(FULL)  │                │ • native_hook: BgHookController│
│ • 1280×720 推流 / 24b BMP │                │   + 共享内存 SharedBgState    │
└───────────────────────────┘                └───────────────┬───────────────┘
                                                             │ 无锁原子写 + 500ms 心跳
                                                             ▼
                                             ┌───────────────────────────────┐
                                             │  目标 64 位进程 (opendive_hook) │
                                             │ • 16 项 user32 MinHook 掩码    │
                                             │   0xFFFF (焦点/光标/Raw/LL钩子)│
                                             │ • WndProc 子类化消息过滤与重放 │
                                             │ • 5s 看门狗失联自动安全卸载    │
                                             └───────────────────────────────┘
```

### 1. 四种目标运行模式对比

| 模式 | 画面采集 | 键鼠注入方式 | 是否注入 DLL | 典型适用目标 |
| --- | --- | --- | --- | --- |
| **`auto`**（推荐默认） | WGC → `PrintWindow` | 64 位进程优先 `native_hook`，32 位或无权限自动回退 `wgc_msg` | 按需自动 | 绝大多数后台窗口 |
| **`native_hook`** | WGC → `PrintWindow` | 共享内存虚拟态 + 16 项 user32 Hook（含 `GetRawInputData` 键鼠、`WindowFromPoint`、`WH_MOUSE_LL`/`WH_KEYBOARD_LL`）+ `PostMessageW` / 合成 `WM_INPUT` | 是（纯用户态 x64） | DX11/DX12/OpenGL/Vulkan 游戏、Raw Input 游戏、UU 远程（`GameViewer.exe`）等远程桌面与失焦即暂停应用 |
| **`wgc_msg`** | WGC → `PrintWindow` | 修复版 `PostMessageW`（客户区缩放、`MK_*` 掩码、硬件扫描码 `lParam`、`ClientToScreen` 滚轮） | 否（零注入） | 记事本、浏览器、Electron、常规 Win32 界面软件 |
| **`desktop`** | GDI 全屏桌面采集 | 前台绝对坐标 `SendInput`（硬件扫描码 + UTF-16 Unicode） | 否 | 需跨多个窗口操作的整屏任务 |

### 2. `native_hook` 16 项用户态 Hook 清单（`hook_mask = 0xFFFF`）

`opendive_hook.dll` 在目标 64 位进程内通过 MinHook 挂接 15 个 `user32.dll` API，并对目标 `HWND` 施加第 16 项 `WndProc` 子类化过滤与低级钩子重放：

| 类别 | Hook 目标 | 作用说明 |
| --- | --- | --- |
| **焦点伪装** | `GetForegroundWindow`、`GetActiveWindow`、`GetFocus` | 窗口在后台被遮挡时仍向目标进程返回主 `HWND` / 最深层命中子窗口，防止游戏与远程桌面失焦忽略输入 |
| **虚拟光标与遮挡伪装** | `GetCursorPos`、`SetCursorPos`、`ClipCursor`、`GetClipCursor`、`GetMessagePos`、`WindowFromPoint` | 将虚拟后台坐标映射至目标窗口客户区，隔离系统真实鼠标位置与锁屏范围，并在窗口被遮挡时令 `WindowFromPoint` 仍命中目标最深层子画布 |
| **轮询按键与鼠标状态** | `GetAsyncKeyState`、`GetKeyState`、`GetKeyboardState` | 精准提供虚拟鼠标左/右/中键与 256 个虚拟键实时按下状态，适配按帧轮询引擎 |
| **Raw Input 键鼠注入** | `GetRawInputData` + `WM_INPUT` 环形队列（`ODRI` 键盘 / `ODRM` 鼠标） | 拦截通过 `RegisterRawInputDevices` 读取键盘与鼠标的现代游戏/远程桌面，从无锁 64 槽环形队列构造标准 x64 `RAWINPUT`（`RAWKEYBOARD` 40B / `RAWMOUSE` 48B） |
| **低级键鼠钩子代理** | `SetWindowsHookExW`、`UnhookWindowsHookEx`（`WH_MOUSE_LL` / `WH_KEYBOARD_LL`） | 锁定期间隔离真实物理键鼠不串入后台窗口，并通过 `WM_OPENDIVE_LL_DISPATCH` 在目标 UI 线程重放合成 `MSLLHOOKSTRUCT` / `KBDLLHOOKSTRUCT` 事件 |
| **窗口消息过滤** | `WndProc` 子类化 | 拦截后台失焦通知（`WM_ACTIVATEAPP(0)`/`WM_KILLFOCUS`），在锁定期间屏蔽物理鼠键与非合成 `WM_INPUT` 串入，同时放行 OpenDive 合成消息 |

> 当 `SharedBgState.flags` 的 `FLAG_ACTIVE` 位为 `0`（待命态）时，上述全部 16 项 Hook 均会在 `< 1 µs` 内直接透传给原始 Win32 函数，对目标程序零干扰。

### 3. 按需锁定与自动解锁生命周期

OpenDive 对每个绑定会话维护引用计数锁（`preview_locked` + `session_locks` + `direct_locks`），彻底解决「绑定后人工无法操作窗口」的痛点：

| 阶段 | Hook 状态 | `input_locked` | 行为说明 |
| --- | --- | --- | --- |
| **绑定完成 / 空闲待命** | 已注入（待命） | `false` | 所有 Hook 透明透传，你可直接切过去用真实键鼠游玩/操作 |
| **打开测试沙盒并切到 `native_hook`** | 已激活（测试锁） | `true` | 在浏览器预览画布中点击、拖拽、按键直接发往后台验证 |
| **点击测试弹窗「确认」/ 取消 / 关闭 / 刷新** | 立即切回待命 | `false` | 清空全部虚拟按键状态并解除锁定，归还人工控制权 |
| **Skydive 会话进入 `Live` 开始执行** | RAII 自动激活 | `true` | 发送非抢焦焦点唤醒消息并接管后台键鼠执行操作 |
| **Skydive 停止 / 完成 / 闲置 / 报错 / 断线** | RAII 自动待命 | `false` | 自动释放按键并立即解锁，方便随时人工介入 |
| **外部调用 `POST /api/input/exec`** | 批次期间短暂激活 | `true → false` | 仅在指令列表执行瞬间加锁，返回前立即自动解锁 |
| **解绑会话 / OpenDive 退出** | 安全卸载 | `false` | 同进程最后一个绑定会话解绑时触发 `FreeLibraryAndExitThread` 彻底卸载；主进程崩溃超过 5 秒由看门狗自动卸载 |

### 4. 安全边界与适用声明

- `opendive_hook.dll` 严格限定为 **纯用户态（Ring 3）本地窗口自动化机制**，不包含任何内核驱动、内存特征修改或反作弊绕过逻辑；
- **仅适用于** 本地单机游戏、常规桌面软件、开发测试工具等 **无反作弊保护的 64 位进程**；
- 请勿对启用了反作弊系统（如 EAC、BattlEye、Vanguard、ACE 等）的联机游戏使用 `native_hook`，请遵守对应软件与游戏的服务条款。

---

## WebUI 后台绑定与实时测试流程

启动 OpenDive 后访问 `http://127.0.0.1:17891/`（或点击置顶悬浮窗右侧设置图标 / 右键悬浮窗）：

1. **打开窗口选择器**
   - **新会话**：在聊天区中央空白页直接点击 **「选择绑定窗口」**；
   - **已有会话**：点击左侧会话列表名称右侧的 **绑定图标**（或顶部状态栏的绑定按钮）。
2. **检索并选中目标窗口**
   - 在搜索框输入 **进程文件名**（如 `sora_2nd.exe`、`notepad.exe`）或 **窗口标题关键词**，列表会实时展示 `exe_name`、标题、类名、`PID`、客户区分辨率与 `HWND`；
   - 点击目标右侧的 **「选择（后台）」** 进入第二步（不选或点击解绑则保持前台全屏模式）。
3. **三选项卡模式切换与 8 FPS 实时交互测试**
   - 弹窗切换为 **「前台桌面 (`desktop`)」/「零注入后台 (`wgc_msg`)」/「完整后台 Hook (`native_hook`)」** 三个选项卡；
   - 切换任意选项卡后，立即按浏览器可视区域 **80% 等比缩放**、以 **8 FPS** 实时显示对应采集链路下的真实画面；
   - **直接实测**：在实时画面上点击左/右/中键、拖拽、滚动滚轮（自动换算为缩放前的 1:1 真实客户区坐标），并可直接敲击键盘（含 `F`、`ESC`、功能键、组合键）实时验证目标是否响应；
   - **点击右下角「确认」**：保存绑定模式并**立即解除输入锁定**，之后即可在聊天框下发任务。
4. **并发与运行控制**
   - 左侧可随时「新建会话」并绑定另一个窗口，多个后台会话可同时点击发送并行运行；
   - 输入框工具栏提供 **「录像模式」**（自动录制并封装 MP4，在聊天气泡内支持预览、下载与资源管理器定位）与 **「自动继续」**（默认关闭，按会话热切换，短任务不浪费 Token）。

---

## 外部 Agent 监督与低延迟接口

OpenDive 原生支持外部 AI Agent（Codex、Claude Code、Antigravity 或自定义脚本）作为监督者，结合 Skydive 形成 **「视觉核验 + 轨迹监控 + 后台精准补刀」** 闭环：

- **HTTP 基地址**：`http://127.0.0.1:17891`（请求本机务必绕过代理：`curl --noproxy '*'`）
- **WebSocket 长连接**：`ws://127.0.0.1:17891/ws`（`TCP_NODELAY`，支持事件订阅与毫秒级取色/键鼠触发）

核心能力速览：
- **后台目标管理**：`GET /api/windows`、`POST /api/target/bind`、`POST /api/target/lock`、`POST /api/target/unbind`、`GET /api/target/status`、`GET /api/target/all`
- **图色与 OCR**：`GET|POST /api/vision/frame`（支持 `format=png|bmp|base64`、`roi`、`save_path`）、`GET|POST /api/vision/pixel`、`POST /api/vision/find_color`、`POST /api/vision/ocr`（常驻 PaddleOCR）
- **键鼠直调**：`POST /api/input/exec`（支持 `coord_space: frame|client|screen`）、`POST /api/input/release`、`GET /api/input/state`
- **Agent 对话与 Skill**：`GET /api/agent/history`、`POST /api/agent/message`、`POST /api/agent/stop`、`POST /api/agent/extract-skill`、`GET /api/recordings`

完整协议字段、WS `op` 列表与 `curl`/Python 调用示例请查阅 **[AGENTS.md](AGENTS.md)**。

---

## 前后端分离部署（边缘自动化 + 远端 CPA 号池）

如果你在服务器（例如 3090）上集中维护着 CPA / Codex 多账号池，希望在本地多台边缘设备上跑 OpenDive 自动化并共享服务器额度，只需通过 **Tailscale + API Key** 开启前后端分离：

```text
[边缘前端设备: OpenDive]                          [CPA 后端服务器 (如 3090): OpenDive]
• 本地存储对话 Session & 录像                     • 默认监听 0.0.0.0:17891 (--cpa-server)
• 本地绑定后台窗口 / WGC 抓帧 / Hook 键鼠          • 集中持有 CPA 号池与单点 OAuth 刷新
• 本地执行图色 / PaddleOCR / WebRTC 媒体直连      • 强制 API Key 鉴权，明文 Token 永不离开
        │                                                       │
        ├── POST /api/cpa/skydive/offer (Tailscale + Bearer) ──▶┼── 选号 / 刷新 / 429 切换 -> chatgpt.com/realtime/sd
        ◀── 返回 answer_sdp + session_id ───────────────────────┤
        └── 本地 SkydiveRTC 直连 OpenAI WebRTC（零视频中转延迟）
```

### 快速配置步骤

1. **后端服务器（3090）启动 CPA 服务**（默认监听 `0.0.0.0:17891`，自动生成持久化 API Key `odk_...`）：
   ```powershell
   # 无头常驻跑 CPA 后端（无需 UAC 提权，自动打印监听地址与 Key 摘要）
   .\target\release\opendive.exe --cpa-server --panel-port 17891
   ```
   通过本地或 Tailscale 打开管理面板（`http://100.x.y.z:17891` 或 `https://3090.xxx.ts.net`），在 **「账号池」页面顶部** 直接查看并复制 **本机 CPA API Key**（首次没有时自动生成一次并持久化保存，重启不会变化）。
2. **本地边缘设备连接远端 CPA 后端**：
   - **WebUI 配置**：打开本地 OpenDive 面板 →「设置 → 边缘前端 · 远端 CPA 后端」，填入远端 Tailscale 地址与 API Key，点击 **「测试远端连接」** 验证通过后保存即可（留空即切回本机号池）；
   - **或命令行直连**：
     ```powershell
     .\target\release\opendive.exe --panel --remote-cpa "http://100.x.y.z:17891" --remote-cpa-key "odk_你的密钥"
     ```
   - 边缘端会自动绕过本机 HTTP 代理（`no_proxy`）直连 Tailscale；所有会话记录、后台窗口绑定、图色/OCR、键鼠控制与录像均留在边缘设备本地。

---

## 多账号池、额度监控与本地安全

OpenDive 保留并增强了完整的 CPA / Codex 兼容多账号池与高可靠网络层（`rustls` + HTTP/2，自动适配系统代理 / 环境变量与直连回退）：

- **灵活导入**：首次启动自动检测 `~/.codex/auth.json`；支持在 Web 面板导入 CPA 平铺 `codex-*.json`、官方 Codex 嵌套 `auth.json`、`agent_identity` 结构、JSON 数组 / NDJSON、多文件拖拽上传与本机一键扫描。
- **多工作空间与额度监控**：以 `account_id` 为主去重键实现同邮箱多工作空间隔离；实时查询 **5 小时 / 7 天** 额度进度与重置倒计时；支持 OAuth 自动续期（含 `refresh_token` 轮换）与 `failover` / `round_robin` / `pinned` 三种调度策略（429 自动 15 分钟冷却切换）。
- **本地与 Tailscale 安全设计**：后端默认监听 `0.0.0.0`，Web 面板严格限制仅放行回环（`127.0.0.1` / `localhost`）与 Tailscale 网段（`*.ts.net` / `100.64.0.0/10` / `fd7a:115c:a1e0::/48`）并强制校验同源 `Origin` 防止 DNS Rebinding；所有 `/api/cpa/*` 中继接口强制校验 `Bearer <cpa_api_key>`，明文 Token 永不回显也不跨网传输；本地配置存储在 `%APPDATA%\OpenDive\`（可通过 `OPENDIVE_HOME` 自定义）。

---

## Workspace 目录结构

```text
OpenDive/
├── Cargo.toml                         # Rust Workspace 根配置（含 bg-ipc 与 hook 动态库）
├── README.md                          # 本文档
├── AGENTS.md                          # 外部 Agent 监督、后台绑定、图色/OCR 与 WS 接口指南
├── crates/
│   ├── opendive-bg-ipc/               # 共享内存无锁协议 SharedBgState、RawInput 环形队列与 BgHookController
│   │   └── src/
│   │       ├── protocol.rs            # 原子状态布局、标志位、RawInput 合成编码与 13 项 Hook 掩码
│   │       ├── controller.rs          # x64 进程校验、DLL 注入、待命/按需加锁、500ms 心跳与卸载
│   │       └── lib.rs
│   └── opendive-hook/                 # 纯 Rust 64 位 cdylib -> opendive_hook.dll
│       ├── src/
│       │   ├── lib.rs                 # 安全 DllMain 工作线程与 100ms 看门狗自卸载
│       │   ├── hooks.rs               # 12 项 user32 MinHook Detour（焦点/光标/按键/GetRawInputData）
│       │   └── wndproc.rs             # WndProc 子类化过滤、失焦屏蔽与物理输入隔离
│       └── tests/live_hook_e2e.rs     # 真实进程注入、状态伪装与安全卸载端到端测试
├── scripts/
│   └── e2e_workbench.py               # 原生 Win32 端到端闭环验证工作台
└── src/
    ├── main.rs                        # CLI 参数解析与 GUI / Headless / Panel-Only 入口
    ├── core/
    │   ├── target.rs                  # 多会话 HWND 枚举、Per-Session 绑定管理与 RAII 输入锁状态机
    │   ├── vision.rs                  # 零拷贝直播帧/WGC 取图、取色、区域找色、常驻 PaddleOCR 与直调键鼠
    │   ├── session.rs                 # 多会话并发编排（WebRTC / 音视频 / 指令执行 / 按需加锁 / 录像）
    │   ├── accounts.rs                # 多账号池、OAuth 续期、实时额度与多会话状态管理
    │   ├── auth.rs                    # ~/.codex/auth.json 解析与 JWT Claims
    │   ├── proxy.rs                   # 环境变量与 WinINet 注册表代理探测
    │   └── logx.rs                    # 自动脱敏（Bearer Redaction）日志器
    ├── media/
    │   ├── wgc.rs                     # Windows Graphics Capture (WGC) 后台窗口硬件抓帧
    │   ├── capture.rs                 # 桌面/窗口采集、ffmpeg H.264 管道与零依赖 PNG 导出
    │   └── audio.rs                   # 48 kHz 单声道 PCM16 FIFO 麦克风推流
    ├── input/
    │   ├── executor.rs                # 前台 SendInput + 后台 PostMessageW/BgHook/RawInput 双通道执行器
    │   ├── keymap.rs                  # 全量虚拟键映射（含左右修饰键与小键盘）与扫描码打包
    │   └── protocol.rs                # computer.commands 流式聚合与 NTP 回传
    ├── net/
    │   ├── rtc.rs                     # SkydiveRTC.dll 安全封装
    │   └── signaling.rs               # rustls HTTP/2 信令客户端与快速故障切换
    ├── platform/
    │   └── win32.rs                   # 原生 Win32 FFI 声明（含进程名查询与 WM_INPUT）
    ├── ui/
    │   ├── mod.rs                     # 置顶胶囊浮窗、IME 输入、面板入口与事件循环
    │   └── render.rs                  # 纯 Rust 2D SDF 光栅化渲染
    └── web/
        ├── mod.rs                     # 127.0.0.1 HTTP/1.1 服务（含零压缩 BMP 帧、目标锁与录像流）
        ├── ws.rs                      # 低延迟 RFC 6455 WebSocket 服务（图色/键鼠/目标/实时推送）
        └── panel.html                 # 现代化单页 WebUI（聊天、窗口选择器、8FPS 交互测试沙盒、账号池）
```

---

## 运行环境要求

1. **操作系统**：Windows 10 / 11（64 位 x64）。
2. **管理员权限（强烈推荐）**：release 版内嵌 `requireAdministrator` manifest。向管理员权限运行的游戏或应用发送后台消息/注入 `opendive_hook.dll` 时，OpenDive 必须拥有同等或更高权限，否则会被 Windows UIPI 拦截。
3. **账号凭证（二选一）**：已登录本地 Codex（`%USERPROFILE%\.codex\auth.json`），或在 Web 面板导入 CPA `codex-*.json` 凭证。
4. **WebRTC 运行时**：已安装 OpenAI Codex 桌面版（自动定位 `SkydiveRTC.dll`），或设置环境变量 `SKYDIVE_RTC_DIR` / 将 DLL 放在可执行文件同目录。
5. **FFmpeg**：用于 H.264 推流与录像 MP4 封装，确保 `ffmpeg.exe` 在 `PATH` 中，或放在可执行文件同目录，或设置 `FFMPEG_PATH`。
6. **GPU PaddleOCR（PP-OCRv6，项目内自包含 `.venv-ocr`）**：运行一键脚本 `powershell -ExecutionPolicy Bypass -File scripts\setup_ocr_venv.ps1` 即可在项目根目录创建独立 `.venv-ocr`（内含 `paddlepaddle-gpu` CUDA 12.6 + `paddleocr >= 3.7.0`），无需依赖外部 Python/Conda；OpenDive 会自动优先加载 `.venv-ocr\Scripts\python.exe` 并默认使用 GPU `PP-OCRv6_medium`。

---

## 编译、测试与运行

已在 Rust `stable-x86_64-pc-windows-gnu`（MinGW-w64）与 MSVC 工具链下验证。**务必使用 `--workspace` 编译**，使 `opendive.exe` 与 `opendive_hook.dll` 同时产出在同一目标目录下：

```powershell
# 全工作空间严格编译检查（同时构建 opendive.exe 与 opendive_hook.dll）
$env:RUSTFLAGS = "-D warnings"
cargo build --workspace

# 运行全工作空间单元测试 + 真实 DLL 注入/状态伪装/安全卸载 E2E 测试
cargo test --workspace

# 编译发布版（产物位于 target\release\opendive.exe 与 target\release\opendive_hook.dll）
cargo build --workspace --release
```

> **提示**：运行时 `opendive.exe` 会自动在同目录（及 `crates/opendive-hook/target/{debug,release}`）查找 `opendive_hook.dll`；分发或移动 release 产物时，请将 `opendive.exe` 与 `opendive_hook.dll` 放在同一文件夹中。

### 快速启动

```powershell
# 推荐：仅启动本地 Web 面板并在浏览器打开（适合后台多窗口操作）
.\target\release\opendive.exe --panel-only --panel --panel-port 17891

# 默认：启动置顶浮窗 + 本地 Web 面板（默认监听 127.0.0.1:17891）
.\target\release\opendive.exe --panel --no-mic

# 无头命令行模式：绑定指定标题窗口执行一次性任务
.\target\release\opendive.exe --headless --no-mic --window-title "Notepad" --prompt "输入 Hello OpenDive" --timeout 30
```

常用命令行参数：

```text
--panel                    启动时自动在浏览器打开内置 Web 管理面板
--panel-only               仅运行 Web 管理面板 / CPA 后端（不启动浮窗）
--cpa-server               无头常驻 CPA 账号池后端模式（默认监听 0.0.0.0，不弹 UAC）
--panel-bind <ADDR>        指定 HTTP 监听地址（默认: 0.0.0.0）
--panel-port <PORT>        指定监听端口（默认: 17891）
--cpa-api-key <KEY>        覆盖本机 CPA 后端 API Key
--remote-cpa <URL>         边缘前端连接的远端 CPA 后端地址（如 https://3090.xxx.ts.net）
--remote-cpa-key <KEY>     连接远端 CPA 后端使用的 API Key
--cli / --script <JSON|->  无浮窗纯图色键鼠脚本 CLI 模式（支持单对象或 JSON 数组，执行完即退，'-' 读 stdin）
--script-file <PATH>       从文件读取 JSON 脚本数组并执行（stdout 输出纯净 JSON）
--ocr <IMAGE_PATH>         一键传图执行 GPU PaddleOCR（默认 PP-OCRv6_medium，输出纯净 JSON 后退出）
--ocr-model <TIER>         PP-OCRv6 模型档位: tiny | small | medium（默认: medium）
--gpu / --cpu              强制 GPU 或 CPU 运行 PaddleOCR（默认自动探测 CUDA GPU）
--hwnd <DEC|0xHEX>         CLI 脚本模式前置绑定目标 HWND
--mode <MODE>              CLI 脚本模式绑定方式: auto | native_hook | wgc_msg | desktop
--coord-space <SPACE>      CLI 脚本默认坐标系: frame | client | screen
--keep-going               CLI 脚本单步失败时继续执行后续步骤
--headless                 无浮窗模式运行并在结束时输出 JSON 统计摘要
--prompt <TEXT>            初始任务指令
--model <MODEL>            覆盖模型名称（默认读取面板配置）
--reasoning <LEVEL>        推理强度 low | medium | high（默认: low）
--fps <N>                  推流帧率 1..30（默认: 8）
--window-title <TITLE>     启动时直接绑定指定 Win32 窗口
--no-mic                   禁用麦克风采集
--debug / --debug-dir      开启 Debug 全生命周期录制（H.264 / WAV / events.jsonl）
--log <PATH>               自定义日志文件路径
```

---

## 常见问题排查

- **后台画面全黑或无法捕获**：确认目标窗口**未最小化**（Windows 最小化窗口会停止桌面合成；只需将其留在后台被其他窗口遮挡即可，不要点击最小化按钮）；同时确认系统为 Windows 10 1903+ 以支持 WGC。
- **后台鼠标点击有效但游戏内键盘无反应**：在测试弹窗切换到 **「完整后台 Hook (`native_hook`)」** 模式。许多 64 位 DX 游戏通过 Raw Input (`WM_INPUT` / `GetRawInputData`) 读取键盘，仅 `PostMessageW` (`wgc_msg`) 无法触达，需使用 `native_hook`（并确认状态显示 `Hook 0x1FFF`）。
- **注入 `opendive_hook.dll` 失败或自动回退 `wgc_msg`**：检查两点——① 目标进程是否为 64 位（32 位进程会自动回退 `wgc_msg`）；② 目标进程是否以管理员权限运行，若是请以管理员权限启动 `opendive.exe`；③ `opendive_hook.dll` 是否与 `opendive.exe` 位于同一目录。
- **游戏操作时卡住或想立即手动接管**：在测试弹窗点击「确认」/「取消」，或在聊天页点击「停止」都会立刻自动解锁；外部脚本也可随时调用 `POST /api/target/lock {"locked": false}` 与 `POST /api/input/release` 兜底解锁。
- **代理环境下访问本地接口报 502 / 连接失败**：访问 `127.0.0.1:17891` 时务必绕过本地代理（如 `curl --noproxy '*'` 或设置 `NO_PROXY=127.0.0.1,localhost`）。
- **找不到 `SkydiveRTC.dll` 或 `ffmpeg.exe`**：确认已安装 OpenAI Codex 桌面版（或设置 `SKYDIVE_RTC_DIR`），并确保 `ffmpeg.exe` 在 `PATH` 或 `FFMPEG_PATH` 中。

---

## 社区致谢

本项目在网络排障思路、客户端协议分析与分享实践上获得了 **[Linux DO 社区](https://linux.do/)** 的启发与支持。诚挚认可并推荐真诚、友善、团结、专业的技术交流社区 —— **[Linux DO](https://linux.do/)**。

---

## 免责声明与许可

- 本项目为社区独立开发的第三方实验性客户端，与 OpenAI 无任何官方关联；请仅在本人合法授权的账号与设备上使用，并遵守 OpenAI 及目标软件的服务条款。
- 本项目基于 [MIT License](LICENSE) 开源。
