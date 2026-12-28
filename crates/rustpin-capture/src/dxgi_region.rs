//! 录屏与长截图共用的常驻 DXGI 桌面复制采集器。
//!
//! - 桌面复制会话、D3D11 设备和 staging 纹理在建立时创建一次，整个录制期间复用；
//! - 每帧只把与目标选区相交的那块 `CopySubresourceRegion` 回读，不下载整块桌面；
//! - HDR 输出优先申请 FP16（R16G16B16A16_FLOAT）并按该输出 SDR 白点映射到 BGRA8，
//!   SDR 输出保持 BGRA8 原样直出；
//! - `AcquireNextFrame` 使用零超时非阻塞语义，桌面静止时返回 `false` 由调用方复用上一帧；
//! - `DXGI_ERROR_ACCESS_LOST` 时自动重建该输出的复制会话并重新查询 SDR 白点；
//! - 系统光标按 `GetFramePointerShape` 提供的形状合成进帧，与 GDI 路径的可见效果一致。

use std::time::{Duration, Instant};

use rustpin_core::color::SdrWhiteMapper;
use rustpin_core::{CapturedFrame, PhysicalRect};
use tracing::{debug, warn};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_ROTATION_IDENTITY, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
};

use crate::error::CaptureError;
use crate::hdr::{
    frame_format_acceptable, output_supports_hdr, query_sdr_white_scale, white_scale_or_default,
    HDR_FORMATS, SDR_FORMATS,
};

/// 首帧等待预算：桌面静止时 DXGI 不出帧，超过这个时间才判定本次采集失败。
const FIRST_FRAME_BUDGET: Duration = Duration::from_millis(300);
/// 单个输出建立复制会话的最大尝试次数（最后一次允许退回旧接口）。
const MAX_SESSION_ATTEMPTS: u32 = 3;

struct FrameRelease(IDXGIOutputDuplication);

impl Drop for FrameRelease {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.ReleaseFrame();
        }
    }
}

fn is_access_lost(err: &CaptureError) -> bool {
    matches!(err, CaptureError::Win32(e) if e.code() == DXGI_ERROR_ACCESS_LOST)
}

/// 缓存最近一次光标形状与位置。DXGI 只在指针变化时更新这两项。
#[derive(Default)]
struct CursorCache {
    visible: bool,
    /// 相对所属输出左上角的物理像素坐标。
    position: (i32, i32),
    shape: Vec<u8>,
    info: DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    is_color: bool,
}

struct OutputSession {
    output: IDXGIOutput,
    device: ID3D11Device,
    duplication: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    context: ID3D11DeviceContext,
    output_rect: PhysicalRect,
    region: PhysicalRect,
    tex_w: u32,
    tex_h: u32,
    format: DXGI_FORMAT,
    hdr: bool,
    mapper: Option<SdrWhiteMapper>,
    white_nits_text: String,
    warned_non_fp16: bool,
    cursor: CursorCache,
    /// 该输出与选区交集的最近一帧纯净像素（不含光标叠加）。
    region_bgra: Vec<u8>,
}

impl OutputSession {
    fn build(
        output: &IDXGIOutput,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        output_rect: PhysicalRect,
        bounds: PhysicalRect,
    ) -> Result<Self, CaptureError> {
        let Some(region) = output_rect.intersect(&bounds) else {
            return Err(CaptureError::DxgiUnavailable(
                "output does not intersect target region".into(),
            ));
        };
        let desc = unsafe { output.GetDesc() }?;
        let device_name: Vec<u16> = desc.DeviceName.to_vec();
        let hdr = output_supports_hdr(output);

        for attempt in 1..=MAX_SESSION_ATTEMPTS {
            let last_attempt = attempt == MAX_SESSION_ATTEMPTS;
            let duplication = match create_duplication(output, device, hdr, last_attempt) {
                Ok(d) => d,
                Err(err) => {
                    warn!(attempt, err = %err, "recording DuplicateOutput failed; retrying");
                    continue;
                }
            };
            let dup_desc = unsafe { duplication.GetDesc() };
            let (tex_w, tex_h) = (dup_desc.ModeDesc.Width, dup_desc.ModeDesc.Height);
            let mode_format = dup_desc.ModeDesc.Format;
            if tex_w < output_rect.width || tex_h < output_rect.height {
                return Err(CaptureError::DxgiUnavailable(format!(
                    "duplication texture {tex_w}x{tex_h} smaller than output {}x{}",
                    output_rect.width, output_rect.height
                )));
            }
            if hdr && !frame_format_acceptable(hdr, mode_format) && !last_attempt {
                warn!(
                    attempt,
                    format = mode_format.0,
                    "recording duplication ModeDesc is not FP16 on HDR output; recreating session"
                );
                continue;
            }

            let staging = create_staging(device, region.width, region.height, mode_format)?;
            let (mapper_opt, white_is_default, white_nits_text) =
                if mode_format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                    let queried = query_sdr_white_scale(&device_name);
                    let scale = white_scale_or_default(queried);
                    let is_default = !matches!(queried, Some(v) if v.is_finite() && v > 0.0);
                    let text = if is_default {
                        format!("{:.1}(default)", scale * 80.0)
                    } else {
                        format!("{:.1}(measured)", scale * 80.0)
                    };
                    (SdrWhiteMapper::new(scale), is_default, text)
                } else {
                    (None, false, "n/a".to_string())
                };

            let abnormal = !frame_format_acceptable(hdr, mode_format) || white_is_default;
            if abnormal {
                warn!(
                    hdr,
                    format = mode_format.0,
                    white_nits = white_nits_text.as_str(),
                    attempt,
                    "dxgi recording session established with abnormal format or white level"
                );
            } else {
                debug!(
                    hdr,
                    format = mode_format.0,
                    white_nits = white_nits_text.as_str(),
                    attempt,
                    region = ?region,
                    "dxgi recording session established"
                );
            }

            return Ok(Self {
                output: output.clone(),
                device: device.clone(),
                duplication,
                staging,
                context: context.clone(),
                output_rect,
                region,
                tex_w,
                tex_h,
                format: mode_format,
                hdr,
                mapper: mapper_opt,
                white_nits_text,
                warned_non_fp16: false,
                cursor: CursorCache::default(),
                region_bgra: vec![0u8; (region.width as usize) * (region.height as usize) * 4],
            });
        }

        Err(CaptureError::DxgiUnavailable(format!(
            "failed to create recording duplication session after {MAX_SESSION_ATTEMPTS} attempts"
        )))
    }

    fn summary(&self) -> String {
        format!(
            "hdr={} format={} white_nits={}",
            self.hdr, self.format.0, self.white_nits_text
        )
    }

    /// 返回 `(是否有新像素帧, 指针状态是否变化)`。
    fn refresh_pixels(&mut self, wait_ms: u32) -> Result<(bool, bool), CaptureError> {
        let prev_ptr = (
            self.cursor.visible,
            self.cursor.position,
            self.cursor.shape.len(),
        );
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;

        match unsafe {
            self.duplication
                .AcquireNextFrame(wait_ms, &mut info, &mut resource)
        } {
            Ok(()) => {
                let _release = FrameRelease(self.duplication.clone());
                self.update_pointer(&info);
                let now_ptr = (
                    self.cursor.visible,
                    self.cursor.position,
                    self.cursor.shape.len(),
                );
                let ptr_changed = prev_ptr != now_ptr || info.PointerShapeBufferSize > 0;
                let initialized = info.AccumulatedFrames > 0 || info.LastPresentTime != 0;
                if initialized {
                    if let Some(res) = resource {
                        let texture: ID3D11Texture2D = res.cast()?;
                        self.blit_to(texture)?;
                        return Ok((true, ptr_changed));
                    }
                }
                Ok((false, ptr_changed))
            }
            Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok((false, false)),
            Err(err) => Err(err.into()),
        }
    }

    fn update_pointer(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) {
        if info.PointerPosition.Visible.as_bool() {
            self.cursor.visible = true;
            self.cursor.position = (
                info.PointerPosition.Position.x,
                info.PointerPosition.Position.y,
            );
        } else {
            self.cursor.visible = false;
        }

        let size = info.PointerShapeBufferSize;
        if size == 0 {
            return;
        }

        let mut shape = vec![0u8; size as usize];
        let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let mut required = 0u32;
        let ok = unsafe {
            self.duplication.GetFramePointerShape(
                size,
                shape.as_mut_ptr().cast(),
                &mut required,
                &mut shape_info,
            )
        };
        if ok.is_err() {
            debug!("GetFramePointerShape failed, cursor skipped this frame");
            return;
        }
        self.cursor.is_color = shape_info.Type as i32 == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0;
        self.cursor.info = shape_info;
        self.cursor.shape = shape;
    }

    fn blit_to(&mut self, texture: ID3D11Texture2D) -> Result<(), CaptureError> {
        let left = (self.region.x - self.output_rect.x).max(0) as u32;
        let top = (self.region.y - self.output_rect.y).max(0) as u32;
        let right = (left + self.region.width).min(self.tex_w);
        let bottom = (top + self.region.height).min(self.tex_h);
        if right <= left || bottom <= top {
            return Ok(());
        }
        let copy_w = (right - left) as usize;
        let copy_h = (bottom - top) as usize;

        let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut tex_desc) };
        if tex_desc.Format != self.format {
            return Err(CaptureError::DxgiUnavailable(format!(
                "frame format {} differs from session format {}",
                tex_desc.Format.0, self.format.0
            )));
        }
        if self.hdr && tex_desc.Format != DXGI_FORMAT_R16G16B16A16_FLOAT && !self.warned_non_fp16 {
            self.warned_non_fp16 = true;
            warn!(
                format = tex_desc.Format.0,
                "HDR recording output delivered non-FP16 frame; colors may be clipped"
            );
        }

        let region = D3D11_BOX {
            left,
            top,
            front: 0,
            right,
            bottom,
            back: 1,
        };
        unsafe {
            self.context.CopySubresourceRegion(
                &self.staging,
                0,
                0,
                0,
                0,
                &texture,
                0,
                Some(&region),
            );
        }

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        }
        let mut buf = std::mem::take(&mut self.region_bgra);
        let result = self.blit_mapped(&mapped, &mut buf, copy_w, copy_h);
        self.region_bgra = buf;
        unsafe {
            self.context.Unmap(&self.staging, 0);
        }
        result
    }

    fn blit_mapped(
        &self,
        mapped: &D3D11_MAPPED_SUBRESOURCE,
        dst_bgra: &mut [u8],
        copy_w: usize,
        copy_h: usize,
    ) -> Result<(), CaptureError> {
        if copy_w == 0 || copy_h == 0 || mapped.pData.is_null() {
            return Ok(());
        }
        let dst_stride = self.region.width as usize * 4;
        let row_bytes = copy_w * 4;
        let last_end = (copy_h - 1)
            .checked_mul(dst_stride)
            .and_then(|v| v.checked_add(row_bytes))
            .ok_or_else(|| CaptureError::DxgiUnavailable("region buffer offset overflow".into()))?;
        if last_end > dst_bgra.len() {
            return Err(CaptureError::DxgiUnavailable(
                "region buffer too small for output intersection".into(),
            ));
        }
        let src_pitch = mapped.RowPitch as usize;

        if self.format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            let src_len = (copy_h - 1) * src_pitch + copy_w * 8;
            let src_slice =
                unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, src_len) };
            if let Some(mapper) = &self.mapper {
                mapper.map_fp16_region(src_slice, dst_bgra, src_pitch, dst_stride, copy_w, copy_h);
            } else if let Some(fallback) = SdrWhiteMapper::new(crate::hdr::DEFAULT_SDR_WHITE_SCALE)
            {
                fallback
                    .map_fp16_region(src_slice, dst_bgra, src_pitch, dst_stride, copy_w, copy_h);
            }
        } else {
            for row in 0..copy_h {
                let src = unsafe { (mapped.pData as *const u8).add(row * src_pitch) };
                let dst_off = row * dst_stride;
                unsafe {
                    std::ptr::copy_nonoverlapping(src, dst_bgra[dst_off..].as_mut_ptr(), row_bytes);
                }
            }
        }
        Ok(())
    }

    fn composite_cursor(&self, dst: &mut CapturedFrame, bounds: PhysicalRect) {
        let cursor = &self.cursor;
        if !cursor.is_color || cursor.shape.is_empty() {
            return;
        }
        let info = &cursor.info;
        if info.Width == 0 || info.Height == 0 {
            return;
        }
        let shape_w = info.Width as usize;
        let shape_h = info.Height as usize;
        let pitch = info.Pitch as usize;
        if pitch < shape_w * 4 || cursor.shape.len() < pitch * shape_h {
            return;
        }

        let dst_w = bounds.width as usize;
        let dst_h = bounds.height as usize;
        let origin_x = self.output_rect.x + cursor.position.0;
        let origin_y = self.output_rect.y + cursor.position.1;

        for row in 0..shape_h {
            let dst_y = origin_y - bounds.y + row as i32;
            if dst_y < 0 || dst_y >= dst_h as i32 {
                continue;
            }
            for col in 0..shape_w {
                let dst_x = origin_x - bounds.x + col as i32;
                if dst_x < 0 || dst_x >= dst_w as i32 {
                    continue;
                }
                let src = row * pitch + col * 4;
                let alpha = cursor.shape[src + 3] as u32;
                if alpha == 0 {
                    continue;
                }
                let dst_idx = (dst_y as usize * dst_w + dst_x as usize) * 4;
                let inv = 255 - alpha;
                for channel in 0..3 {
                    let value = cursor.shape[src + channel] as u32
                        + dst.bgra[dst_idx + channel] as u32 * inv / 255;
                    dst.bgra[dst_idx + channel] = value.min(255) as u8;
                }
            }
        }
    }
}

/// 面向录屏与长截图的常驻 DXGI 采集器。
pub struct DxgiRegionCapturer {
    bounds: PhysicalRect,
    outputs: Vec<OutputSession>,
}

impl DxgiRegionCapturer {
    /// 为 `bounds` 建立覆盖所有相交输出的复制会话。
    pub fn new(bounds: PhysicalRect) -> Result<Self, CaptureError> {
        if bounds.is_empty() {
            return Err(CaptureError::NoMonitors);
        }

        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let mut outputs: Vec<OutputSession> = Vec::new();

        let mut adapter_idx = 0u32;
        loop {
            let adapter1: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(adapter_idx) } {
                Ok(adapter) => adapter,
                Err(_) => break,
            };
            adapter_idx += 1;
            let adapter: IDXGIAdapter = adapter1.cast()?;

            let mut output_idx = 0u32;
            let mut device_pair: Option<(ID3D11Device, ID3D11DeviceContext)> = None;
            loop {
                let output: IDXGIOutput = match unsafe { adapter.EnumOutputs(output_idx) } {
                    Ok(output) => output,
                    Err(_) => break,
                };
                output_idx += 1;

                let desc = unsafe { output.GetDesc() }?;
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY {
                    return Err(CaptureError::DxgiUnavailable(
                        "rotated display uses GDI fallback".into(),
                    ));
                }
                let rect = desc.DesktopCoordinates;
                let output_rect =
                    PhysicalRect::from_ltrb(rect.left, rect.top, rect.right, rect.bottom);
                if output_rect.intersect(&bounds).is_none() {
                    continue;
                }

                let (device, context) = match &device_pair {
                    Some(pair) => pair,
                    None => {
                        device_pair = Some(create_device(&adapter)?);
                        device_pair.as_ref().unwrap()
                    }
                };

                let session = OutputSession::build(&output, device, context, output_rect, bounds)?;
                outputs.push(session);
            }
        }

        if outputs.is_empty() {
            return Err(CaptureError::DxgiUnavailable(
                "no DXGI output intersects the recording region".into(),
            ));
        }

        let mut capturer = Self { bounds, outputs };
        capturer.warm_up();
        Ok(capturer)
    }

    /// 等待各输出首个真实像素帧写入各自的 region_bgra 缓存（桌面静止时允许超时继续）。
    fn warm_up(&mut self) {
        let deadline = Instant::now() + FIRST_FRAME_BUDGET;
        while Instant::now() < deadline {
            let mut got = false;
            for session in &mut self.outputs {
                match session.refresh_pixels(30) {
                    Ok((pixels, _)) => got |= pixels,
                    Err(err) => {
                        debug!("dxgi warm-up acquire failed: {err}");
                        return;
                    }
                }
            }
            if got {
                return;
            }
        }
        warn!("dxgi warm-up timed out (desktop static), first frames may repeat");
    }

    pub const fn bounds(&self) -> PhysicalRect {
        self.bounds
    }

    pub fn output_count(&self) -> usize {
        self.outputs.len()
    }

    pub fn summary(&self) -> String {
        self.outputs
            .iter()
            .map(|o| o.summary())
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// 每次合成：先用各输出自己的最近一帧缓存铺底，再把光标画到输出帧上（光标绝不写回缓存）。
    /// 返回 `true` 表示任一输出有新像素帧，或在 `draw_cursor` 下指针状态发生变化。
    pub fn capture_into(
        &mut self,
        dst: &mut CapturedFrame,
        draw_cursor: bool,
    ) -> Result<bool, CaptureError> {
        let expected = self.bounds.width as usize * self.bounds.height as usize * 4;
        if dst.bgra.len() != expected {
            dst.bgra.resize(expected, 0);
        }
        dst.bounds = self.bounds;

        let mut fresh_pixels = false;
        let mut ptr_changed = false;
        for idx in 0..self.outputs.len() {
            match self.outputs[idx].refresh_pixels(0) {
                Ok((pix, ptr)) => {
                    fresh_pixels |= pix;
                    ptr_changed |= ptr;
                }
                Err(err) if is_access_lost(&err) => {
                    warn!("DXGI recording session ACCESS_LOST; rebuilding duplication and SDR white point");
                    let mut new_session = {
                        let s = &self.outputs[idx];
                        OutputSession::build(
                            &s.output,
                            &s.device,
                            &s.context,
                            s.output_rect,
                            self.bounds,
                        )?
                    };
                    new_session.region_bgra = std::mem::take(&mut self.outputs[idx].region_bgra);
                    self.outputs[idx] = new_session;
                    let (pix, ptr) = self.outputs[idx].refresh_pixels(30)?;
                    fresh_pixels |= pix;
                    ptr_changed |= ptr;
                }
                Err(err) => return Err(err),
            }
        }

        let dst_stride = self.bounds.width as usize * 4;
        for session in &self.outputs {
            let dst_x = (session.region.x - self.bounds.x).max(0) as usize;
            let dst_y = (session.region.y - self.bounds.y).max(0) as usize;
            let row_bytes = session.region.width as usize * 4;
            for row in 0..session.region.height as usize {
                let dst_off = (dst_y + row) * dst_stride + dst_x * 4;
                if dst_off + row_bytes > dst.bgra.len() {
                    break;
                }
                let src_off = row * row_bytes;
                dst.bgra[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&session.region_bgra[src_off..src_off + row_bytes]);
            }
        }

        if draw_cursor {
            for session in &self.outputs {
                if session.cursor.visible {
                    session.composite_cursor(dst, self.bounds);
                }
            }
        }
        Ok(fresh_pixels || (draw_cursor && ptr_changed))
    }
}

fn create_device(
    adapter: &IDXGIAdapter,
) -> Result<(ID3D11Device, ID3D11DeviceContext), CaptureError> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    match (device, context) {
        (Some(device), Some(context)) => Ok((device, context)),
        _ => Err(CaptureError::DxgiUnavailable(
            "D3D11CreateDevice returned null interface".into(),
        )),
    }
}

fn create_duplication(
    output: &IDXGIOutput,
    device: &ID3D11Device,
    hdr: bool,
    allow_legacy_fallback: bool,
) -> Result<IDXGIOutputDuplication, CaptureError> {
    let formats = if hdr { HDR_FORMATS } else { SDR_FORMATS };
    if let Ok(output5) = output.cast::<IDXGIOutput5>() {
        match unsafe { output5.DuplicateOutput1(device, 0, formats) } {
            Ok(dupl) => return Ok(dupl),
            Err(err) if hdr && !allow_legacy_fallback => {
                return Err(CaptureError::DxgiUnavailable(format!(
                    "DuplicateOutput1 failed on HDR output: {err}"
                )));
            }
            Err(_) => {}
        }
    } else if hdr && !allow_legacy_fallback {
        return Err(CaptureError::DxgiUnavailable(
            "IDXGIOutput5 unavailable on HDR output".into(),
        ));
    }
    let output1: IDXGIOutput1 = output.cast()?;
    Ok(unsafe { output1.DuplicateOutput(device)? })
}

fn create_staging(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D, CaptureError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut texture = None;
    unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut texture))?;
    }
    texture.ok_or_else(|| CaptureError::DxgiUnavailable("staging texture allocation failed".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_intersection_matches_output() {
        let output = PhysicalRect::from_ltrb(0, 0, 3840, 2160);
        let selection = PhysicalRect::from_ltrb(100, 200, 2020, 1280);
        let region = output.intersect(&selection).expect("intersects");
        assert_eq!(region, selection);
    }

    #[test]
    fn cross_output_selection_splits() {
        let left = PhysicalRect::from_ltrb(-3072, 146, 0, 2066);
        let right = PhysicalRect::from_ltrb(0, 0, 3840, 2160);
        let selection = PhysicalRect::from_ltrb(-500, 300, 500, 900);
        assert_eq!(
            left.intersect(&selection),
            Some(PhysicalRect::from_ltrb(-500, 300, 0, 900))
        );
        assert_eq!(
            right.intersect(&selection),
            Some(PhysicalRect::from_ltrb(0, 300, 500, 900))
        );
    }

    #[test]
    #[ignore = "requires interactive Windows desktop"]
    fn bench_capture_region_real_desktop() {
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
        let w = unsafe { GetSystemMetrics(SM_CXSCREEN) } as u32;
        let h = unsafe { GetSystemMetrics(SM_CYSCREEN) } as u32;
        let rect = PhysicalRect::new(0, 0, w, h);
        let t_init = Instant::now();
        let first = crate::capture_region(rect).expect("first region capture");
        let init_ms = t_init.elapsed().as_secs_f64() * 1000.0;
        let mut times = Vec::new();
        for _ in 0..60 {
            let t0 = Instant::now();
            let frame = crate::capture_region(rect).expect("region capture");
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(frame.bgra.len(), first.bgra.len());
            times.push(dt);
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "REGION_BENCH actual={}x{} init_ms={:.3} mean_ms={:.3} median_ms={:.3} p95_ms={:.3}",
            first.bounds.width,
            first.bounds.height,
            init_ms,
            times.iter().sum::<f64>() / times.len() as f64,
            times[times.len() / 2],
            times[(times.len() as f64 * 0.95) as usize - 1]
        );
    }
}
