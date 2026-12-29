//! OpenDive (`opendive`): High-performance Rust Windows alternative client for OpenAI Skydive.
//!
//! Architecture:
//! - `core/`     : CPA/Codex multi-account pool, OAuth refresh, live quota check, logging, proxy detection, session orchestrator
//! - `net/`      : `rustls` HTTP/2 signaling with fast IPv4/proxy failover + safe `SkydiveRTC.dll` WebRTC wrapper
//! - `media/`    : Desktop/PrintWindow H.264 video capture pipeline + 48 kHz mono PCM16 FIFO microphone streamer
//! - `input/`    : Streaming `computer.commands` accumulator + Win32 `SendInput`/`PostMessageW` executor
//! - `platform/` : Minimal zero-bloat Win32 FFI bindings
//! - `ui/`       : Always-on-top SDF anti-aliased floating pill UI with native Win32 `EDIT` IME
//! - `web/`      : Zero-dependency embedded local Web Management Panel (`127.0.0.1`, CPA-compatible JSON import)

mod core;
mod input;
mod media;
mod net;
mod platform;
mod ui;
mod web;

use core::accounts::SharedAppState;
use core::cli_script::{self, CliScriptOptions};
use core::logx;
use core::session::{self, SessionConfig, UiEvent};
use platform::win32;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Default)]
struct CliArgs {
    headless: bool,
    panel: bool,
    panel_only: bool,
    cpa_server: bool,
    panel_bind: Option<String>,
    panel_port: Option<u16>,
    cpa_api_key: Option<String>,
    remote_cpa: Option<String>,
    remote_cpa_key: Option<String>,
    cli_script: Option<String>,
    cli_script_file: Option<String>,
    cli_ocr_image: Option<String>,
    cli_ocr_model: Option<String>,
    cli_ocr_lang: Option<String>,
    cli_ocr_contains: Option<String>,
    cli_ocr_roi: Option<String>,
    cli_use_gpu: Option<bool>,
    cli_hwnd: Option<String>,
    cli_mode: Option<String>,
    cli_coord_space: Option<String>,
    cli_keep_going: bool,
    prompt: String,
    model: Option<String>,
    reasoning: Option<String>,
    fps: Option<u32>,
    window_title: Option<String>,
    proof_file: Option<String>,
    save_frame: Option<String>,
    timeout_secs: Option<u64>,
    no_mic: bool,
    debug_mode: bool,
    debug_dir: Option<String>,
    log_path: Option<String>,
    smoke_ui_ms: Option<u64>,
    ui_screenshot: Option<String>,
    preview_error: Option<String>,
    help: bool,
}

fn parse_args() -> CliArgs {
    let mut a = CliArgs::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => a.help = true,
            "--headless" => a.headless = true,
            "--panel" => a.panel = true,
            "--panel-only" => a.panel_only = true,
            "--cpa-server" | "--backend-only" => {
                a.cpa_server = true;
                a.panel_only = true;
            }
            "--panel-bind" => {
                if let Some(v) = args.get(i + 1) {
                    a.panel_bind = Some(v.clone());
                    i += 1;
                }
            }
            "--cpa-api-key" => {
                if let Some(v) = args.get(i + 1) {
                    a.cpa_api_key = Some(v.clone());
                    i += 1;
                }
            }
            "--remote-cpa" => {
                if let Some(v) = args.get(i + 1) {
                    a.remote_cpa = Some(v.clone());
                    i += 1;
                }
            }
            "--remote-cpa-key" => {
                if let Some(v) = args.get(i + 1) {
                    a.remote_cpa_key = Some(v.clone());
                    i += 1;
                }
            }
            "--cli" | "--script" => {
                if let Some(v) = args.get(i + 1) {
                    a.cli_script = Some(v.clone());
                    i += 1;
                }
            }
            "--script-file" => {
                if let Some(v) = args.get(i + 1) {
                    a.cli_script_file = Some(v.clone());
                    i += 1;
                }
            }
            "--ocr" => {
                if let Some(v) = args.get(i + 1) {
                    a.cli_ocr_image = Some(v.clone());
                    i += 1;
                }
            }
            "--ocr-model" => {
                if let Some(v) = args.get(i + 1) {
                    a.cli_ocr_model = Some(v.clone());
                    i += 1;
                }
            }
            "--lang" => {
                if let Some(v) = args.get(i + 1) {
                    a.cli_ocr_lang = Some(v.clone());
                    i += 1;
                }
            }
            "--contains" => {
                if let Some(v) = args.get(i + 1) {
                    a.cli_ocr_contains = Some(v.clone());
                    i += 1;
                }
            }
            "--roi" => {
                if let Some(v) = args.get(i + 1) {
                    a.cli_ocr_roi = Some(v.clone());
                    i += 1;
                }
            }
            "--gpu" => a.cli_use_gpu = Some(true),
            "--cpu" => a.cli_use_gpu = Some(false),
            "--hwnd" => {
                if let Some(v) = args.get(i + 1) {
                    a.cli_hwnd = Some(v.clone());
                    i += 1;
                }
            }
            "--mode" => {
                if let Some(v) = args.get(i + 1) {
                    a.cli_mode = Some(v.clone());
                    i += 1;
                }
            }
            "--coord-space" => {
                if let Some(v) = args.get(i + 1) {
                    a.cli_coord_space = Some(v.clone());
                    i += 1;
                }
            }
            "--keep-going" => a.cli_keep_going = true,
            "--no-mic" => a.no_mic = true,
            "--debug" => a.debug_mode = true,
            "--debug-dir" => {
                if let Some(v) = args.get(i + 1) {
                    a.debug_mode = true;
                    a.debug_dir = Some(v.clone());
                    i += 1;
                }
            }
            "--panel-port" => {
                if let Some(v) = args.get(i + 1) {
                    a.panel_port = v.parse::<u16>().ok();
                    i += 1;
                }
            }
            "--prompt" => {
                if let Some(v) = args.get(i + 1) {
                    a.prompt = v.clone();
                    i += 1;
                }
            }
            "--model" => {
                if let Some(v) = args.get(i + 1) {
                    a.model = Some(v.clone());
                    i += 1;
                }
            }
            "--reasoning" => {
                if let Some(v) = args.get(i + 1) {
                    a.reasoning = Some(v.clone());
                    i += 1;
                }
            }
            "--fps" => {
                if let Some(v) = args.get(i + 1) {
                    a.fps = v.parse::<u32>().ok();
                    i += 1;
                }
            }
            "--window-title" => {
                if let Some(v) = args.get(i + 1) {
                    a.window_title = Some(v.clone());
                    i += 1;
                }
            }
            "--proof-file" => {
                if let Some(v) = args.get(i + 1) {
                    a.proof_file = Some(v.clone());
                    i += 1;
                }
            }
            "--save-frame" => {
                if let Some(v) = args.get(i + 1) {
                    a.save_frame = Some(v.clone());
                    i += 1;
                }
            }
            "--timeout" => {
                if let Some(v) = args.get(i + 1) {
                    a.timeout_secs = v.parse::<u64>().ok();
                    i += 1;
                }
            }
            "--log" => {
                if let Some(v) = args.get(i + 1) {
                    a.log_path = Some(v.clone());
                    i += 1;
                }
            }
            "--smoke-ui" => {
                if let Some(v) = args.get(i + 1) {
                    a.smoke_ui_ms = v.parse::<u64>().ok();
                    i += 1;
                }
            }
            "--ui-screenshot" => {
                if let Some(v) = args.get(i + 1) {
                    a.ui_screenshot = Some(v.clone());
                    i += 1;
                }
            }
            "--preview-error" => {
                if let Some(v) = args.get(i + 1) {
                    a.preview_error = Some(v.clone());
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    a
}

fn print_help() {
    println!(
        "OpenDive — Fast Rust alternative client for OpenAI Skydive (CPA / Codex pool)\n\
         \n\
         USAGE:\n\
           opendive.exe [OPTIONS]\n\
         \n\
         OPTIONS:\n\
           --panel                    Open local Web Management Panel in browser on launch\n\
           --panel-only               Run only the Web Management Panel / CPA backend (no floating pill)\n\
           --cpa-server               Run headless CPA pool backend (implies --panel-only, binds 0.0.0.0)\n\
           --panel-bind <ADDR>        Bind address for CPA/panel HTTP server (default: 0.0.0.0)\n\
           --panel-port <PORT>        Preferred port for CPA/panel HTTP server (default: 17891)\n\
           --cpa-api-key <KEY>        Override backend API key required by remote edge clients\n\
           --remote-cpa <URL>         Connect edge frontend to remote CPA backend (e.g. https://3090.xxx.ts.net)\n\
           --remote-cpa-key <KEY>     API key for the remote CPA backend\n\
           --cli <JSON|->             Pure vision/input CLI script mode (no UI, no Skydive, exits after run; '-' reads stdin)\n\
           --script <JSON|->          Alias for --cli (accepts a single JSON object or a JSON array of steps)\n\
           --script-file <PATH>       Read CLI script JSON object/array from file and exit after execution\n\
           --ocr <IMAGE_PATH>         One-shot GPU PaddleOCR (PP-OCRv6_medium default) on an image file and exit\n\
           --ocr-model <TIER>         PP-OCRv6 model tier: tiny | small | medium (default: medium)\n\
           --gpu / --cpu              Force GPU or CPU for PaddleOCR (default: auto GPU)\n\
           --lang <LANG>              OCR language for --ocr (default: ch)\n\
           --contains <TEXT>          Filter OCR items by substring for --ocr\n\
           --roi <x,y,w,h>            Optional crop ROI for --ocr\n\
           --hwnd <HWND>              Pre-bind target HWND (decimal or 0x...) for CLI script mode\n\
           --mode <MODE>              Target bind mode for CLI script: auto | native_hook | wgc_msg | desktop\n\
           --coord-space <SPACE>      Default coord_space for CLI script: frame | client | screen (default: frame)\n\
           --keep-going               Continue running remaining steps in CLI script even if one step fails\n\
           --headless                 Run without floating UI and print JSON summary\n\
           --prompt <TEXT>            Initial prompt/task instruction\n\
           --model <MODEL>            Override model name (default from panel settings: sd-fast)\n\
           --reasoning <LEVEL>        low | medium | high\n\
           --fps <N>                  Video stream frame rate (1..30)\n\
           --window-title <TITLE>     Target a specific Win32 window (PrintWindow mode)\n\
           --proof-file <PATH>        Stop after JSON file contains verified=true\n\
           --save-frame <PATH.png>    Save final captured frame PNG\n\
           --timeout <SECS>           Max session duration in headless / panel-only mode\n\
           --no-mic                   Disable microphone audio streaming\n\
           --debug                    Enable full-lifecycle debug recording (H.264 + WAV + JSONL)\n\
           --debug-dir <DIR>          Custom output directory for debug recordings (implies --debug)\n\
           --log <PATH>               Custom log file path\n\
           --smoke-ui <MS>            Open floating pill UI and auto-close after MS\n\
           --ui-screenshot <PATH.png> Save rendered UI pill screenshot\n\
           --preview-error <TEXT>     Show error status pill preview in UI mode\n\
           -h, --help                 Show this help message"
    );
}

fn main() {
    let args = parse_args();
    if args.help {
        print_help();
        return;
    }

    logx::init(args.log_path.as_deref());

    let is_cli_script = args.cli_script.is_some()
        || args.cli_script_file.is_some()
        || args.cli_ocr_image.is_some();
    if is_cli_script {
        // Keep stdout 100% pure JSON for external agents & automation scripts.
        logx::set_log_to_stderr(true);
    }

    // OpenDive injects synthetic input into the desktop. Windows UIPI drops those messages
    // when the target window belongs to a higher-integrity process (an elevated browser or
    // game), so the edge automation process must run as administrator.
    // Pure CPA backend / panel-only / CLI script modes skip UAC relaunch so pipes stay intact.
    if !args.panel_only && !args.cpa_server && !is_cli_script && !win32::is_elevated() {
        if win32::relaunch_elevated() {
            logx::info(
                "ADMIN",
                "Not elevated; relaunched with administrator privileges",
            );
            return;
        }
        logx::warn(
            "ADMIN",
            "Not running as administrator: input into elevated windows will be blocked by UIPI",
        );
    }

    let shared = Arc::new(SharedAppState::load_or_init());
    if !is_cli_script && !args.cpa_server {
        let targets_path = shared.store.lock().unwrap().data_dir().join("session_targets.json");
        shared.target.enable_persistence(targets_path);
        let restored = shared.target.restore_persisted_targets();
        if restored > 0 {
            logx::info(
                "TARGET",
                &format!("Auto-restored {} persisted background window target(s) on startup", restored),
            );
        }
    }

    if is_cli_script {
        win32::enable_dpi_awareness();
        let script_json = if let Some(ref img_path) = args.cli_ocr_image {
            let mut obj = serde_json::json!({
                "op": "vision.ocr",
                "image_path": img_path,
                "model": args.cli_ocr_model.as_deref().unwrap_or("medium"),
                "lang": args.cli_ocr_lang.as_deref().unwrap_or("ch"),
            });
            if let Some(m) = obj.as_object_mut() {
                if let Some(g) = args.cli_use_gpu {
                    m.insert("use_gpu".to_string(), serde_json::json!(g));
                }
                if let Some(ref c) = args.cli_ocr_contains {
                    m.insert("contains".to_string(), serde_json::json!(c));
                }
                if let Some(ref r) = args.cli_ocr_roi {
                    let nums: Vec<i32> = r.split(',').filter_map(|p| p.trim().parse().ok()).collect();
                    if nums.len() == 4 {
                        m.insert(
                            "roi".to_string(),
                            serde_json::json!({ "x": nums[0], "y": nums[1], "w": nums[2], "h": nums[3] }),
                        );
                    }
                }
            }
            Some(obj.to_string())
        } else {
            args.cli_script
        };
        let code = cli_script::run_cli_script(
            CliScriptOptions {
                script_json,
                script_file: args.cli_script_file,
                window_title: args.window_title,
                hwnd: args.cli_hwnd,
                bind_mode: args.cli_mode.unwrap_or_else(|| "auto".to_string()),
                default_coord_space: args
                    .cli_coord_space
                    .unwrap_or_else(|| "frame".to_string()),
                keep_going: args.cli_keep_going,
            },
            shared,
        );
        std::process::exit(code);
    }
    if args.panel_bind.is_some()
        || args.cpa_api_key.is_some()
        || args.remote_cpa.is_some()
        || args.remote_cpa_key.is_some()
    {
        if let Ok(mut store) = shared.store.lock() {
            store.apply_runtime_overrides(
                args.panel_bind.clone(),
                args.cpa_api_key.clone(),
                args.remote_cpa.clone(),
                args.remote_cpa_key.clone(),
            );
        }
    }

    if args.panel_only {
        let code = run_panel_only(args, shared);
        std::process::exit(code);
    }

    if args.headless {
        let code = run_headless(args, shared);
        std::process::exit(code);
    }

    let exit_code = ui::run_floating_ui(
        ui::UiOptions {
            model: args.model,
            reasoning: args.reasoning,
            fps: args.fps.map(|f| f.clamp(1, 30)),
            force_no_mic: args.no_mic,
            initial_prompt: args.prompt,
            window_title: args.window_title,
            smoke_ui_ms: args.smoke_ui_ms,
            ui_screenshot: args.ui_screenshot,
            preview_error: args.preview_error,
            open_panel_on_start: args.panel,
            panel_bind: args.panel_bind,
            panel_port: args.panel_port,
            debug_mode: args.debug_mode,
            debug_dir: args.debug_dir,
        },
        shared,
    );
    std::process::exit(exit_code);
}

fn run_panel_only(args: CliArgs, shared: Arc<SharedAppState>) -> i32 {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Failed starting Tokio runtime: {}", e);
            return 1;
        }
    };
    let (bind_addr, port, key_preview) = {
        let store = shared.store.lock().unwrap();
        let st = store.settings();
        let b = args
            .panel_bind
            .clone()
            .unwrap_or_else(|| st.panel_bind.clone());
        let p = args.panel_port.unwrap_or(st.panel_port);
        let kp = core::accounts::mask_token(&st.cpa_api_key);
        (b, p, kp)
    };
    rt.block_on(async move {
        match web::start_panel_server(shared, &bind_addr, port).await {
            Ok(url) => {
                println!("PANEL_URL={}", url);
                println!("CPA_BIND={}:{}", bind_addr, port);
                println!("CPA_API_KEY_PREVIEW={}", key_preview);
                if args.panel && !args.cpa_server {
                    web::open_in_browser(&url);
                }
                if let Some(secs) = args.timeout_secs {
                    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
                } else {
                    std::future::pending::<()>().await;
                }
                0
            }
            Err(e) => {
                eprintln!("{}", e);
                1
            }
        }
    })
}

fn run_headless(args: CliArgs, shared: Arc<SharedAppState>) -> i32 {
    win32::enable_dpi_awareness();
    let settings = shared.store.lock().unwrap().settings();
    let cfg = SessionConfig {
        conversation_id: shared.current_conversation_id(),
        prompt: args.prompt,
        model: args.model.unwrap_or(settings.model),
        reasoning: args.reasoning.unwrap_or(settings.reasoning),
        fps: args.fps.unwrap_or(settings.fps).clamp(1, 30),
        width: 1280,
        height: 720,
        window_title: args.window_title,
        proof_file: args.proof_file,
        save_frame: args.save_frame,
        timeout_secs: args.timeout_secs.or(Some(60)),
        enable_mic: !args.no_mic && settings.enable_mic,
        proxy_override: settings.proxy_override,
        debug_mode: args.debug_mode || settings.debug_mode,
        debug_dir: args.debug_dir.or(settings.debug_dir),
        record_override: None,
        auto_continue_override: None,
        idle_continue_secs: settings.idle_continue_secs,
        idle_stop_secs: settings.idle_stop_secs,
        prior_history: Vec::new(),
        precomputed_summary: None,
        reconnect_attempt: 0,
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Failed starting Tokio runtime: {}", e);
            return 1;
        }
    };

    let stop_flag = Arc::new(AtomicBool::new(false));
    let mic_enabled = Arc::new(AtomicBool::new(cfg.enable_mic));
    let mic_level = Arc::new(AtomicU32::new(0.0f32.to_bits()));
    let (_steer_tx, steer_rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();

    let logger = std::thread::spawn(move || {
        while let Some(ev) = ui_rx.blocking_recv() {
            match ev {
                UiEvent::Connecting(s) => logx::info("STATE", &format!("Connecting: {}", s)),
                UiEvent::Live { session_id, status } => {
                    logx::info("STATE", &format!("Live id={} ({})", session_id, status))
                }
                UiEvent::ActionUpdate(a) => logx::info("ACTION", &a),
                UiEvent::AutoContinue { count, text, reason } => {
                    logx::info("ACTION", &format!("Auto-continue #{}: {} ({})", count, text, reason))
                }
                UiEvent::AiMessage(m) => logx::info("AI", &m),
                UiEvent::Stats {
                    rtt_ms,
                    frames_sent,
                    bytes_sent,
                } => logx::info(
                    "STATS",
                    &format!(
                        "frames_sent={} bytes={} rtt={:.1}ms",
                        frames_sent, bytes_sent, rtt_ms
                    ),
                ),
                UiEvent::Finished(s) => logx::info("STATE", &format!("Finished: {}", s)),
                UiEvent::AutoReset { reason, .. } => logx::info("STATE", &format!("AutoReset: {}", reason)),
                UiEvent::Error(e) => logx::error("STATE", &format!("Error: {}", e)),
            }
        }
    });

    let summary = rt.block_on(session::run_session(
        cfg,
        shared,
        stop_flag,
        mic_enabled,
        mic_level,
        steer_rx,
        ui_tx,
    ));
    let _ = logger.join();

    let json_summary = serde_json::json!({
        "session_id": summary.session_id,
        "elapsed_s": (summary.elapsed_s * 100.0).round() / 100.0,
        "frames_pushed": summary.frames_pushed,
        "keyframes_pushed": summary.keyframes_pushed,
        "pli_requests": summary.pli_requests,
        "rtc_frames_sent": summary.rtc_stats.frames_sent,
        "rtc_bytes_sent": summary.rtc_stats.bytes_sent,
        "rtc_rtt_ms": (summary.rtc_stats.rtt_ms * 10.0).round() / 10.0,
        "commands_executed": summary.commands_executed,
        "finished": summary.finished,
        "error": summary.error,
        "debug_record_dir": summary.debug_record_dir,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&json_summary).unwrap_or_default()
    );

    if summary.error.is_some() {
        1
    } else {
        0
    }
}
