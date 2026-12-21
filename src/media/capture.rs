//! High-performance live screen/window capture + persistent ffmpeg Annex-B H.264 pipeline.

use crate::core::logx;
use crate::core::recorder::LiveRecorder;
use crate::media::wgc::WgcWindowCapturer;
use crate::net::rtc::RtcPeer;
use crate::platform::win32;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn find_ffmpeg() -> Result<String, String> {
    if let Ok(p) = std::env::var("FFMPEG_PATH") {
        if Path::new(&p).exists() {
            return Ok(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("ffmpeg.exe");
            if sibling.exists() {
                return Ok(sibling.to_string_lossy().to_string());
            }
        }
    }
    if Command::new("ffmpeg.exe")
        .arg("-version")
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        return Ok("ffmpeg.exe".to_string());
    }
    Err("ffmpeg.exe not found. Set FFMPEG_PATH, place ffmpeg.exe next to the binary, or add ffmpeg to PATH.".to_string())
}

pub struct ScreenGeometry {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: i32,
    pub height: i32,
}

/// Snapshot of a captured BGR24 desktop/window frame shared with vision APIs.
#[derive(Clone)]
pub struct CapturedFrame {
    pub bgr: Vec<u8>,
    pub width: i32,
    pub height: i32,
    pub stride: usize,
    pub screen_origin_x: i32,
    pub screen_origin_y: i32,
    pub screen_w: i32,
    pub screen_h: i32,
    pub captured_at_ms: u128,
    pub source: &'static str,
    pub target_hwnd: Option<usize>,
}

impl CapturedFrame {
    pub fn age_ms(&self) -> u128 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        now.saturating_sub(self.captured_at_ms)
    }
}

/// Capture a single clean desktop frame (no synthetic yellow crosshair) on demand.
/// Pass `width <= 0 || height <= 0` to capture at the primary monitor's native resolution.
pub fn capture_desktop_frame(width: i32, height: i32) -> Result<CapturedFrame, String> {
    let geo = primary_monitor_geometry();
    let dst_w = if width > 0 { width } else { geo.width };
    let dst_h = if height > 0 { height } else { geo.height };
    let mut cap = Capturer::new(
        geo.origin_x,
        geo.origin_y,
        geo.width,
        geo.height,
        dst_w,
        dst_h,
        None,
    )?;
    let bgr = cap.grab_bgr24_raw(false, None)?.to_vec();
    let captured_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    Ok(CapturedFrame {
        bgr,
        width: dst_w,
        height: dst_h,
        stride: cap.stride,
        screen_origin_x: geo.origin_x,
        screen_origin_y: geo.origin_y,
        screen_w: geo.width,
        screen_h: geo.height,
        captured_at_ms,
        source: "screenshot",
        target_hwnd: None,
    })
}

/// Capture a single clean frame from a specific Win32 window (no synthetic yellow crosshair).
/// Prefers Windows Graphics Capture (WGC) for occluded background windows and falls back to
/// `PrintWindow(PW_RENDERFULLCONTENT)` if WGC is unsupported or fails.
pub fn capture_window_frame(
    hwnd: win32::HWND,
    width: i32,
    height: i32,
) -> Result<CapturedFrame, String> {
    if hwnd.is_null() || unsafe { win32::IsWindow(hwnd) } == 0 {
        return Err("Target window is invalid or closed".to_string());
    }
    if unsafe { win32::IsIconic(hwnd) } != 0 {
        return Err("Target window is minimized; restore it before capturing".to_string());
    }
    let mut client_rect = win32::RECT::default();
    let (client_w, client_h) = if unsafe { win32::GetClientRect(hwnd, &mut client_rect) } != 0 {
        (
            (client_rect.right - client_rect.left).max(0),
            (client_rect.bottom - client_rect.top).max(0),
        )
    } else {
        (0, 0)
    };
    let mut win_rect = win32::RECT::default();
    let (win_w, win_h) = if unsafe { win32::GetWindowRect(hwnd, &mut win_rect) } != 0 {
        (
            (win_rect.right - win_rect.left).max(0),
            (win_rect.bottom - win_rect.top).max(0),
        )
    } else {
        (0, 0)
    };
    let base_w = if client_w > 0 { client_w } else { win_w };
    let base_h = if client_h > 0 { client_h } else { win_h };
    if base_w <= 0 || base_h <= 0 {
        return Err("Target window has zero-size capture area".to_string());
    }
    let dst_w = if width > 0 { width } else { base_w };
    let dst_h = if height > 0 { height } else { base_h };
    let hwnd_usize = hwnd as usize;

    match WgcWindowCapturer::new(hwnd, dst_w, dst_h).and_then(|mut wgc| {
        let stride = wgc.stride();
        let bgr = wgc.grab_bgr24()?.to_vec();
        Ok((bgr, stride))
    }) {
        Ok((bgr, stride)) => {
            let captured_at_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            return Ok(CapturedFrame {
                bgr,
                width: dst_w,
                height: dst_h,
                stride,
                screen_origin_x: 0,
                screen_origin_y: 0,
                screen_w: base_w,
                screen_h: base_h,
                captured_at_ms,
                source: "window_wgc",
                target_hwnd: Some(hwnd_usize),
            });
        }
        Err(e) => {
            logx::warn(
                "VIDEO",
                &format!(
                    "WGC single-frame capture failed for HWND {:p} ({}); falling back to PrintWindow",
                    hwnd, e
                ),
            );
        }
    }

    let pw_src_w = if win_w > 0 { win_w } else { base_w };
    let pw_src_h = if win_h > 0 { win_h } else { base_h };
    let mut cap = Capturer::new(0, 0, pw_src_w, pw_src_h, dst_w, dst_h, Some(hwnd))?;
    let bgr = cap.grab_bgr24_raw(false, None)?.to_vec();
    let captured_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    Ok(CapturedFrame {
        bgr,
        width: dst_w,
        height: dst_h,
        stride: cap.stride,
        screen_origin_x: 0,
        screen_origin_y: 0,
        screen_w: base_w,
        screen_h: base_h,
        captured_at_ms,
        source: "window_printwindow",
        target_hwnd: Some(hwnd_usize),
    })
}

pub fn primary_monitor_geometry() -> ScreenGeometry {
    unsafe {
        let w = win32::GetSystemMetrics(win32::SM_CXSCREEN).max(1);
        let h = win32::GetSystemMetrics(win32::SM_CYSCREEN).max(1);
        ScreenGeometry {
            origin_x: 0,
            origin_y: 0,
            width: w,
            height: h,
        }
    }
}

struct Capturer {
    src_origin_x: i32,
    src_origin_y: i32,
    src_w: i32,
    src_h: i32,
    dst_w: i32,
    dst_h: i32,
    target_hwnd: Option<win32::HWND>,
    hdc_target: win32::HDC,
    hdc_src_mem: win32::HDC,
    hbmp_src: win32::HBITMAP,
    old_src: win32::HGDIOBJ,
    hdc_dst_mem: win32::HDC,
    hbmp_dst: win32::HBITMAP,
    old_dst: win32::HGDIOBJ,
    bmi: win32::BITMAPINFO,
    stride: usize,
    buf: Vec<u8>,
}

impl Capturer {
    fn new(
        src_origin_x: i32,
        src_origin_y: i32,
        src_w: i32,
        src_h: i32,
        dst_w: i32,
        dst_h: i32,
        target_hwnd: Option<win32::HWND>,
    ) -> Result<Self, String> {
        unsafe {
            let hdc_target = win32::GetDC(target_hwnd.unwrap_or(std::ptr::null_mut()));
            if hdc_target.is_null() {
                return Err("GetDC failed".to_string());
            }
            let hdc_src_mem = win32::CreateCompatibleDC(hdc_target);
            let hbmp_src = win32::CreateCompatibleBitmap(hdc_target, src_w, src_h);
            let old_src = win32::SelectObject(hdc_src_mem, hbmp_src);

            let hdc_dst_mem = win32::CreateCompatibleDC(hdc_target);
            let hbmp_dst = win32::CreateCompatibleBitmap(hdc_target, dst_w, dst_h);
            let old_dst = win32::SelectObject(hdc_dst_mem, hbmp_dst);
            win32::SetStretchBltMode(hdc_dst_mem, win32::HALFTONE);

            let mut bmi = win32::BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<win32::BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = dst_w;
            bmi.bmiHeader.biHeight = -dst_h; // top-down BGR24
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 24;
            bmi.bmiHeader.biCompression = win32::BI_RGB;

            let stride = (dst_w as usize * 3).div_ceil(4) * 4;
            let buf = vec![0u8; stride * dst_h as usize];

            Ok(Self {
                src_origin_x,
                src_origin_y,
                src_w,
                src_h,
                dst_w,
                dst_h,
                target_hwnd,
                hdc_target,
                hdc_src_mem,
                hbmp_src,
                old_src,
                hdc_dst_mem,
                hbmp_dst,
                old_dst,
                bmi,
                stride,
                buf,
            })
        }
    }

    fn grab_bgr24_raw(
        &mut self,
        draw_cursor: bool,
        cursor_override: Option<(i32, i32)>,
    ) -> Result<&[u8], String> {
        unsafe {
            let need_scale = self.src_w != self.dst_w || self.src_h != self.dst_h;
            let (read_dc, read_bmp, old_bmp) = if let Some(hwnd) = self.target_hwnd {
                let target_dc = if need_scale {
                    self.hdc_src_mem
                } else {
                    self.hdc_dst_mem
                };
                let ok = win32::PrintWindow(hwnd, target_dc, win32::PW_RENDERFULLCONTENT);
                if ok == 0 {
                    win32::PrintWindow(hwnd, target_dc, 0);
                }
                if need_scale {
                    win32::StretchBlt(
                        self.hdc_dst_mem,
                        0,
                        0,
                        self.dst_w,
                        self.dst_h,
                        self.hdc_src_mem,
                        0,
                        0,
                        self.src_w,
                        self.src_h,
                        win32::SRCCOPY,
                    );
                }
                (self.hdc_dst_mem, self.hbmp_dst, self.old_dst)
            } else if need_scale {
                win32::StretchBlt(
                    self.hdc_dst_mem,
                    0,
                    0,
                    self.dst_w,
                    self.dst_h,
                    self.hdc_target,
                    self.src_origin_x,
                    self.src_origin_y,
                    self.src_w,
                    self.src_h,
                    win32::SRCCOPY | win32::CAPTUREBLT,
                );
                (self.hdc_dst_mem, self.hbmp_dst, self.old_dst)
            } else {
                win32::BitBlt(
                    self.hdc_dst_mem,
                    0,
                    0,
                    self.dst_w,
                    self.dst_h,
                    self.hdc_target,
                    self.src_origin_x,
                    self.src_origin_y,
                    win32::SRCCOPY | win32::CAPTUREBLT,
                );
                (self.hdc_dst_mem, self.hbmp_dst, self.old_dst)
            };

            // MSDN: bitmap must NOT be selected into a DC during GetDIBits!
            win32::SelectObject(read_dc, old_bmp);
            let rows = win32::GetDIBits(
                read_dc,
                read_bmp,
                0,
                self.dst_h as u32,
                self.buf.as_mut_ptr().cast(),
                &mut self.bmi,
                win32::DIB_RGB_COLORS,
            );
            win32::SelectObject(read_dc, read_bmp);
            if rows == 0 {
                return Err("Win32 GetDIBits returned 0".to_string());
            }

            if draw_cursor {
                self.draw_cursor_crosshair(cursor_override);
            }
            Ok(&self.buf)
        }
    }

    fn draw_cursor_crosshair(&mut self, cursor_override: Option<(i32, i32)>) {
        draw_cursor_crosshair_bgr24(
            &mut self.buf,
            self.dst_w,
            self.dst_h,
            self.stride,
            self.src_origin_x,
            self.src_origin_y,
            self.src_w,
            self.src_h,
            cursor_override,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_cursor_crosshair_bgr24(
    buf: &mut [u8],
    dst_w: i32,
    dst_h: i32,
    stride: usize,
    src_origin_x: i32,
    src_origin_y: i32,
    src_w: i32,
    src_h: i32,
    cursor_override: Option<(i32, i32)>,
) {
    unsafe {
        // Draw crisp yellow cursor crosshair so model sees exact pointer feedback
        let (cx, cy) = if let Some((ox, oy)) = cursor_override {
            (ox, oy)
        } else {
            let mut pt = win32::POINT::default();
            if win32::GetCursorPos(&mut pt) != 0 {
                let fx = (((pt.x - src_origin_x) as f64 / src_w.max(1) as f64) * dst_w as f64)
                    .round() as i32;
                let fy = (((pt.y - src_origin_y) as f64 / src_h.max(1) as f64) * dst_h as f64)
                    .round() as i32;
                (fx, fy)
            } else {
                (-1, -1)
            }
        };
        if cx >= 0 && cx < dst_w && cy >= 0 && cy < dst_h {
            for dy in -6..=6 {
                let yy = cy + dy;
                if yy < 0 || yy >= dst_h {
                    continue;
                }
                for dx in -6..=6 {
                    let xx = cx + dx;
                    if xx < 0 || xx >= dst_w {
                        continue;
                    }
                    if dx.abs() <= 1 || dy.abs() <= 1 {
                        let off = yy as usize * stride + xx as usize * 3;
                        if off + 2 < buf.len() {
                            buf[off] = 0; // B
                            buf[off + 1] = 255; // G
                            buf[off + 2] = 255; // R
                        }
                    }
                }
            }
        }
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        unsafe {
            win32::SelectObject(self.hdc_src_mem, self.old_src);
            win32::DeleteObject(self.hbmp_src);
            win32::DeleteDC(self.hdc_src_mem);

            win32::SelectObject(self.hdc_dst_mem, self.old_dst);
            win32::DeleteObject(self.hbmp_dst);
            win32::DeleteDC(self.hdc_dst_mem);

            win32::ReleaseDC(
                self.target_hwnd.unwrap_or(std::ptr::null_mut()),
                self.hdc_target,
            );
        }
    }
}

pub fn split_sps_pps_and_slice(au: &[u8]) -> (Vec<u8>, Vec<u8>, bool) {
    let mut pos_list = Vec::new();
    let mut i = 0;
    let n = au.len();
    while i + 3 < n {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 0 && au[i + 3] == 1 {
            pos_list.push((i, 4usize));
            i += 4;
        } else if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            pos_list.push((i, 3usize));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut hdr = Vec::new();
    let mut body = Vec::new();
    let mut is_idr = false;
    for (k, &(pos, scl)) in pos_list.iter().enumerate() {
        let end = pos_list.get(k + 1).map(|p| p.0).unwrap_or(n);
        if pos + scl >= end {
            continue;
        }
        let ntype = au[pos + scl] & 0x1F;
        match ntype {
            7 | 8 => hdr.extend_from_slice(&au[pos..end]),
            5 => {
                is_idr = true;
                body.extend_from_slice(&au[pos..end]);
            }
            1 => body.extend_from_slice(&au[pos..end]),
            _ => {}
        }
    }
    if !is_idr {
        hdr.clear();
    }
    (hdr, body, is_idr)
}

pub struct CapturePipeline {
    stop_flag: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    t_cap: Option<JoinHandle<()>>,
    t_read: Option<JoinHandle<()>>,
    pub frames_pushed: Arc<AtomicU64>,
    pub keyframes_pushed: Arc<AtomicU64>,
    pub pli_requests: Arc<AtomicU64>,
    last_frame: Arc<Mutex<Option<Vec<u8>>>>,
    width: i32,
    height: i32,
}

impl CapturePipeline {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        rtc: Arc<RtcPeer>,
        width: i32,
        height: i32,
        fps: u32,
        src_origin_x: i32,
        src_origin_y: i32,
        src_w: i32,
        src_h: i32,
        target_hwnd: Option<win32::HWND>,
        cursor_xy: Option<(Arc<AtomicI32>, Arc<AtomicI32>)>,
        force_keyframe: Arc<AtomicBool>,
        recorder: LiveRecorder,
        shared_latest_frame: Option<Arc<Mutex<Option<Arc<CapturedFrame>>>>>,
    ) -> Result<Self, String> {
        let ffmpeg = find_ffmpeg()?;
        logx::info(
            "VIDEO",
            &format!(
                "Starting {}x{}@{}fps H.264 stream (src {}x{}, mode={}, ffmpeg={})",
                width,
                height,
                fps,
                src_w,
                src_h,
                if target_hwnd.is_some() {
                    "Window(WGC/PrintWindow)"
                } else {
                    "Desktop"
                },
                ffmpeg
            ),
        );
        rtc.configure_video(width, height);

        let g_str = fps.to_string();
        let size_str = format!("{}x{}", width, height);
        let mut child = Command::new(&ffmpeg)
            .args([
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "bgr24",
                "-s",
                &size_str,
                "-r",
                &g_str,
                "-i",
                "pipe:0",
                "-c:v",
                "libx264",
                "-profile:v",
                "baseline",
                "-level",
                "3.1",
                "-pix_fmt",
                "yuv420p",
                "-g",
                &g_str,
                "-keyint_min",
                &g_str,
                "-bf",
                "0",
                "-tune",
                "zerolatency",
                "-preset",
                "ultrafast",
                "-x264-params",
                "aud=1:slices=1:repeat-headers=1:annexb=1",
                "-f",
                "h264",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Failed spawning ffmpeg: {}", e))?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed opening ffmpeg stdin".to_string())?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed opening ffmpeg stdout".to_string())?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let frames_pushed = Arc::new(AtomicU64::new(0));
        let keyframes_pushed = Arc::new(AtomicU64::new(0));
        let pli_requests = Arc::new(AtomicU64::new(0));
        let last_frame = Arc::new(Mutex::new(None));

        let hwnd_addr = target_hwnd.map(|h| h as usize);
        let stop_cap = stop_flag.clone();
        let last_cap = last_frame.clone();
        let t_cap = thread::spawn(move || {
            enum ActiveCapturer {
                Wgc(WgcWindowCapturer),
                Gdi(Capturer),
            }

            let hwnd_opt = hwnd_addr.map(|a| a as win32::HWND);
            let make_gdi_fallback = || {
                let (gdi_w, gdi_h) = if let Some(hwnd) = hwnd_opt {
                    let mut wr = win32::RECT::default();
                    if unsafe { win32::GetWindowRect(hwnd, &mut wr) } != 0 {
                        let ww = (wr.right - wr.left).max(1);
                        let wh = (wr.bottom - wr.top).max(1);
                        (ww, wh)
                    } else {
                        (src_w, src_h)
                    }
                } else {
                    (src_w, src_h)
                };
                Capturer::new(
                    src_origin_x,
                    src_origin_y,
                    gdi_w,
                    gdi_h,
                    width,
                    height,
                    hwnd_opt,
                )
            };

            let mut active = if let Some(hwnd) = hwnd_opt {
                match WgcWindowCapturer::new(hwnd, width, height) {
                    Ok(wgc) => {
                        logx::info(
                            "VIDEO",
                            &format!("Using WGC background capture for HWND {:p}", hwnd),
                        );
                        ActiveCapturer::Wgc(wgc)
                    }
                    Err(e) => {
                        logx::warn(
                            "VIDEO",
                            &format!(
                                "WGC capture unavailable for HWND {:p} ({}); falling back to PrintWindow",
                                hwnd, e
                            ),
                        );
                        match make_gdi_fallback() {
                            Ok(c) => ActiveCapturer::Gdi(c),
                            Err(ge) => {
                                logx::error("VIDEO", &format!("Capturer init error: {}", ge));
                                return;
                            }
                        }
                    }
                }
            } else {
                match make_gdi_fallback() {
                    Ok(c) => ActiveCapturer::Gdi(c),
                    Err(e) => {
                        logx::error("VIDEO", &format!("Capturer init error: {}", e));
                        return;
                    }
                }
            };

            let period = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
            let mut first = true;
            let mut wgc_consecutive_errs: u32 = 0;
            let mut stream_buf: Vec<u8> = Vec::new();
            while !stop_cap.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                let cxy = cursor_xy
                    .as_ref()
                    .map(|(ax, ay)| (ax.load(Ordering::Relaxed), ay.load(Ordering::Relaxed)));
                let grab_res: Result<(usize, Vec<u8>), String> = match &mut active {
                    ActiveCapturer::Wgc(wgc) => {
                        let stride = wgc.stride();
                        wgc.grab_bgr24().map(|b| (stride, b.to_vec()))
                    }
                    ActiveCapturer::Gdi(gdi) => {
                        let stride = gdi.stride;
                        gdi.grab_bgr24_raw(false, cxy).map(|b| (stride, b.to_vec()))
                    }
                };
                match grab_res {
                    Ok((stride, clean_bgr)) => {
                        wgc_consecutive_errs = 0;
                        // Publish clean BGR24 frame (without synthetic yellow crosshair) to vision APIs
                        if let Some(ref slot) = shared_latest_frame {
                            let snap = Arc::new(CapturedFrame {
                                bgr: clean_bgr.clone(),
                                width,
                                height,
                                stride,
                                screen_origin_x: src_origin_x,
                                screen_origin_y: src_origin_y,
                                screen_w: src_w,
                                screen_h: src_h,
                                captured_at_ms: std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_millis(),
                                source: "live_stream",
                                target_hwnd: hwnd_addr,
                            });
                            if let Ok(mut g) = slot.lock() {
                                *g = Some(snap);
                            }
                        }
                        // Now overlay yellow crosshair on a separate buffer for Skydive video stream
                        stream_buf.clear();
                        stream_buf.extend_from_slice(&clean_bgr);
                        draw_cursor_crosshair_bgr24(
                            &mut stream_buf,
                            width,
                            height,
                            stride,
                            src_origin_x,
                            src_origin_y,
                            src_w,
                            src_h,
                            cxy,
                        );
                        if first {
                            first = false;
                            let sample_sum: u64 =
                                stream_buf.iter().step_by(997).map(|&b| b as u64).sum();
                            let sample_cnt = (stream_buf.len() / 997).max(1) as u64;
                            logx::info(
                                "VIDEO",
                                &format!(
                                    "First live frame captured ({} B, mean={:.1})",
                                    stream_buf.len(),
                                    sample_sum as f64 / sample_cnt as f64
                                ),
                            );
                        }
                        if let Ok(mut g) = last_cap.lock() {
                            *g = Some(stream_buf.clone());
                        }
                        if stdin.write_all(&stream_buf).is_err() {
                            break;
                        }
                        let _ = stdin.flush();
                    }
                    Err(e) => {
                        logx::warn("VIDEO", &format!("Capture frame failed: {}", e));
                        if matches!(active, ActiveCapturer::Wgc(_)) {
                            wgc_consecutive_errs += 1;
                            if first || wgc_consecutive_errs >= 3 {
                                logx::warn(
                                    "VIDEO",
                                    "WGC capture failed repeatedly; falling back to PrintWindow",
                                );
                                if let Ok(gdi) = make_gdi_fallback() {
                                    active = ActiveCapturer::Gdi(gdi);
                                    wgc_consecutive_errs = 0;
                                    continue;
                                }
                            }
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                let elapsed = t0.elapsed();
                if elapsed < period {
                    thread::sleep(period - elapsed);
                }
            }
        });

        let stop_rd = stop_flag.clone();
        let fp = frames_pushed.clone();
        let kp = keyframes_pushed.clone();
        let pr = pli_requests.clone();
        let t_read = thread::spawn(move || {
            const AUD: [u8; 5] = [0, 0, 0, 1, 9];
            let mut buf = Vec::with_capacity(65536);
            let mut chunk = [0u8; 16384];
            let mut last_idr: Option<(Vec<u8>, Vec<u8>)> = None;

            while !stop_rd.load(Ordering::Relaxed) {
                let n = match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&chunk[..n]);
                while let Some(p1) = find_bytes(&buf, &AUD) {
                    let search_from = p1 + AUD.len();
                    if let Some(rel_p2) = find_bytes(&buf[search_from..], &AUD) {
                        let p2 = search_from + rel_p2;
                        let au_start = (p1 + AUD.len() + 1).min(p2);
                        let (hdr, body, is_idr) = split_sps_pps_and_slice(&buf[au_start..p2]);
                        buf.drain(..p2);
                        if body.is_empty() {
                            continue;
                        }
                        if is_idr && !hdr.is_empty() {
                            last_idr = Some((hdr.clone(), body.clone()));
                        }
                        let need_pli = rtc.take_keyframe_request();
                        let need_inspect = force_keyframe.swap(false, Ordering::SeqCst);
                        if need_pli || need_inspect {
                            if need_pli {
                                pr.fetch_add(1, Ordering::Relaxed);
                            }
                            if !is_idr {
                                if let Some((ref lhdr, ref lbody)) = last_idr {
                                    rtc.push_video(lhdr, lbody, width, height, true);
                                    if let Some(rec) = recorder.current() {
                                        rec.record_video_au(lhdr, lbody, width, height, true, true);
                                    }
                                    kp.fetch_add(1, Ordering::Relaxed);
                                    fp.fetch_add(1, Ordering::Relaxed);
                                    continue;
                                }
                            }
                        }
                        rtc.push_video(&hdr, &body, width, height, is_idr);
                        if let Some(rec) = recorder.current() {
                            // If a fresh recording started mid-stream on a P-frame, seed it with the
                            // latest SPS/PPS+IDR first so the local H.264/MP4 is decodable from frame 1.
                            if rec.current_video_frame_idx() == 0 && !is_idr {
                                if let Some((ref lhdr, ref lbody)) = last_idr {
                                    rec.record_video_au(lhdr, lbody, width, height, true, true);
                                }
                            }
                            rec.record_video_au(&hdr, &body, width, height, is_idr, false);
                        }
                        fp.fetch_add(1, Ordering::Relaxed);
                        if is_idr {
                            kp.fetch_add(1, Ordering::Relaxed);
                        }
                    } else {
                        break;
                    }
                }
            }
        });

        Ok(Self {
            stop_flag,
            child: Arc::new(Mutex::new(Some(child))),
            t_cap: Some(t_cap),
            t_read: Some(t_read),
            frames_pushed,
            keyframes_pushed,
            pli_requests,
            last_frame,
            width,
            height,
        })
    }

    pub fn save_last_frame_png(&self, path: &str) -> Result<(), String> {
        let data = self
            .last_frame
            .lock()
            .map_err(|_| "lock poisoned".to_string())?
            .clone()
            .ok_or_else(|| "no captured frame yet".to_string())?;
        save_bgr24_png_uncompressed(path, &data, self.width as usize, self.height as usize)
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.child.lock() {
            if let Some(mut c) = g.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
        if let Some(t) = self.t_cap.take() {
            let _ = t.join();
        }
        if let Some(t) = self.t_read.take() {
            let _ = t.join();
        }
    }
}

impl Drop for CapturePipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Save an RGBA/BGRA top-down image buffer (premultiplied or straight alpha) composited over a solid RGB background.
pub fn save_bgra_composited_png(
    path: &str,
    bgra_u32: &[u32],
    w: usize,
    h: usize,
    bg_rgb: (u8, u8, u8),
) -> Result<(), String> {
    let stride = (w * 3).div_ceil(4) * 4;
    let mut bgr = vec![0u8; stride * h];
    for y in 0..h {
        for x in 0..w {
            let px = bgra_u32[y * w + x];
            let a = ((px >> 24) & 0xFF) as f32 / 255.0;
            let r = ((px >> 16) & 0xFF) as f32;
            let g = ((px >> 8) & 0xFF) as f32;
            let b = (px & 0xFF) as f32;
            // Input is premultiplied ARGB (0xAARRGGBB)
            let inv = 1.0 - a;
            let out_r = (r + bg_rgb.0 as f32 * inv).clamp(0.0, 255.0) as u8;
            let out_g = (g + bg_rgb.1 as f32 * inv).clamp(0.0, 255.0) as u8;
            let out_b = (b + bg_rgb.2 as f32 * inv).clamp(0.0, 255.0) as u8;
            let off = y * stride + x * 3;
            bgr[off] = out_b;
            bgr[off + 1] = out_g;
            bgr[off + 2] = out_r;
        }
    }
    save_bgr24_png_uncompressed(path, &bgr, w, h)
}

/// Zero-dependency PNG encoder (uncompressed zlib stored blocks, instant & exact).
pub fn encode_bgr24_png_bytes(bgr: &[u8], w: usize, h: usize, stride: usize) -> Vec<u8> {
    let mut raw = Vec::with_capacity(h * (1 + w * 3));
    for y in 0..h {
        raw.push(0); // filter type 0
        let row = &bgr[y * stride..y * stride + w * 3];
        for px in row.chunks_exact(3) {
            raw.push(px[2]); // R
            raw.push(px[1]); // G
            raw.push(px[0]); // B
        }
    }

    // Wrap raw in zlib stream using stored deflate blocks (max 65535 bytes each)
    let mut zlib = Vec::with_capacity(raw.len() + raw.len() / 1000 + 64);
    zlib.push(0x78); // CMF
    zlib.push(0x01); // FLG (check bits OK)
    let mut pos = 0;
    while pos < raw.len() {
        let end = (pos + 65535).min(raw.len());
        let is_final = if end == raw.len() { 1u8 } else { 0u8 };
        let len = (end - pos) as u16;
        zlib.push(is_final);
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw[pos..end]);
        pos = end;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(w as u32).to_be_bytes());
    ihdr.extend_from_slice(&(h as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    png
}

/// Zero-dependency PNG writer (uncompressed zlib stored blocks, instant & exact).
fn save_bgr24_png_uncompressed(path: &str, bgr: &[u8], w: usize, h: usize) -> Result<(), String> {
    let stride = (w * 3).div_ceil(4) * 4;
    let png = encode_bgr24_png_bytes(bgr, w, h, stride);
    std::fs::write(path, png).map_err(|e| format!("Failed writing PNG {}: {}", path, e))
}

fn write_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut crc = 0xFFFF_FFFFu32;
    for &b in tag.iter().chain(data.iter()) {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_idr_and_pframe() {
        let au = [
            0, 0, 0, 1, 0x67, 1, 2, 3, // SPS
            0, 0, 0, 1, 0x68, 4, 5, // PPS
            0, 0, 0, 1, 0x65, 9, 9, 9, // IDR
        ];
        let (hdr, body, is_idr) = split_sps_pps_and_slice(&au);
        assert!(is_idr);
        assert_eq!(hdr.len(), 15);
        assert_eq!(body.len(), 8);

        let p = [0, 0, 0, 1, 0x41, 7, 8, 9];
        let (hdr2, body2, is_idr2) = split_sps_pps_and_slice(&p);
        assert!(!is_idr2);
        assert!(hdr2.is_empty());
        assert_eq!(body2.len(), 8);
    }
}
