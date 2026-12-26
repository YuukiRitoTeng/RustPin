use std::time::{Duration, Instant};

use rustpin_core::color::{f16_hdr_to_srgb_u8, SdrWhiteMapper};
use rustpin_core::{CapturedFrame, PhysicalRect};
use tracing::{debug, warn};
use windows::core::Interface;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_RGB_STUDIO_G2084_NONE_P2020, DXGI_COLOR_SPACE_TYPE,
    DXGI_COLOR_SPACE_YCBCR_FULL_GHLG_TOPLEFT_P2020, DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_TOPLEFT_P2020,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_ROTATION_IDENTITY,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIOutput5,
    IDXGIOutput6, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

use crate::error::CaptureError;

/// 默认 SDR 白点倍率（2.5 × 80 nit = 200 nit）。
/// 真机实测系统读到的白点为 272 nit，这次没有用到该默认值。
const DEFAULT_SDR_WHITE_SCALE: f32 = 2.5;

/// 每个输出最多尝试次数：每次都新建 duplication 会话以拿到完整桌面首帧。
const MAX_OUTPUT_ATTEMPTS: u32 = 3;
const FRAME_ACQUIRE_TIMEOUT_MS: u32 = 50;
const FRAME_WAIT_BUDGET: Duration = Duration::from_millis(500);
const OUTPUT_RETRY_BUDGET: Duration = Duration::from_millis(1500);

/// SDR 输出只申请 8 位帧并原样直出，不做任何色调映射。
const SDR_FORMATS: &[DXGI_FORMAT] = &[DXGI_FORMAT_B8G8R8A8_UNORM];

/// HDR 输出优先列出 FP16，同时保留 DXGI 要求支持的 BGRA8 格式。
const HDR_FORMATS: &[DXGI_FORMAT] = &[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];

/// 属于 HDR 传递函数（scRGB 线性 / PQ / HLG）的输出色彩空间。
/// SDR（BT.709/BT.2020 的 G22/G24）即使是 10 位输出也不在此列：
/// 决定是否需要色调映射的是传递函数而非位深。
const HDR_COLOR_SPACES: &[DXGI_COLOR_SPACE_TYPE] = &[
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_RGB_STUDIO_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_TOPLEFT_P2020,
    DXGI_COLOR_SPACE_YCBCR_FULL_GHLG_TOPLEFT_P2020,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020,
];

struct FrameReleaseGuard<'a>(&'a IDXGIOutputDuplication);

impl Drop for FrameReleaseGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.ReleaseFrame();
        }
    }
}

pub fn capture_dxgi(virtual_bounds: PhysicalRect) -> Result<CapturedFrame, CaptureError> {
    if virtual_bounds.is_empty() {
        return Err(CaptureError::NoMonitors);
    }

    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut canvas =
        vec![0u8; (virtual_bounds.width as usize) * (virtual_bounds.height as usize) * 4];
    let mut captured_outputs = 0usize;

    let mut adapter_idx = 0u32;
    loop {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(e.into()),
        };
        adapter_idx += 1;

        let mut output_idx = 0u32;
        let mut device_pair: Option<(ID3D11Device, ID3D11DeviceContext)> = None;

        loop {
            let output = match unsafe { adapter.EnumOutputs(output_idx) } {
                Ok(o) => o,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e.into()),
            };
            output_idx += 1;

            let desc = unsafe { output.GetDesc()? };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            // 竖屏/旋转屏幕的输出帧为未旋转传感器方向，交由 GDI 兜底保证坐标严格对齐。
            if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY {
                return Err(CaptureError::DxgiUnavailable(
                    "rotated display uses GDI fallback".into(),
                ));
            }

            let (device, context) = match &device_pair {
                Some(pair) => pair,
                None => {
                    let base_adapter: IDXGIAdapter = adapter.cast()?;
                    device_pair = Some(create_d3d11_device(&base_adapter)?);
                    device_pair.as_ref().unwrap()
                }
            };

            let hdr = output_supports_hdr(&output);
            let r = desc.DesktopCoordinates;
            let output_rect = PhysicalRect::from_ltrb(r.left, r.top, r.right, r.bottom);
            let device_name = utf16_name(&desc.DeviceName);

            let start = Instant::now();
            let mut attempts = 0u32;
            let mut last_err: Option<CaptureError> = None;
            let mut outcome = None;

            for attempt in 1..=MAX_OUTPUT_ATTEMPTS {
                if attempt > 1 && start.elapsed() >= OUTPUT_RETRY_BUDGET {
                    warn!(
                        device = device_name.as_str(),
                        attempt, "output retry budget exhausted"
                    );
                    break;
                }
                attempts = attempt;
                let last_attempt = attempt == MAX_OUTPUT_ATTEMPTS;

                let duplication = match create_duplication(&output, device, hdr, last_attempt) {
                    Ok(d) => d,
                    Err(err) => {
                        warn!(
                            device = device_name.as_str(),
                            attempt,
                            err = %err,
                            "failed to create duplication session; retrying"
                        );
                        last_err = Some(err);
                        continue;
                    }
                };

                let mode_format = unsafe { duplication.GetDesc() }.ModeDesc.Format;
                if hdr && !frame_format_acceptable(hdr, mode_format) && !last_attempt {
                    warn!(
                        device = device_name.as_str(),
                        attempt,
                        format = mode_format.0,
                        "duplication ModeDesc is not FP16 on HDR output; recreating session"
                    );
                    last_err = Some(CaptureError::DxgiUnavailable(format!(
                        "HDR output negotiated non-FP16 ModeDesc format {}",
                        mode_format.0
                    )));
                    continue;
                }

                match capture_output_into(
                    device,
                    context,
                    &duplication,
                    output_rect,
                    virtual_bounds,
                    &mut canvas,
                    OutputCaptureOptions {
                        device_name: &desc.DeviceName,
                        hdr,
                        allow_8bit_fallback: last_attempt,
                    },
                ) {
                    Ok(res) => {
                        outcome = Some(res);
                        break;
                    }
                    Err(err) => {
                        warn!(
                            device = device_name.as_str(),
                            attempt,
                            err = %err,
                            "DXGI frame capture attempt failed; retrying"
                        );
                        last_err = Some(err);
                    }
                }
            }

            let Some(outcome) = outcome else {
                return Err(last_err.unwrap_or_else(|| {
                    CaptureError::DxgiUnavailable(format!(
                        "DXGI capture failed for output {device_name}"
                    ))
                }));
            };

            let white_nits_text = match outcome.white_scale {
                Some(scale) if outcome.white_is_default => {
                    format!("{:.1}(default)", scale * 80.0)
                }
                Some(scale) => format!("{:.1}(measured)", scale * 80.0),
                None => "n/a".to_string(),
            };
            let summary_abnormal = attempts > 1
                || (hdr && outcome.format != DXGI_FORMAT_R16G16B16A16_FLOAT)
                || outcome.white_is_default;
            if summary_abnormal {
                warn!(
                    device = device_name.as_str(),
                    hdr,
                    format = outcome.format.0,
                    white_nits = white_nits_text.as_str(),
                    attempts,
                    backend = "dxgi",
                    "DXGI output capture summary"
                );
            } else {
                debug!(
                    device = device_name.as_str(),
                    hdr,
                    format = outcome.format.0,
                    white_nits = white_nits_text.as_str(),
                    attempts,
                    backend = "dxgi",
                    "DXGI output capture summary"
                );
            }

            captured_outputs += 1;
        }
    }

    if captured_outputs == 0 {
        return Err(CaptureError::DxgiUnavailable(
            "no DXGI desktop outputs captured".into(),
        ));
    }

    Ok(CapturedFrame::new(virtual_bounds, canvas)?)
}

fn create_d3d11_device(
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
        (Some(d), Some(c)) => Ok((d, c)),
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
    // 优先使用 DuplicateOutput1 按输出色彩空间申请帧格式。
    // 向 DuplicateOutput1 声明支持 FP16 时，即便是 SDR 显示器，DWM 也会把画面
    // 转成线性 FP16 帧交付；若再对其做 ACES，就会把 SDR 白（线性 1.0）当作
    // HDR 亮度压缩，出现白被压灰、颜色过饱和的偏色。因此只有 HDR 输出才
    // 申请 FP16，SDR 输出只申请 8 位帧原样直出。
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
    let dupl = unsafe { output1.DuplicateOutput(device)? };
    Ok(dupl)
}

/// 是否存在处于 HDR 色彩空间的已连接桌面输出，用于 GDI 回退日志标记。
pub fn has_hdr_outputs() -> bool {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return false;
    };
    let mut adapter_idx = 0u32;
    loop {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
            Ok(a) => a,
            Err(_) => return false,
        };
        adapter_idx += 1;
        let mut output_idx = 0u32;
        while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
            output_idx += 1;
            let Ok(desc) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            if desc.AttachedToDesktop.as_bool() && output_supports_hdr(&output) {
                return true;
            }
        }
    }
}

/// HDR 输出正常只接受 FP16；最后一次尝试由调用方决定是否容忍 8 位兜底。
fn frame_format_acceptable(hdr: bool, format: DXGI_FORMAT) -> bool {
    if hdr {
        format == DXGI_FORMAT_R16G16B16A16_FLOAT
    } else {
        format == DXGI_FORMAT_B8G8R8A8_UNORM
    }
}

fn white_scale_or_default(queried: Option<f32>) -> f32 {
    match queried {
        Some(v) if v.is_finite() && v > 0.0 => v,
        _ => DEFAULT_SDR_WHITE_SCALE,
    }
}

fn utf16_name(name: &[u16]) -> String {
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    String::from_utf16_lossy(&name[..end])
}

/// 判断单个输出当前是否处于 HDR 色彩空间。
///
/// GetDesc1 需要 IDXGIOutput6（Windows 10 1809+）；查询失败时按 SDR 处理，
/// 走 8 位直出路径保证颜色正确，至多损失 HDR 动态范围，不会产生偏色。
fn output_supports_hdr(output: &IDXGIOutput) -> bool {
    let Ok(output6) = output.cast::<IDXGIOutput6>() else {
        return false;
    };
    let desc = match unsafe { output6.GetDesc1() } {
        Ok(desc) => desc,
        Err(_) => return false,
    };
    is_hdr_color_space(desc.ColorSpace)
}

/// 判断输出色彩空间是否属于 HDR 传递函数（scRGB/PQ/HLG）。纯逻辑，便于单测。
fn is_hdr_color_space(color_space: DXGI_COLOR_SPACE_TYPE) -> bool {
    HDR_COLOR_SPACES.contains(&color_space)
}

/// 通过 GDI 设备名关联当前 DXGI 输出与 DisplayConfig 活动路径。
/// SDRWhiteLevel 是 80 nit 的千分比，必须逐屏查询，不能直接使用主屏的亮度。
fn query_sdr_white_scale(device_name: &[u16]) -> Option<f32> {
    fn without_nul(name: &[u16]) -> &[u16] {
        &name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())]
    }

    // 显示器拓扑可能在两次 API 调用之间变化，因此允许重新取缓冲区大小。
    for _ in 0..3 {
        let (mut path_count, mut mode_count) = (0, 0);
        let status = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if status != ERROR_SUCCESS || path_count == 0 {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let status = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if status != ERROR_SUCCESS {
            return None;
        }
        for path in paths.iter().take(path_count as usize) {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != 0
                || without_nul(&source.viewGdiDeviceName) != without_nul(device_name)
            {
                continue;
            }
            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            if unsafe { DisplayConfigGetDeviceInfo(&mut white.header) } == 0
                && white.SDRWhiteLevel > 0
            {
                let scale = white.SDRWhiteLevel as f32 / 1000.0;
                debug!(sdr_white_nits = scale * 80.0, "HDR display SDR white level");
                return Some(scale);
            }
        }
        return None;
    }
    None
}

struct OutputCaptureOutcome {
    format: DXGI_FORMAT,
    white_scale: Option<f32>,
    white_is_default: bool,
}

struct OutputCaptureOptions<'a> {
    device_name: &'a [u16],
    hdr: bool,
    allow_8bit_fallback: bool,
}

fn capture_output_into(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    duplication: &IDXGIOutputDuplication,
    output_rect: PhysicalRect,
    virtual_bounds: PhysicalRect,
    dst_bgra: &mut [u8],
    options: OutputCaptureOptions<'_>,
) -> Result<OutputCaptureOutcome, CaptureError> {
    let OutputCaptureOptions {
        device_name,
        hdr,
        allow_8bit_fallback,
    } = options;
    // 新建的桌面复制对象在 DWM 未提交实际桌面画面前，可能返回 AccumulatedFrames == 0（仅光标更新）
    // 或 LastPresentTime == 0（未初始化全黑纹理），在 500ms 总预算内跳过并继续等，单次 Acquire 50ms。
    let deadline = Instant::now() + FRAME_WAIT_BUDGET;
    loop {
        if Instant::now() >= deadline {
            return Err(CaptureError::DxgiUnavailable(
                "timed out acquiring initial DXGI frame within 500ms".into(),
            ));
        }
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;

        match unsafe {
            duplication.AcquireNextFrame(FRAME_ACQUIRE_TIMEOUT_MS, &mut frame_info, &mut resource)
        } {
            Ok(()) => {
                let _release = FrameReleaseGuard(duplication);
                if frame_info.AccumulatedFrames == 0 || frame_info.LastPresentTime == 0 {
                    continue;
                }
                let Some(res) = resource else {
                    continue;
                };
                let gpu_tex: ID3D11Texture2D = res.cast()?;
                let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { gpu_tex.GetDesc(&mut tex_desc) };
                let tex_format = tex_desc.Format;

                if !frame_format_acceptable(hdr, tex_format) && !allow_8bit_fallback {
                    return Err(CaptureError::DxgiUnavailable(format!(
                        "texture format {} is not FP16 on HDR output",
                        tex_format.0
                    )));
                }
                if hdr && !frame_format_acceptable(hdr, tex_format) {
                    warn!(
                        format = tex_format.0,
                        "HDR output accepted non-FP16 texture on last attempt; expect 8-bit clipping"
                    );
                }

                let mut white_scale = None;
                let mut white_is_default = false;
                let mapper = if tex_format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                    let queried = query_sdr_white_scale(device_name);
                    let scale = white_scale_or_default(queried);
                    white_is_default = !matches!(queried, Some(v) if v.is_finite() && v > 0.0);
                    white_scale = Some(scale);
                    if white_is_default {
                        warn!(
                            white_scale,
                            "SDR white level unavailable; using default SDR white scale (200 nit, 待真机核对)"
                        );
                    }
                    SdrWhiteMapper::new(scale)
                } else {
                    None
                };

                copy_texture_into(
                    device,
                    context,
                    &gpu_tex,
                    output_rect,
                    virtual_bounds,
                    dst_bgra,
                    mapper.as_ref(),
                )?;
                return Ok(OutputCaptureOutcome {
                    format: tex_format,
                    white_scale,
                    white_is_default,
                });
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                return Err(CaptureError::DxgiUnavailable(
                    "DXGI_ERROR_ACCESS_LOST while acquiring initial frame (retryable)".into(),
                ));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn copy_texture_into(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    gpu_tex: &ID3D11Texture2D,
    output_rect: PhysicalRect,
    virtual_bounds: PhysicalRect,
    dst_bgra: &mut [u8],
    mapper: Option<&SdrWhiteMapper>,
) -> Result<(), CaptureError> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { gpu_tex.GetDesc(&mut desc) };

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: desc.Width,
        Height: desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: desc.Format,
        SampleDesc: desc.SampleDesc,
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };

    let mut staging: Option<ID3D11Texture2D> = None;
    unsafe {
        device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
    }
    let staging = staging.ok_or_else(|| {
        CaptureError::DxgiUnavailable("CreateTexture2D returned null staging texture".into())
    })?;

    unsafe {
        context.CopyResource(&staging, gpu_tex);
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
    }

    let copy_result = blit_mapped_to_virtual(
        &mapped,
        &desc,
        output_rect,
        virtual_bounds,
        dst_bgra,
        mapper,
    );

    unsafe {
        context.Unmap(&staging, 0);
    }
    copy_result
}

fn blit_mapped_to_virtual(
    mapped: &D3D11_MAPPED_SUBRESOURCE,
    desc: &D3D11_TEXTURE2D_DESC,
    output_rect: PhysicalRect,
    virtual_bounds: PhysicalRect,
    dst_bgra: &mut [u8],
    mapper: Option<&SdrWhiteMapper>,
) -> Result<(), CaptureError> {
    let Some(clipped) = output_rect.intersect(&virtual_bounds) else {
        return Ok(());
    };

    let src_x0 = (clipped.x - output_rect.x) as usize;
    let src_y0 = (clipped.y - output_rect.y) as usize;
    let dst_x0 = (clipped.x - virtual_bounds.x) as usize;
    let dst_y0 = (clipped.y - virtual_bounds.y) as usize;
    let copy_w = (clipped.width as usize).min(desc.Width.saturating_sub(src_x0 as u32) as usize);
    let copy_h = (clipped.height as usize).min(desc.Height.saturating_sub(src_y0 as u32) as usize);
    let dst_stride = virtual_bounds.width as usize * 4;
    let src_pitch = mapped.RowPitch as usize;

    match desc.Format {
        DXGI_FORMAT_B8G8R8A8_UNORM => {
            for row in 0..copy_h {
                let src_row = unsafe {
                    std::slice::from_raw_parts(
                        (mapped.pData as *const u8).add((src_y0 + row) * src_pitch + src_x0 * 4),
                        copy_w * 4,
                    )
                };
                let dst_start = (dst_y0 + row) * dst_stride + dst_x0 * 4;
                dst_bgra[dst_start..dst_start + copy_w * 4].copy_from_slice(src_row);
            }
            Ok(())
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT => {
            for row in 0..copy_h {
                let src_row = unsafe {
                    std::slice::from_raw_parts(
                        (mapped.pData as *const u8).add((src_y0 + row) * src_pitch + src_x0 * 8),
                        copy_w * 8,
                    )
                };
                let dst_start = (dst_y0 + row) * dst_stride + dst_x0 * 4;
                let dst_row = &mut dst_bgra[dst_start..dst_start + copy_w * 4];
                for (src_px, dst_px) in src_row
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    let r = u16::from_le_bytes([src_px[0], src_px[1]]);
                    let g = u16::from_le_bytes([src_px[2], src_px[3]]);
                    let b = u16::from_le_bytes([src_px[4], src_px[5]]);
                    *dst_px = if let Some(mapper) = mapper {
                        mapper.map_fp16_to_bgra(r, g, b)
                    } else {
                        [
                            f16_hdr_to_srgb_u8(b),
                            f16_hdr_to_srgb_u8(g),
                            f16_hdr_to_srgb_u8(r),
                            255,
                        ]
                    };
                }
            }
            Ok(())
        }
        other => Err(CaptureError::DxgiUnavailable(format!(
            "unsupported DXGI surface format: {}",
            other.0
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        frame_format_acceptable, is_hdr_color_space, white_scale_or_default,
        DEFAULT_SDR_WHITE_SCALE,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        DXGI_COLOR_SPACE_RGB_STUDIO_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_STUDIO_G22_NONE_P709,
        DXGI_COLOR_SPACE_YCBCR_FULL_GHLG_TOPLEFT_P2020, DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_R16G16B16A16_FLOAT,
    };

    #[test]
    fn frame_format_acceptance_follows_hdr_policy() {
        assert!(frame_format_acceptable(
            true,
            DXGI_FORMAT_R16G16B16A16_FLOAT
        ));
        assert!(!frame_format_acceptable(true, DXGI_FORMAT_B8G8R8A8_UNORM));
        assert!(frame_format_acceptable(false, DXGI_FORMAT_B8G8R8A8_UNORM));
        assert!(!frame_format_acceptable(
            false,
            DXGI_FORMAT_R16G16B16A16_FLOAT
        ));
    }

    #[test]
    fn white_scale_falls_back_to_default_only_when_missing_or_invalid() {
        assert_eq!(white_scale_or_default(Some(1.6)), 1.6);
        for bad in [
            None,
            Some(0.0),
            Some(-1.0),
            Some(f32::NAN),
            Some(f32::INFINITY),
        ] {
            assert_eq!(white_scale_or_default(bad), DEFAULT_SDR_WHITE_SCALE);
        }
    }

    #[test]
    fn hdr_transfer_functions_are_hdr() {
        // scRGB（Windows HDR 桌面）与 PQ（HDR10）都需要申请 FP16 抓屏。
        assert!(is_hdr_color_space(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709));
        assert!(is_hdr_color_space(
            DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
        ));
        assert!(is_hdr_color_space(
            DXGI_COLOR_SPACE_RGB_STUDIO_G2084_NONE_P2020
        ));
        assert!(is_hdr_color_space(
            DXGI_COLOR_SPACE_YCBCR_FULL_GHLG_TOPLEFT_P2020
        ));
    }

    #[test]
    fn sdr_transfer_functions_are_not_hdr() {
        // 普通 SDR 显示器（含 BT.2020 广色域但 gamma 2.2 的输出）必须直出，
        // 否则会对 SDR 白做 ACES 压缩导致偏色。
        assert!(!is_hdr_color_space(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709));
        assert!(!is_hdr_color_space(
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P2020
        ));
        assert!(!is_hdr_color_space(
            DXGI_COLOR_SPACE_RGB_STUDIO_G22_NONE_P709
        ));
    }
}
