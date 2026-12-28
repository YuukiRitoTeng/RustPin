//! 截图与录屏共用的 HDR 判定、SDR 白点查询与格式策略。

use tracing::debug;
use windows::core::Interface;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_RGB_STUDIO_G2084_NONE_P2020, DXGI_COLOR_SPACE_TYPE,
    DXGI_COLOR_SPACE_YCBCR_FULL_GHLG_TOPLEFT_P2020, DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_TOPLEFT_P2020,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::Win32::Graphics::Dxgi::{IDXGIOutput, IDXGIOutput6};

/// 默认 SDR 白点倍率（2.5 × 80 nit = 200 nit）。
/// 真机实测系统读到的白点为 272 nit，这次没有用到该默认值。
pub(crate) const DEFAULT_SDR_WHITE_SCALE: f32 = 2.5;

/// SDR 输出只申请 8 位帧并原样直出，不做任何色调映射。
pub(crate) const SDR_FORMATS: &[DXGI_FORMAT] = &[DXGI_FORMAT_B8G8R8A8_UNORM];

/// HDR 输出优先列出 FP16，同时保留 DXGI 要求支持的 BGRA8 格式。
pub(crate) const HDR_FORMATS: &[DXGI_FORMAT] =
    &[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];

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

/// HDR 输出正常只接受 FP16；最后一次尝试由调用方决定是否容忍 8 位兜底。
pub(crate) fn frame_format_acceptable(hdr: bool, format: DXGI_FORMAT) -> bool {
    if hdr {
        format == DXGI_FORMAT_R16G16B16A16_FLOAT
    } else {
        format == DXGI_FORMAT_B8G8R8A8_UNORM
    }
}

pub(crate) fn white_scale_or_default(queried: Option<f32>) -> f32 {
    match queried {
        Some(v) if v.is_finite() && v > 0.0 => v,
        _ => DEFAULT_SDR_WHITE_SCALE,
    }
}

pub(crate) fn utf16_name(name: &[u16]) -> String {
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    String::from_utf16_lossy(&name[..end])
}

/// 判断单个输出当前是否处于 HDR 色彩空间。
///
/// GetDesc1 需要 IDXGIOutput6（Windows 10 1809+）；查询失败时按 SDR 处理，
/// 走 8 位直出路径保证颜色正确，至多损失 HDR 动态范围，不会产生偏色。
pub(crate) fn output_supports_hdr(output: &IDXGIOutput) -> bool {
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
pub(crate) fn is_hdr_color_space(color_space: DXGI_COLOR_SPACE_TYPE) -> bool {
    HDR_COLOR_SPACES.contains(&color_space)
}

/// 通过 GDI 设备名关联当前 DXGI 输出与 DisplayConfig 活动路径。
/// SDRWhiteLevel 是 80 nit 的千分比，必须逐屏查询，不能直接使用主屏的亮度。
pub(crate) fn query_sdr_white_scale(device_name: &[u16]) -> Option<f32> {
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
