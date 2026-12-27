//! Vision (live-frame / desktop screenshot, pixel color, color search, persistent PaddleOCR)
//! and direct Win32 input control services exposed over HTTP and low-latency WebSocket.

use crate::core::logx;
use crate::core::target::TargetManager;
use crate::input::CommandExecutor;
use crate::media::capture::{self, CapturedFrame};
use crate::platform::win32;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const OCR_WORKER_PY: &str = include_str!("ocr_worker.py");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const LIVE_FRAME_MAX_AGE_MS: u128 = 1500;
pub const DEFAULT_FRAME_W: i32 = 1280;
pub const DEFAULT_FRAME_H: i32 = 720;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct Roi {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

/// Standard Base64 encoder (RFC 4648) with zero extra crate dependencies.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let hex = s.trim().trim_start_matches('#').trim_start_matches("0x");
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some((r, g, b))
}

pub fn rgb_to_hsv(r: u8, g: u8, b: u8) -> (u16, u8, u8) {
    let rf = r as f64 / 255.0;
    let gf = g as f64 / 255.0;
    let bf = b as f64 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;
    let h = if delta <= f64::EPSILON {
        0.0
    } else if (max - rf).abs() <= f64::EPSILON {
        60.0 * (((gf - bf) / delta).rem_euclid(6.0))
    } else if (max - gf).abs() <= f64::EPSILON {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };
    let s = if max <= f64::EPSILON {
        0.0
    } else {
        delta / max
    };
    (
        (h.round() as i32).rem_euclid(360) as u16,
        (s * 100.0).round().clamp(0.0, 100.0) as u8,
        (max * 100.0).round().clamp(0.0, 100.0) as u8,
    )
}

/// Acquire the current frame:
/// - If a live stream/recording is active for the matching target (bound window or desktop) and
///   cached frame is fresh (<= 1500ms) and caller didn't request `fresh=true` or native screen
///   resolution, return the zero-copy live stream frame.
/// - Otherwise, if `bound_hwnd` is `Some(hwnd)` and `coord_space != "screen"`, capture directly
///   from that bound window (WGC with PrintWindow fallback).
/// - Otherwise take an instant desktop screenshot via Win32 GDI.
pub fn acquire_frame(
    latest_frame: &Arc<Mutex<Option<Arc<CapturedFrame>>>>,
    bound_hwnd: Option<usize>,
    fresh: bool,
    coord_space: &str,
    req_w: Option<i32>,
    req_h: Option<i32>,
) -> Result<Arc<CapturedFrame>, String> {
    let want_screen = coord_space.eq_ignore_ascii_case("screen");
    let custom_size = req_w.is_some() || req_h.is_some();
    let effective_hwnd = if want_screen { None } else { bound_hwnd };

    if !fresh && !want_screen && !custom_size {
        if let Ok(g) = latest_frame.lock() {
            if let Some(ref f) = *g {
                if f.age_ms() <= LIVE_FRAME_MAX_AGE_MS && f.target_hwnd == effective_hwnd {
                    return Ok(f.clone());
                }
            }
        }
    }

    let frame = if let Some(hwnd) = effective_hwnd {
        let w = req_w.unwrap_or(DEFAULT_FRAME_W).clamp(16, 4096);
        let h = req_h.unwrap_or(DEFAULT_FRAME_H).clamp(16, 4096);
        Arc::new(capture::capture_window_frame(hwnd as win32::HWND, w, h)?)
    } else {
        let (w, h) = if want_screen {
            (req_w.unwrap_or(0), req_h.unwrap_or(0))
        } else {
            (
                req_w.unwrap_or(DEFAULT_FRAME_W).clamp(16, 4096),
                req_h.unwrap_or(DEFAULT_FRAME_H).clamp(16, 4096),
            )
        };
        Arc::new(capture::capture_desktop_frame(w, h)?)
    };

    if !want_screen && !custom_size {
        if let Ok(mut g) = latest_frame.lock() {
            *g = Some(frame.clone());
        }
    }
    Ok(frame)
}

/// Crop a BGR24 frame to `roi`, returning tightly packed BGR24 bytes (stride = w*3) and clamped rect.
pub fn crop_bgr24(frame: &CapturedFrame, roi: Option<Roi>) -> Result<(Vec<u8>, Roi, usize), String> {
    let rect = match roi {
        Some(r) => {
            let x = r.x.clamp(0, frame.width.saturating_sub(1));
            let y = r.y.clamp(0, frame.height.saturating_sub(1));
            let w = r.w.max(1).min(frame.width - x);
            let h = r.h.max(1).min(frame.height - y);
            Roi { x, y, w, h }
        }
        None => Roi {
            x: 0,
            y: 0,
            w: frame.width,
            h: frame.height,
        },
    };
    if rect.w <= 0 || rect.h <= 0 {
        return Err("Empty ROI".to_string());
    }
    let out_stride = (rect.w as usize) * 3;
    let mut out = Vec::with_capacity(out_stride * (rect.h as usize));
    for row in 0..rect.h {
        let src_y = (rect.y + row) as usize;
        let src_x = (rect.x as usize) * 3;
        let start = src_y * frame.stride + src_x;
        let end = start + out_stride;
        if end > frame.bgr.len() {
            return Err("Frame buffer out of bounds during ROI crop".to_string());
        }
        out.extend_from_slice(&frame.bgr[start..end]);
    }
    Ok((out, rect, out_stride))
}

pub fn frame_pixel_rgb(frame: &CapturedFrame, x: i32, y: i32) -> (u8, u8, u8) {
    let cx = x.clamp(0, frame.width.saturating_sub(1)) as usize;
    let cy = y.clamp(0, frame.height.saturating_sub(1)) as usize;
    let off = cy * frame.stride + cx * 3;
    if off + 2 >= frame.bgr.len() {
        return (0, 0, 0);
    }
    let b = frame.bgr[off];
    let g = frame.bgr[off + 1];
    let r = frame.bgr[off + 2];
    (r, g, b)
}

pub fn sample_pixels(frame: &CapturedFrame, points: &[Point]) -> Vec<Value> {
    points
        .iter()
        .map(|pt| {
            let cx = pt.x.clamp(0, frame.width.saturating_sub(1));
            let cy = pt.y.clamp(0, frame.height.saturating_sub(1));
            let (r, g, b) = frame_pixel_rgb(frame, cx, cy);
            let (h, s, v) = rgb_to_hsv(r, g, b);
            let sx = frame.screen_origin_x
                + ((cx as f64 / frame.width.max(1) as f64) * frame.screen_w as f64).round() as i32;
            let sy = frame.screen_origin_y
                + ((cy as f64 / frame.height.max(1) as f64) * frame.screen_h as f64).round() as i32;
            json!({
                "x": cx,
                "y": cy,
                "screen_x": sx,
                "screen_y": sy,
                "r": r,
                "g": g,
                "b": b,
                "hex": format!("#{:02X}{:02X}{:02X}", r, g, b),
                "hsv": [h, s, v],
            })
        })
        .collect()
}

pub fn find_color_in_frame(
    frame: &CapturedFrame,
    target: (u8, u8, u8),
    tolerance: u8,
    roi: Option<Roi>,
    step: i32,
    limit: usize,
) -> Value {
    let rect = match roi {
        Some(r) => {
            let x = r.x.clamp(0, frame.width.saturating_sub(1));
            let y = r.y.clamp(0, frame.height.saturating_sub(1));
            let w = r.w.max(1).min(frame.width - x);
            let h = r.h.max(1).min(frame.height - y);
            Roi { x, y, w, h }
        }
        None => Roi {
            x: 0,
            y: 0,
            w: frame.width,
            h: frame.height,
        },
    };
    let step = step.clamp(1, 32);
    let tol = tolerance as i32;
    let (tr, tg, tb) = (target.0 as i32, target.1 as i32, target.2 as i32);

    let mut total_sampled: u64 = 0;
    let mut count: u64 = 0;
    let mut sum_x: i64 = 0;
    let mut sum_y: i64 = 0;
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    let mut samples: Vec<Value> = Vec::with_capacity(limit.min(64));

    let y_end = rect.y + rect.h;
    let x_end = rect.x + rect.w;
    let mut y = rect.y;
    while y < y_end {
        let row_base = (y as usize) * frame.stride;
        let mut x = rect.x;
        while x < x_end {
            total_sampled += 1;
            let off = row_base + (x as usize) * 3;
            let b = frame.bgr[off] as i32;
            let g = frame.bgr[off + 1] as i32;
            let r = frame.bgr[off + 2] as i32;
            if (r - tr).abs() <= tol && (g - tg).abs() <= tol && (b - tb).abs() <= tol {
                count += 1;
                sum_x += x as i64;
                sum_y += y as i64;
                if x < min_x {
                    min_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if x > max_x {
                    max_x = x;
                }
                if y > max_y {
                    max_y = y;
                }
                if samples.len() < limit {
                    samples.push(json!({
                        "x": x,
                        "y": y,
                        "r": r,
                        "g": g,
                        "b": b,
                    }));
                }
            }
            x += step;
        }
        y += step;
    }

    let ratio = if total_sampled > 0 {
        (count as f64 / total_sampled as f64 * 10000.0).round() / 10000.0
    } else {
        0.0
    };
    let (center, bbox) = if count > 0 {
        (
            Some(json!({
                "x": (sum_x / count as i64) as i32,
                "y": (sum_y / count as i64) as i32,
            })),
            Some(json!({
                "x": min_x,
                "y": min_y,
                "w": (max_x - min_x + 1),
                "h": (max_y - min_y + 1),
            })),
        )
    } else {
        (None, None)
    };

    json!({
        "matched": count > 0,
        "count": count,
        "total_sampled": total_sampled,
        "ratio": ratio,
        "target": format!("#{:02X}{:02X}{:02X}", target.0, target.1, target.2),
        "tolerance": tolerance,
        "roi": rect,
        "center": center,
        "bbox": bbox,
        "points": samples,
    })
}

/// Persistent lazy-loaded PaddleOCR subprocess manager.
struct OcrProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Drop for OcrProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct OcrWorkerPool {
    script_path: PathBuf,
    proc: Mutex<Option<OcrProcess>>,
}

impl OcrWorkerPool {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            script_path: data_dir.join("ocr_worker.py"),
            proc: Mutex::new(None),
        }
    }

    fn site_packages_for_python(py_exe: &Path) -> Option<PathBuf> {
        let parent = py_exe.parent()?;
        let env_root = if parent
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.eq_ignore_ascii_case("Scripts"))
            .unwrap_or(false)
        {
            parent.parent()?
        } else {
            parent
        };
        let sp = env_root.join("Lib").join("site-packages");
        if sp.is_dir() {
            Some(sp)
        } else {
            None
        }
    }

    fn parse_paddleocr_version_in_site_packages(sp: &Path) -> (u32, u32) {
        if let Ok(rd) = std::fs::read_dir(sp) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if let Some(rest) = name.strip_prefix("paddleocr-") {
                    if let Some(ver) = rest.strip_suffix(".dist-info") {
                        let mut parts = ver.split('.');
                        let maj = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
                        let min = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
                        return (maj, min);
                    }
                }
            }
        }
        (0, 0)
    }

    fn inspect_python_ocr_cap(py_exe: &Path) -> u8 {
        // Priority score for automatic Python interpreter discovery:
        // 4 = CUDA GPU + PaddleOCR >= 3.7 (PP-OCRv6 support)
        // 3 = CUDA GPU + PaddleOCR (older v2/v3)
        // 2 = CPU + PaddleOCR >= 3.7 (PP-OCRv6 support)
        // 1 = CPU + PaddleOCR / RapidOCR
        // 0 = No OCR installed
        let Some(sp) = Self::site_packages_for_python(py_exe) else {
            return 0;
        };
        let has_paddleocr = sp.join("paddleocr").is_dir();
        let has_rapidocr = sp.join("rapidocr_onnxruntime").is_dir();
        if !has_paddleocr && !has_rapidocr {
            return 0;
        }
        let ver = if has_paddleocr {
            Self::parse_paddleocr_version_in_site_packages(&sp)
        } else {
            (0, 0)
        };
        let has_v6 = ver >= (3, 7);
        let has_gpu_paddle = if has_paddleocr {
            let ver_file = sp.join("paddle").join("version").join("__init__.py");
            std::fs::read_to_string(&ver_file)
                .map(|txt| {
                    txt.lines().any(|line| {
                        let t = line.trim();
                        t.starts_with("cuda_version")
                            && !t.contains("'False'")
                            && !t.contains("\"False\"")
                            && !t.contains("= False")
                    })
                })
                .unwrap_or(false)
        } else {
            false
        };
        match (has_gpu_paddle, has_v6) {
            (true, true) => 4,
            (true, false) => 3,
            (false, true) => 2,
            (false, false) => 1,
        }
    }

    fn find_project_local_venv_python() -> Option<String> {
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                roots.push(dir.to_path_buf());
                if let Some(p1) = dir.parent() {
                    roots.push(p1.to_path_buf());
                    if let Some(p2) = p1.parent() {
                        roots.push(p2.to_path_buf());
                        if let Some(p3) = p2.parent() {
                            roots.push(p3.to_path_buf());
                        }
                    }
                }
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            roots.push(cwd);
        }
        for root in roots {
            for rel in [r".venv-ocr\Scripts\python.exe", r".venv\Scripts\python.exe"] {
                let candidate = root.join(rel);
                if candidate.is_file() && Self::inspect_python_ocr_cap(&candidate) > 0 {
                    return Some(candidate.to_string_lossy().to_string());
                }
            }
        }
        None
    }

    fn collect_conda_pythons() -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut bases = vec![PathBuf::from(r"C:\ProgramData\Anaconda3\envs")];
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let p = PathBuf::from(profile);
            bases.push(p.join(".conda").join("envs"));
            bases.push(p.join("miniconda3").join("envs"));
            bases.push(p.join("anaconda3").join("envs"));
        }
        for base in bases {
            if let Ok(rd) = std::fs::read_dir(&base) {
                for entry in rd.flatten() {
                    let py = entry.path().join("python.exe");
                    if py.is_file() {
                        out.push(py);
                    }
                }
            }
        }
        out
    }

    fn find_python() -> Result<String, String> {
        // 1. Explicit override via OPENDIVE_PYTHON
        if let Ok(p) = std::env::var("OPENDIVE_PYTHON") {
            let t = p.trim();
            if !t.is_empty() {
                return Ok(t.to_string());
            }
        }

        // 2. Always prefer self-contained project-local `.venv-ocr` (or `.venv`) first!
        if let Some(local_venv) = Self::find_project_local_venv_python() {
            return Ok(local_venv);
        }

        // 3. Fallback: scan system/conda environments (GPU+v6 > GPU > CPU+v6 > CPU)
        let mut best: Option<(u8, String)> = None;
        let mut known_paths = vec![PathBuf::from(r"C:\ProgramData\Anaconda3\python.exe")];
        known_paths.extend(Self::collect_conda_pythons());
        for py_path in known_paths {
            if !py_path.is_file() {
                continue;
            }
            let score = Self::inspect_python_ocr_cap(&py_path);
            if score > best.as_ref().map(|(s, _)| *s).unwrap_or(0) {
                best = Some((score, py_path.to_string_lossy().to_string()));
            }
        }
        if let Some((_, best_py)) = best {
            return Ok(best_py);
        }

        // 2. Fallback: probe PATH python executables.
        for py in ["python", "python3"] {
            let ok = Command::new(py)
                .args([
                    "-c",
                    "import importlib.util as u; assert u.find_spec('paddleocr') or u.find_spec('rapidocr_onnxruntime')",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                return Ok(py.to_string());
            }
        }
        Err(
            "No Python interpreter with `paddleocr` or `rapidocr_onnxruntime` found. Set OPENDIVE_PYTHON."
                .to_string(),
        )
    }

    fn spawn_worker(&self) -> Result<OcrProcess, String> {
        if let Some(parent) = self.script_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&self.script_path, OCR_WORKER_PY)
            .map_err(|e| format!("Failed writing ocr_worker.py: {}", e))?;

        let py = Self::find_python()?;
        logx::info(
            "OCR",
            &format!(
                "Starting persistent PaddleOCR worker ({} {})",
                py,
                self.script_path.display()
            ),
        );
        let mut child = Command::new(&py)
            .arg("-u")
            .arg(&self.script_path)
            .env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Failed spawning PaddleOCR worker: {}", e))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed opening OCR worker stdin".to_string())?;
        let stdout_raw = child
            .stdout
            .take()
            .ok_or_else(|| "Failed opening OCR worker stdout".to_string())?;
        let mut stdout = BufReader::new(stdout_raw);

        let mut ready_line = String::new();
        stdout
            .read_line(&mut ready_line)
            .map_err(|e| format!("OCR worker failed to start: {}", e))?;
        if !ready_line.contains("\"ready\"") {
            let _ = child.kill();
            return Err(format!(
                "Unexpected OCR worker handshake: {}",
                ready_line.trim()
            ));
        }
        logx::info("OCR", &format!("PaddleOCR worker ready: {}", ready_line.trim()));
        Ok(OcrProcess {
            child,
            stdin,
            stdout,
            next_id: 1,
        })
    }

    fn send_worker_request(&self, mut req: Value) -> Result<Value, String> {
        let mut guard = self
            .proc
            .lock()
            .map_err(|_| "OCR worker lock poisoned".to_string())?;

        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.spawn_worker()?);
            }
            let proc = guard.as_mut().unwrap();
            let req_id = proc.next_id;
            proc.next_id += 1;

            if let Some(obj) = req.as_object_mut() {
                obj.insert("id".to_string(), json!(req_id));
                obj.insert("op".to_string(), json!("ocr"));
            }
            let line = serde_json::to_string(&req).unwrap_or_default() + "\n";
            if proc.stdin.write_all(line.as_bytes()).is_err() || proc.stdin.flush().is_err() {
                *guard = None;
                if attempt == 0 {
                    continue;
                }
                return Err("Failed writing request to OCR worker".to_string());
            }

            let mut resp_line = String::new();
            match proc.stdout.read_line(&mut resp_line) {
                Ok(0) => {
                    *guard = None;
                    if attempt == 0 {
                        continue;
                    }
                    return Err("OCR worker closed stdout unexpectedly".to_string());
                }
                Err(e) => {
                    *guard = None;
                    if attempt == 0 {
                        continue;
                    }
                    return Err(format!("Failed reading OCR worker stdout: {}", e));
                }
                Ok(_) => {
                    let v: Value = serde_json::from_str(&resp_line)
                        .map_err(|e| format!("Invalid OCR JSON response: {}", e))?;
                    if v.get("ok").and_then(Value::as_bool) != Some(true) {
                        let err = v
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("Unknown OCR error");
                        return Err(err.to_string());
                    }
                    return Ok(v);
                }
            }
        }
        Err("OCR worker failed after retry".to_string())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_ocr(
        &self,
        bgr: &[u8],
        width: i32,
        height: i32,
        stride: usize,
        offset_x: i32,
        offset_y: i32,
        lang: &str,
        min_score: f64,
        contains: Option<&str>,
        engine: Option<&str>,
        use_gpu: Option<bool>,
        model: Option<&str>,
    ) -> Result<Value, String> {
        let req = json!({
            "bgr_base64": base64_encode(bgr),
            "width": width,
            "height": height,
            "stride": stride,
            "offset_x": offset_x,
            "offset_y": offset_y,
            "lang": lang,
            "min_score": min_score,
            "contains": contains.unwrap_or(""),
            "engine": engine.unwrap_or("auto"),
            "use_gpu": use_gpu,
            "model": model.unwrap_or("medium"),
        });
        self.send_worker_request(req)
    }

    /// Run PaddleOCR directly on an external image file (`image_path`) or base64-encoded image
    /// (`image_base64`, PNG/JPG/BMP/WebP), without capturing the screen or binding a window.
    #[allow(clippy::too_many_arguments)]
    pub fn run_ocr_image(
        &self,
        image_path: Option<&str>,
        image_base64: Option<&str>,
        roi: Option<Roi>,
        lang: &str,
        min_score: f64,
        contains: Option<&str>,
        engine: Option<&str>,
        use_gpu: Option<bool>,
        model: Option<&str>,
    ) -> Result<Value, String> {
        let mut req = json!({
            "lang": lang,
            "min_score": min_score,
            "contains": contains.unwrap_or(""),
            "engine": engine.unwrap_or("auto"),
            "use_gpu": use_gpu,
            "model": model.unwrap_or("medium"),
        });
        if let Some(obj) = req.as_object_mut() {
            if let Some(p) = image_path {
                obj.insert("image_path".to_string(), json!(p));
            }
            if let Some(b) = image_base64 {
                obj.insert("image_base64".to_string(), json!(b));
            }
            if let Some(r) = roi {
                obj.insert("roi".to_string(), json!(r));
            }
        }
        self.send_worker_request(req)
    }
}

/// Persistent direct Win32 input executor exposed to HTTP & WebSocket APIs.
pub struct DirectInputController {
    executor: Mutex<CommandExecutor>,
    target: Arc<TargetManager>,
}

impl DirectInputController {
    pub fn new(target: Arc<TargetManager>) -> Self {
        let geo = capture::primary_monitor_geometry();
        let exec = CommandExecutor::new(
            DEFAULT_FRAME_W,
            DEFAULT_FRAME_H,
            geo.origin_x,
            geo.origin_y,
            geo.width,
            geo.height,
            None,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        Self {
            executor: Mutex::new(exec),
            target,
        }
    }

    pub fn exec_commands(
        &self,
        conversation_id: &str,
        commands: &[Value],
        coord_space: &str,
        release_on_end: bool,
    ) -> Result<Value, String> {
        let t0 = Instant::now();
        let mut exec = self
            .executor
            .lock()
            .map_err(|_| "DirectInput lock poisoned".to_string())?;
        let want_screen = coord_space.eq_ignore_ascii_case("screen");
        let want_client = coord_space.eq_ignore_ascii_case("client")
            || coord_space.eq_ignore_ascii_case("real");
        let bound = if want_screen {
            None
        } else {
            self.target.current_for(conversation_id)
        };

        let _direct_lock = if bound.is_some() {
            self.target.acquire_direct_lock(conversation_id)
        } else {
            None
        };

        if let Some(ref b) = bound {
            exec.set_target_hwnd(Some(b.hwnd as win32::HWND));
            exec.set_bg_hook(self.target.current_hook_for(conversation_id));
            exec.screen_origin_x = 0;
            exec.screen_origin_y = 0;
            exec.screen_w = b.client_w.max(1);
            exec.screen_h = b.client_h.max(1);
            if want_client {
                exec.frame_w = exec.screen_w;
                exec.frame_h = exec.screen_h;
            } else {
                exec.frame_w = DEFAULT_FRAME_W;
                exec.frame_h = DEFAULT_FRAME_H;
            }
        } else {
            exec.set_bg_hook(None);
            exec.set_target_hwnd(None);
            let geo = capture::primary_monitor_geometry();
            exec.screen_origin_x = geo.origin_x;
            exec.screen_origin_y = geo.origin_y;
            exec.screen_w = geo.width.max(1);
            exec.screen_h = geo.height.max(1);
            if want_screen || want_client {
                exec.frame_w = exec.screen_w;
                exec.frame_h = exec.screen_h;
            } else {
                exec.frame_w = DEFAULT_FRAME_W;
                exec.frame_h = DEFAULT_FRAME_H;
            }
        }

        if exec.held_button_names().is_empty() {
            exec.sync_cursor_from_os();
        }

        let mut results = Vec::with_capacity(commands.len());
        for cmd in commands {
            let outcome = exec.execute(cmd);
            results.push(json!({
                "status": outcome.status,
                "summary": outcome.summary,
                "code": outcome.code,
                "output": outcome.output,
                "ui_note": outcome.ui_note,
                "finish": outcome.finish,
                "cursor": [exec.cur_x, exec.cur_y],
            }));
            if outcome.status == "failed" || outcome.status == "interrupted" {
                exec.release_all();
                break;
            }
        }
        if release_on_end {
            exec.release_all();
        }
        exec.set_bg_hook(None);
        let (sx, sy) = exec.frame_to_screen(exec.cur_x, exec.cur_y);
        let elapsed_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        Ok(json!({
            "results": results,
            "coord_space": if want_screen { "screen" } else { "frame" },
            "target": bound,
            "frame_size": [exec.frame_w, exec.frame_h],
            "screen_size": [exec.screen_w, exec.screen_h],
            "cursor": [exec.cur_x, exec.cur_y],
            "screen_cursor": [sx, sy],
            "held_buttons": exec.held_button_names(),
            "held_keys_vks": exec.held_keys_vks(),
            "elapsed_ms": elapsed_ms,
        }))
    }

    pub fn release_all(&self, conversation_id: &str) -> Result<Value, String> {
        let mut exec = self
            .executor
            .lock()
            .map_err(|_| "DirectInput lock poisoned".to_string())?;
        exec.set_bg_hook(self.target.current_hook_for(conversation_id));
        exec.release_all();
        exec.set_bg_hook(None);
        Ok(json!({
            "released": true,
            "held_buttons": exec.held_button_names(),
            "held_keys_vks": exec.held_keys_vks(),
        }))
    }

    pub fn state(&self, conversation_id: &str) -> Result<Value, String> {
        let mut exec = self
            .executor
            .lock()
            .map_err(|_| "DirectInput lock poisoned".to_string())?;
        let bound = self.target.current_for(conversation_id);
        if let Some(ref b) = bound {
            exec.set_target_hwnd(Some(b.hwnd as win32::HWND));
            exec.screen_origin_x = 0;
            exec.screen_origin_y = 0;
            exec.screen_w = b.client_w.max(1);
            exec.screen_h = b.client_h.max(1);
        } else {
            exec.set_target_hwnd(None);
            let geo = capture::primary_monitor_geometry();
            exec.screen_origin_x = geo.origin_x;
            exec.screen_origin_y = geo.origin_y;
            exec.screen_w = geo.width.max(1);
            exec.screen_h = geo.height.max(1);
        }
        exec.frame_w = DEFAULT_FRAME_W;
        exec.frame_h = DEFAULT_FRAME_H;
        exec.sync_cursor_from_os();
        let (sx, sy) = exec.frame_to_screen(exec.cur_x, exec.cur_y);
        Ok(json!({
            "target": bound,
            "frame_size": [exec.frame_w, exec.frame_h],
            "screen_size": [exec.screen_w, exec.screen_h],
            "screen_origin": [exec.screen_origin_x, exec.screen_origin_y],
            "cursor": [exec.cur_x, exec.cur_y],
            "screen_cursor": [sx, sy],
            "held_buttons": exec.held_button_names(),
            "held_keys_vks": exec.held_keys_vks(),
            "supported_types": [
                "move", "click", "double_click", "right_click", "middle_click",
                "drag", "scroll", "press", "key", "hotkey", "keys",
                "hold", "release", "text", "type", "sleep", "wait",
                "inspect", "confirm", "confirm.cancel", "canvas.list", "ink", "stop"
            ],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base64_and_hex_color_and_hsv() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(parse_hex_color("#ff8000"), Some((255, 128, 0)));
        assert_eq!(parse_hex_color("00ff00"), Some((0, 255, 0)));
        assert_eq!(parse_hex_color("bad"), None);
        assert_eq!(rgb_to_hsv(255, 0, 0), (0, 100, 100));
        assert_eq!(rgb_to_hsv(0, 255, 0), (120, 100, 100));
        assert_eq!(rgb_to_hsv(0, 0, 255), (240, 100, 100));
    }

    #[test]
    fn test_pixel_sample_and_find_color() {
        // 4x2 BGR24 frame: pixel (2,1) is red (R=250, G=10, B=20), rest black
        let w = 4i32;
        let h = 2i32;
        let stride = (w as usize * 3).div_ceil(4) * 4;
        let mut bgr = vec![0u8; stride * h as usize];
        let off = 1 * stride + 2 * 3;
        bgr[off] = 20; // B
        bgr[off + 1] = 10; // G
        bgr[off + 2] = 250; // R

        let frame = CapturedFrame {
            bgr,
            width: w,
            height: h,
            stride,
            screen_origin_x: 0,
            screen_origin_y: 0,
            screen_w: 1920,
            screen_h: 1080,
            captured_at_ms: 0,
            source: "screenshot",
            target_hwnd: None,
        };
        let pts = sample_pixels(&frame, &[Point { x: 2, y: 1 }]);
        assert_eq!(pts[0]["r"], 250);
        assert_eq!(pts[0]["g"], 10);
        assert_eq!(pts[0]["b"], 20);
        assert_eq!(pts[0]["hex"], "#FA0A14");

        let found = find_color_in_frame(&frame, (255, 0, 0), 25, None, 1, 10);
        assert_eq!(found["matched"], true);
        assert_eq!(found["count"], 1);
        assert_eq!(found["center"]["x"], 2);
        assert_eq!(found["center"]["y"], 1);
    }
}
