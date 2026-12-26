---
name: opendive
description: Operate Windows desktop or background windows via OpenDive in two modes: (1) Full Skydive AI computer-use & supervisor mode (HTTP/WebSocket supervision, real-time steering, recording, multi-session background window binding via WGC + native_hook/RawInput, remote CPA backend), or (2) Headless zero-UI CLI script mode (`--cli` / `--script` / `--script-file`) that executes one-shot or multi-step JSON-array vision (screenshot, pixel color, find_color, PaddleOCR) and direct mouse/keyboard actions and exits immediately without Skydive or OpenAI credits. Use whenever automating Windows apps/games in foreground or background, taking screenshots/colors/OCR, running deterministic click/key sequences, or supervising a Skydive desktop agent.
---

# OpenDive Desktop & Background Automation Skill

OpenDive (`opendive.exe`) supports **two distinct operating modes** on Windows 10/11 x64. Pick the right mode up front:

| Mode | When to use | UI / Network | Lifecycle |
| --- | --- | --- | --- |
| **Mode 1: Pure Vision/Input Script CLI (`--cli` / `--script` / `--script-file`)** | Deterministic scripts: enumerate windows, capture frame, check pixel/color, OCR text, click/hold/type, wait for color/text, run a JSON array of chained steps | **No UI, no input box, no web server, no Skydive, 0 OpenAI quota** | Runs command(s), prints pure JSON to `stdout`, releases all keys/hooks, **exits immediately** |
| **Mode 2: Full Skydive AI Control + Supervision (Daemon / Panel / HTTP + WS)** | Complex visual tasks where Skydive vision-agent plans & drives the desktop/background window, while an external agent monitors history, verifies with vision/OCR, steers, or injects corrective clicks | Floating pill (auto-collapses to Stop + × while running; hover Stop to expand) + local Web panel + HTTP/WS API (`127.0.0.1:<port>`, default `17891` or configured port) | Long-running daemon; supports concurrent multi-session background windows & remote CPA backend |

> **Binary location**: `opendive.exe` (typically `C:\Users\pansx\orca\OpenDive\target\release\opendive.exe` or `target\debug\opendive.exe`, alongside `opendive_hook.dll` and self-contained `.venv-ocr\Scripts\python.exe` created by `scripts\setup_ocr_venv.ps1`).
> **Proxy rule**: Always bypass local HTTP proxies when calling localhost/Tailscale OpenDive APIs (`curl --noproxy '*'`, PowerShell `-NoProxy`, or `NO_PROXY=127.0.0.1,localhost`).
> **Background rule**: Keep target windows **unminimized** (covered by other windows in the background is fine; minimized windows stop DWM/WGC rendering).

---

## Mode 1: Pure Vision & Input Script CLI (Zero-UI, One-Shot & Complex JSON Arrays)

Runs **without floating window, without input box, without Skydive**. Logs go to `stderr`; **`stdout` is strictly valid JSON** (`{"ok": true, "elapsed_ms": ..., "step_count": N, "last": ..., "steps": [...]}`). Exit code is `0` on success, `1` on error. All held keys and `opendive_hook.dll` bindings are automatically released/unloaded before exit.

### CLI Flags

```text
opendive.exe --cli <JSON|->             # Run single JSON object or JSON array ('-' reads stdin)
opendive.exe --script <JSON|->          # Alias for --cli
opendive.exe --script-file <PATH>       # Load JSON object or array from file (best on Windows/PowerShell)
opendive.exe --ocr <IMAGE_PATH>         # Direct one-shot GPU PaddleOCR (PP-OCRv6_medium default) on any image file
  [--ocr-model tiny|small|medium]       # PP-OCRv6 tiers (default: medium -> PP-OCRv6_medium_det/rec)
  [--gpu | --cpu]                       # Default: auto GPU (prefers CUDA PaddlePaddle automatically)
  [--lang ch|en|japan]                  # Default: ch
  [--contains <TEXT>]                   # Filter matched items
  [--roi x,y,w,h]                       # Optional image crop (coordinates auto-restored to full image)
  [--window-title <SUBSTR>]             # Optional pre-bind target window by title or exe_name (e.g. "sora_2nd.exe")
  [--hwnd <DEC|0xHEX>]                  # Optional pre-bind target by HWND
  [--mode auto|native_hook|wgc_msg|desktop]   # Default: auto
  [--coord-space frame|client|screen]   # Default: frame (1280x720)
  [--keep-going]                        # Do not abort remaining steps on failure
```

### Quick One-Shot Examples

```powershell
# 1. List visible windows (exe_name, title, hwnd, client_w/h)
.\opendive.exe --cli '{"op":"windows.list"}'

# 2. Background capture of a window to PNG (no focus steal)
.\opendive.exe --window-title "sora_2nd.exe" --cli '{"op":"vision.frame","save_path":"frame.png"}'

# 3. Sample pixel RGB/HEX/HSV & find color in ROI
.\opendive.exe --window-title "sora_2nd.exe" --cli '{"op":"vision.pixel","x":640,"y":360}'
.\opendive.exe --window-title "sora_2nd.exe" --cli '{"op":"vision.find_color","color":"#EE2A24","tolerance":25,"roi":{"x":900,"y":480,"w":360,"h":220}}'

# 4. GPU PaddleOCR on a window OR directly on any image file (default model: medium, auto-detects CUDA Paddle)
.\opendive.exe --window-title "sora_2nd.exe" --cli '{"op":"vision.ocr","contains":"商店","lang":"ch","use_gpu":true,"model":"medium"}'
.\opendive.exe --ocr "C:\path\to\screenshot.png" --gpu --ocr-model medium --lang ch
.\opendive.exe --cli '{"op":"vision.ocr","image_path":"C:\\path\\to\\screenshot.png","use_gpu":true,"model":"medium","roi":{"x":0,"y":0,"w":800,"h":600}}'

# 5. Shorthand direct input (top-level `type` routes to `input.exec`)
.\opendive.exe --window-title "sora_2nd.exe" --mode native_hook --cli '{"type":"hold","key":"f","ms":100}'
```

### Complex Multi-Step JSON Array Script (`--script-file` or `--script -`)

Pass a JSON array `[ step0, step1, ... ]` (or `{"steps": [...]}`). Supports:
- **Dynamic coordinate chaining**: `"$last.center.x"`, `"$last.center.y"`, or `"$steps.0.center.x"` (for `vision.ocr`, `$last.center.x` automatically resolves `$last.items.0.center.x`).
- **High-level vision+input ops**:
  - `wait_color` / `wait_ocr`: poll until match (or `expect: false` until gone) with `timeout_ms` & `interval_ms`.
  - `click_color` / `click_ocr`: find (or wait if `timeout_ms` is set) and immediately click the matched `center` (optional `offset_x`, `offset_y`, `button`, `count`).
- **Control modifiers on any step**: `"optional": true` (ignore failure & continue), `"repeat": N` with `"interval_ms": M`.
- **Shorthand input steps**: any object with `"type"` (`click`, `move`, `double_click`, `right_click`, `drag`, `scroll`, `press`, `hotkey`, `hold`, `release`, `text`, `sleep`) or `"commands": [...]` executes as `input.exec`.

Example (`script.json`):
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

Run it and exit cleanly:
```powershell
.\opendive.exe --script-file script.json
# Or pipe JSON via stdin:
Get-Content -Raw script.json | .\opendive.exe --script -
```

---

## Mode 2: Full Skydive AI Control & External Supervision

Use when Skydive should visually reason and drive the computer while you monitor, verify, steer, record, and intervene.

### Starting OpenDive

```powershell
# Normal desktop/background mode (floating pill + WebUI + HTTP/WS API)
.\opendive.exe --panel --no-mic

# Panel-only / remote CPA backend mode (no floating pill, listens on 0.0.0.0:<port>)
.\opendive.exe --cpa-server --panel-port 17891

# Edge frontend connected to a remote CPA backend over Tailscale
.\opendive.exe --panel --no-mic --panel-port 17892 --remote-cpa "http://100.x.y.z:17891" --remote-cpa-key "odk_..."
```

> While Skydive is running, the floating pill automatically collapses to **Stop + ×** so it never blocks the screen; move the mouse over the **Stop** button to expand it for live steering or inspection.

### Recommended External Supervisor Loop

1. **Check health & bind window** (default port `17891`, check `settings.json` if custom port like `17892`):
   - `GET /api/overview` (verify local or remote CPA ready)
   - `GET /api/windows` → `POST /api/target/bind` (`{"title":"...", "mode":"auto"}`) — binds in **standby unlocked** mode (`input_locked: false`) so human input is never blocked until Skydive goes `Live`.
2. **Subscribe via WebSocket** `ws://127.0.0.1:<port>/ws` → send `{"id":1,"op":"subscribe"}` to receive live `agent.message` and `live.status` events.
3. **Dispatch task**: `POST /api/agent/message` (`{"text":"...", "skills":[...], "record":true, "auto_continue":false}`).
4. **Supervise & correct**:
   - Inspect real frames/colors/OCR via `vision.frame` / `vision.pixel` / `vision.find_color` / `vision.ocr` (zero-copy `<1ms` from live stream when running).
   - Live-steer Skydive via `POST /api/agent/message` (injects via DataChannel `input.text.append`), or directly inject corrective actions via `POST /api/input/exec` (auto-locks during execution and unlocks right after).
5. **Stop & unlock**: `POST /api/agent/stop` (stops session, muxes MP4 recording, and **immediately unlocks** `native_hook` input via RAII so the human can take over).

### Coordinate Spaces & Background Modes

- **`coord_space`**:
  - `"frame"` (default): `1280 × 720` unified logical space (Vision/OCR outputs feed straight into `input.exec`).
  - `"client"` / `"real"`: 1:1 unscaled client-area pixels of the bound window (e.g. `2560 × 1440`).
  - `"screen"`: primary monitor native coordinates (forces foreground desktop capture/input).
- **Target `mode`**:
  - `"auto"` (default): prefers `native_hook` (64-bit `opendive_hook.dll`, 13 user32/WndProc hooks `0x1FFF` including `WM_INPUT` + `GetRawInputData` virtual keyboard for DirectInput/RawInput games), gracefully falls back to `wgc_msg`.
  - `"native_hook"`: pure user-mode x64 hook for non-anti-cheat apps/games; standby-unlocked when idle, auto-locked while operating, 5s heartbeat watchdog auto-unload.
  - `"wgc_msg"`: zero-injection WGC capture + fixed `PostMessageW`.
  - `"desktop"`: full-screen foreground `SendInput` + GDI capture.

For the complete HTTP endpoints, WebSocket `op` catalog, all `input.exec` command schemas, and CPA relay APIs, read [references/api.md](references/api.md).
