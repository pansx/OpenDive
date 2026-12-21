//! Windows Graphics Capture (WGC) background window capturer.
//! Captures live frames of occluded (non-minimized) Win32 windows via DWM/D3D11
//! without DLL injection, converting BGRA32 staging textures to top-down BGR24.

use crate::platform::win32;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_millis(750);
const FIRST_FRAME_POLL_SLEEP: Duration = Duration::from_millis(5);

struct StagingTexture {
    tex: ID3D11Texture2D,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

pub struct WgcWindowCapturer {
    hwnd: win32::HWND,
    dst_w: i32,
    dst_h: i32,
    stride: usize,
    buf: Vec<u8>,
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    staging: Option<StagingTexture>,
    has_frame: bool,
}

impl WgcWindowCapturer {
    pub fn new(hwnd: win32::HWND, dst_w: i32, dst_h: i32) -> Result<Self, String> {
        if hwnd.is_null() {
            return Err("WGC: target HWND is null".to_string());
        }
        if unsafe { win32::IsWindow(hwnd) } == 0 {
            return Err(format!("WGC: HWND {:p} is not a valid window", hwnd));
        }
        if unsafe { win32::IsIconic(hwnd) } != 0 {
            return Err(format!(
                "WGC: HWND {:p} is minimized and cannot be captured",
                hwnd
            ));
        }
        let dst_w = dst_w.max(1);
        let dst_h = dst_h.max(1);

        // Best-effort MTA initialization; if thread is already initialized in STA/MTA that's fine
        // because we use CreateFreeThreaded below.
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }

        let supported = GraphicsCaptureSession::IsSupported().unwrap_or(false);
        if !supported {
            return Err("WGC: GraphicsCaptureSession is not supported on this OS".to_string());
        }

        let (d3d_device, d3d_context) = create_d3d11_device()?;
        let dxgi_device: IDXGIDevice = d3d_device
            .cast()
            .map_err(|e| format!("WGC: cast IDXGIDevice failed: {}", e))?;
        let winrt_device: IDirect3DDevice = unsafe {
            CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                .map_err(|e| format!("WGC: CreateDirect3D11DeviceFromDXGIDevice failed: {}", e))?
        }
        .cast()
        .map_err(|e| format!("WGC: cast IDirect3DDevice failed: {}", e))?;

        let interop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .map_err(|e| format!("WGC: IGraphicsCaptureItemInterop factory failed: {}", e))?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(HWND(hwnd)) }
            .map_err(|e| format!("WGC: CreateForWindow({:p}) failed: {}", hwnd, e))?;

        let item_size = item
            .Size()
            .map_err(|e| format!("WGC: GraphicsCaptureItem::Size failed: {}", e))?;
        if item_size.Width <= 0 || item_size.Height <= 0 {
            return Err(format!(
                "WGC: target HWND {:p} reported empty capture size {}x{}",
                hwnd, item_size.Width, item_size.Height
            ));
        }

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            item_size,
        )
        .map_err(|e| format!("WGC: CreateFreeThreaded failed: {}", e))?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("WGC: CreateCaptureSession failed: {}", e))?;

        // Keep clean frames without OS cursor; best-effort hide Win11 yellow capture border.
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetIsBorderRequired(false);

        session
            .StartCapture()
            .map_err(|e| format!("WGC: StartCapture failed: {}", e))?;

        let stride = (dst_w as usize * 3).div_ceil(4) * 4;
        let buf = vec![0u8; stride * dst_h as usize];

        Ok(Self {
            hwnd,
            dst_w,
            dst_h,
            stride,
            buf,
            d3d_device,
            d3d_context,
            winrt_device,
            _item: item,
            frame_pool,
            session,
            pool_size: item_size,
            staging: None,
            has_frame: false,
        })
    }

    pub fn stride(&self) -> usize {
        self.stride
    }

    /// Grab the latest frame as top-down BGR24 with 4-byte aligned stride.
    /// If the window is static and a previous frame was already captured, returns the cached buffer.
    pub fn grab_bgr24(&mut self) -> Result<&[u8], String> {
        if unsafe { win32::IsWindow(self.hwnd) } == 0 {
            return Err("WGC: target window was closed".to_string());
        }
        if unsafe { win32::IsIconic(self.hwnd) } != 0 {
            return Err("WGC: target window is minimized".to_string());
        }

        let mut latest = self.drain_latest_frame();
        if latest.is_none() && !self.has_frame {
            let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
            while Instant::now() < deadline {
                thread::sleep(FIRST_FRAME_POLL_SLEEP);
                latest = self.drain_latest_frame();
                if latest.is_some() {
                    break;
                }
            }
        }

        let Some(frame) = latest else {
            if self.has_frame {
                return Ok(&self.buf);
            }
            return Err("WGC: timed out waiting for first frame from DWM".to_string());
        };

        let result = self.process_frame(&frame);
        let _ = frame.Close();
        result?;
        self.has_frame = true;
        Ok(&self.buf)
    }

    fn drain_latest_frame(&self) -> Option<Direct3D11CaptureFrame> {
        let mut latest: Option<Direct3D11CaptureFrame> = None;
        while let Ok(frame) = self.frame_pool.TryGetNextFrame() {
            if let Some(prev) = latest.replace(frame) {
                let _ = prev.Close();
            }
        }
        latest
    }

    fn process_frame(&mut self, frame: &Direct3D11CaptureFrame) -> Result<(), String> {
        let content_size = frame
            .ContentSize()
            .map_err(|e| format!("WGC: ContentSize failed: {}", e))?;
        if content_size.Width <= 0 || content_size.Height <= 0 {
            return if self.has_frame {
                Ok(())
            } else {
                Err("WGC: captured frame has zero content size".to_string())
            };
        }

        if content_size.Width != self.pool_size.Width
            || content_size.Height != self.pool_size.Height
        {
            self.frame_pool
                .Recreate(
                    &self.winrt_device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    content_size,
                )
                .map_err(|e| format!("WGC: frame pool Recreate on resize failed: {}", e))?;
            self.pool_size = content_size;
            self.staging = None;
        }

        let surface = frame
            .Surface()
            .map_err(|e| format!("WGC: Frame::Surface failed: {}", e))?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|e| format!("WGC: cast IDirect3DDxgiInterfaceAccess failed: {}", e))?;
        let src_tex: ID3D11Texture2D = unsafe { access.GetInterface() }
            .map_err(|e| format!("WGC: GetInterface<ID3D11Texture2D> failed: {}", e))?;

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src_tex.GetDesc(&mut desc);
        }
        if desc.Width == 0 || desc.Height == 0 {
            return Err("WGC: source D3D11 texture has zero dimensions".to_string());
        }

        self.ensure_staging(desc.Width, desc.Height, desc.Format)?;
        let staging_tex = self.staging.as_ref().unwrap().tex.clone();

        unsafe {
            self.d3d_context.CopyResource(&staging_tex, &src_tex);
        }

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.d3d_context
                .Map(&staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("WGC: ID3D11DeviceContext::Map failed: {}", e))?;
        }

        let copy_res = if mapped.pData.is_null() {
            Err("WGC: mapped texture pointer is null".to_string())
        } else {
            let src_w = (content_size.Width as u32).min(desc.Width) as usize;
            let src_h = (content_size.Height as u32).min(desc.Height) as usize;
            let src_pitch = mapped.RowPitch as usize;
            let needed = src_pitch.saturating_mul(src_h);
            if src_w == 0 || src_h == 0 || src_pitch < src_w * 4 {
                Err("WGC: invalid mapped texture geometry".to_string())
            } else {
                let src_slice = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, needed) };
                bgra32_to_bgr24_resized(
                    src_slice,
                    src_w,
                    src_h,
                    src_pitch,
                    &mut self.buf,
                    self.dst_w as usize,
                    self.dst_h as usize,
                    self.stride,
                );
                Ok(())
            }
        };

        unsafe {
            self.d3d_context.Unmap(&staging_tex, 0);
        }
        copy_res
    }

    fn ensure_staging(&mut self, width: u32, height: u32, format: DXGI_FORMAT) -> Result<(), String> {
        let reuse = self
            .staging
            .as_ref()
            .is_some_and(|s| s.width == width && s.height == height && s.format == format);
        if reuse {
            return Ok(());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: if format.0 == 0 {
                DXGI_FORMAT_B8G8R8A8_UNORM
            } else {
                format
            },
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            self.d3d_device
                .CreateTexture2D(&desc, None, Some(&mut tex_opt))
                .map_err(|e| format!("WGC: CreateTexture2D(staging) failed: {}", e))?;
        }
        let tex = tex_opt.ok_or_else(|| "WGC: CreateTexture2D returned null texture".to_string())?;
        self.staging = Some(StagingTexture {
            tex,
            width,
            height,
            format,
        });
        Ok(())
    }
}

impl Drop for WgcWindowCapturer {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut last_err = String::new();
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let res = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        match res {
            Ok(()) => {
                if let (Some(d), Some(c)) = (device, context) {
                    return Ok((d, c));
                }
            }
            Err(e) => {
                last_err = format!("{}", e);
            }
        }
    }
    Err(format!("WGC: D3D11CreateDevice failed: {}", last_err))
}

/// Convert a top-down BGRA32 surface (`src_w x src_h`, row stride `src_pitch`) into
/// top-down BGR24 (`dst_w x dst_h`, row stride `dst_stride`) using fast fixed-point bilinear scaling.
#[allow(clippy::too_many_arguments)]
pub fn bgra32_to_bgr24_resized(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_pitch: usize,
    dst: &mut [u8],
    dst_w: usize,
    dst_h: usize,
    dst_stride: usize,
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }

    if src_w == dst_w && src_h == dst_h {
        for y in 0..dst_h {
            let srow = &src[y * src_pitch..y * src_pitch + src_w * 4];
            let drow = &mut dst[y * dst_stride..y * dst_stride + dst_w * 3];
            for (spx, dpx) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(3)) {
                dpx[0] = spx[0];
                dpx[1] = spx[1];
                dpx[2] = spx[2];
            }
        }
        return;
    }

    // Precompute horizontal bilinear coordinates and weights in 8-bit fixed point (0..256).
    let mut x_map: Vec<(usize, usize, u32)> = Vec::with_capacity(dst_w);
    let max_sx = (src_w - 1) as f64;
    let max_sy = (src_h - 1) as f64;
    let scale_x = src_w as f64 / dst_w as f64;
    let scale_y = src_h as f64 / dst_h as f64;

    for dx in 0..dst_w {
        let fx = (((dx as f64 + 0.5) * scale_x) - 0.5).clamp(0.0, max_sx);
        let x0 = fx.floor() as usize;
        let x1 = (x0 + 1).min(src_w - 1);
        let wx = ((fx - x0 as f64) * 256.0).round() as u32;
        x_map.push((x0 * 4, x1 * 4, wx));
    }

    for dy in 0..dst_h {
        let fy = (((dy as f64 + 0.5) * scale_y) - 0.5).clamp(0.0, max_sy);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(src_h - 1);
        let wy = ((fy - y0 as f64) * 256.0).round() as u32;
        let inv_wy = 256 - wy;

        let row0 = &src[y0 * src_pitch..y0 * src_pitch + src_w * 4];
        let row1 = &src[y1 * src_pitch..y1 * src_pitch + src_w * 4];
        let drow = &mut dst[dy * dst_stride..dy * dst_stride + dst_w * 3];

        for (dx, &(x0_off, x1_off, wx)) in x_map.iter().enumerate() {
            let inv_wx = 256 - wx;
            let w00 = inv_wx * inv_wy;
            let w10 = wx * inv_wy;
            let w01 = inv_wx * wy;
            let w11 = wx * wy;

            let b = (row0[x0_off] as u32 * w00
                + row0[x1_off] as u32 * w10
                + row1[x0_off] as u32 * w01
                + row1[x1_off] as u32 * w11
                + 32768)
                >> 16;
            let g = (row0[x0_off + 1] as u32 * w00
                + row0[x1_off + 1] as u32 * w10
                + row1[x0_off + 1] as u32 * w01
                + row1[x1_off + 1] as u32 * w11
                + 32768)
                >> 16;
            let r = (row0[x0_off + 2] as u32 * w00
                + row0[x1_off + 2] as u32 * w10
                + row1[x0_off + 2] as u32 * w01
                + row1[x1_off + 2] as u32 * w11
                + 32768)
                >> 16;

            let doff = dx * 3;
            drow[doff] = b as u8;
            drow[doff + 1] = g as u8;
            drow[doff + 2] = r as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bgra32_to_bgr24_same_size_and_scaled() {
        // 2x2 solid pixels in BGRA: top-left blue, top-right green, bottom-left red, bottom-right white
        let src: Vec<u8> = vec![
            255, 0, 0, 255, 0, 255, 0, 255, // row 0
            0, 0, 255, 255, 255, 255, 255, 255, // row 1
        ];
        let stride_2 = (2usize * 3).div_ceil(4) * 4;
        let mut dst_same = vec![0u8; stride_2 * 2];
        bgra32_to_bgr24_resized(&src, 2, 2, 8, &mut dst_same, 2, 2, stride_2);
        assert_eq!(&dst_same[0..6], &[255, 0, 0, 0, 255, 0]);
        assert_eq!(&dst_same[stride_2..stride_2 + 6], &[0, 0, 255, 255, 255, 255]);

        // Downscale 2x2 -> 1x1 should average all 4 pixels (~128, 128, 128)
        let stride_1 = 4usize;
        let mut dst_1 = vec![0u8; stride_1];
        bgra32_to_bgr24_resized(&src, 2, 2, 8, &mut dst_1, 1, 1, stride_1);
        assert!((dst_1[0] as i32 - 128).abs() <= 1);
        assert!((dst_1[1] as i32 - 128).abs() <= 1);
        assert!((dst_1[2] as i32 - 128).abs() <= 1);
    }
}
