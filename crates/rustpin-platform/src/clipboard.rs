use std::mem::size_of;
use std::ptr::copy_nonoverlapping;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Duration;

use rustpin_core::{CapturedFrame, PhysicalRect};
use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFOHEADER, BITMAPV5HEADER, BI_BITFIELDS, BI_RGB, LCS_GM_IMAGES,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_USER};

use crate::error::PlatformError;

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_DIBV5: u32 = 17;
const LCS_SRGB: u32 = 0x7352_4742;

#[derive(Debug, Clone)]
pub enum ClipboardContent {
    Image(CapturedFrame),
    Text(String),
}

pub const WM_CLIPBOARD_BUSY: u32 = WM_USER + 217;
static CLIPBOARD_NOTIFY_HWND: AtomicIsize = AtomicIsize::new(0);

pub fn set_clipboard_notify_hwnd(hwnd: HWND) {
    CLIPBOARD_NOTIFY_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
}

struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> Result<Self, PlatformError> {
        for attempt in 0..10 {
            if unsafe { OpenClipboard(HWND::default()) }.is_ok() {
                return Ok(Self);
            }
            if attempt < 9 {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let raw = CLIPBOARD_NOTIFY_HWND.load(Ordering::Relaxed);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(raw as *mut _),
                    WM_CLIPBOARD_BUSY,
                    windows::Win32::Foundation::WPARAM(0),
                    windows::Win32::Foundation::LPARAM(0),
                );
            }
        }
        Err(PlatformError::Clipboard(
            "OpenClipboard failed after 10 retries".into(),
        ))
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// 单次剪贴板事务同时写入 CF_DIBV5（兼容传统软件）与 PNG（保留透明通道）。
pub fn write_image_to_clipboard(frame: &CapturedFrame) -> Result<(), PlatformError> {
    let dibv5 = build_dibv5_bytes(frame);
    let png_bytes = frame.encode_png()?;
    let png_format = unsafe { RegisterClipboardFormatW(w!("PNG")) };

    let _guard = ClipboardGuard::open()?;
    unsafe {
        EmptyClipboard().map_err(|e| PlatformError::Clipboard(format!("EmptyClipboard: {e}")))?;
    }

    set_clipboard_bytes(CF_DIBV5, &dibv5)?;
    if png_format != 0 {
        set_clipboard_bytes(png_format, &png_bytes)?;
    }

    Ok(())
}

pub fn write_text_to_clipboard(text: &str) -> Result<(), PlatformError> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let bytes = unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };

    let _guard = ClipboardGuard::open()?;
    unsafe {
        EmptyClipboard().map_err(|e| PlatformError::Clipboard(format!("EmptyClipboard: {e}")))?;
    }
    set_clipboard_bytes(CF_UNICODETEXT, bytes)
}

/// 读取剪贴板内容（优先位图，其次 Unicode 文本），用于一键贴图。
pub fn read_clipboard_content() -> Result<Option<ClipboardContent>, PlatformError> {
    let _guard = ClipboardGuard::open()?;

    if unsafe { IsClipboardFormatAvailable(CF_DIBV5) }.is_ok() {
        if let Some(frame) = read_dib_format(CF_DIBV5) {
            return Ok(Some(ClipboardContent::Image(frame)));
        }
    }
    if unsafe { IsClipboardFormatAvailable(CF_DIB) }.is_ok() {
        if let Some(frame) = read_dib_format(CF_DIB) {
            return Ok(Some(ClipboardContent::Image(frame)));
        }
    }
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_ok() {
        if let Some(text) = read_unicode_text() {
            if !text.trim().is_empty() {
                return Ok(Some(ClipboardContent::Text(text)));
            }
        }
    }

    Ok(None)
}

fn read_unicode_text() -> Option<String> {
    unsafe {
        let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
        let hmem = HGLOBAL(handle.0);
        let size = GlobalSize(hmem);
        if size < 2 {
            return None;
        }
        let ptr = GlobalLock(hmem) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr, size / 2);
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let text = String::from_utf16_lossy(&slice[..len]);
        let _ = GlobalUnlock(hmem);
        Some(text)
    }
}

fn read_dib_format(format: u32) -> Option<CapturedFrame> {
    unsafe {
        let handle = GetClipboardData(format).ok()?;
        let hmem = HGLOBAL(handle.0);
        let total_size = GlobalSize(hmem);
        if total_size < size_of::<BITMAPINFOHEADER>() {
            return None;
        }
        let ptr = GlobalLock(hmem) as *const u8;
        if ptr.is_null() {
            return None;
        }
        let result = parse_dib_bytes(std::slice::from_raw_parts(ptr, total_size));
        let _ = GlobalUnlock(hmem);
        result
    }
}

fn parse_dib_bytes(bytes: &[u8]) -> Option<CapturedFrame> {
    if bytes.len() < size_of::<BITMAPINFOHEADER>() {
        return None;
    }
    let header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const BITMAPINFOHEADER) };
    let width = header.biWidth;
    let height = header.biHeight.unsigned_abs() as usize;
    if width <= 0 || height == 0 || width > 16384 || height > 16384 {
        return None;
    }
    let width = width as usize;
    let bpp = header.biBitCount;
    if bpp != 24 && bpp != 32 {
        return None;
    }
    let top_down = header.biHeight < 0;

    let mut pixel_offset = header.biSize as usize;
    if header.biCompression == BI_BITFIELDS.0
        && header.biSize as usize == size_of::<BITMAPINFOHEADER>()
    {
        pixel_offset += 12;
    }
    if header.biCompression != BI_RGB.0 && header.biCompression != BI_BITFIELDS.0 {
        return None;
    }

    let src_stride = (width * bpp as usize).div_ceil(32) * 4;
    if pixel_offset + src_stride * height > bytes.len() {
        return None;
    }
    let pixels = &bytes[pixel_offset..];
    let mut bgra = vec![0u8; width * height * 4];
    // 32 位 DIB 的 alpha 字节常被留作 0 填充（即便 V5 头声明了 alpha mask 也可能像素 alpha 全 0）：
    // 只有实际存在非零 alpha 时才保留原 alpha（含全透明像素 alpha=0），否则按不透明处理。
    let keep_alpha = bpp == 32
        && (0..height).any(|y| {
            let row = &pixels[y * src_stride..y * src_stride + width * 4];
            row.as_chunks::<4>().0.iter().any(|px| px[3] != 0)
        });

    for y in 0..height {
        let src_row = if top_down { y } else { height - 1 - y };
        let src = &pixels[src_row * src_stride..src_row * src_stride + width * (bpp as usize / 8)];
        let dst = &mut bgra[y * width * 4..(y + 1) * width * 4];

        if bpp == 32 {
            for (s, d) in src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                let a = if keep_alpha { s[3] } else { 255 };
                *d = [s[0], s[1], s[2], a];
            }
        } else {
            for (s, d) in src
                .as_chunks::<3>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                *d = [s[0], s[1], s[2], 255];
            }
        }
    }

    CapturedFrame::new(PhysicalRect::new(0, 0, width as u32, height as u32), bgra).ok()
}

fn set_clipboard_bytes(format: u32, data: &[u8]) -> Result<(), PlatformError> {
    unsafe {
        let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, data.len())
            .map_err(|e| PlatformError::Clipboard(format!("GlobalAlloc: {e}")))?;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            return Err(PlatformError::Clipboard("GlobalLock returned null".into()));
        }
        copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
        let _ = GlobalUnlock(hmem);

        // SetClipboardData 成功后内存所有权移交系统，仅失败时手动释放。
        if SetClipboardData(format, HANDLE(hmem.0)).is_err() {
            let _ = GlobalFree(hmem);
            return Err(PlatformError::Clipboard(format!(
                "SetClipboardData failed for format {format}"
            )));
        }
    }
    Ok(())
}

fn build_dibv5_bytes(frame: &CapturedFrame) -> Vec<u8> {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let stride = width * 4;
    let pixel_bytes = stride * height;

    let header = BITMAPV5HEADER {
        bV5Size: size_of::<BITMAPV5HEADER>() as u32,
        bV5Width: frame.width() as i32,
        bV5Height: frame.height() as i32,
        bV5Planes: 1,
        bV5BitCount: 32,
        bV5Compression: BI_BITFIELDS,
        bV5SizeImage: pixel_bytes as u32,
        bV5RedMask: 0x00FF_0000,
        bV5GreenMask: 0x0000_FF00,
        bV5BlueMask: 0x0000_00FF,
        bV5AlphaMask: 0xFF00_0000,
        bV5CSType: LCS_SRGB,
        bV5Intent: LCS_GM_IMAGES as u32,
        ..Default::default()
    };

    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const BITMAPV5HEADER as *const u8,
            size_of::<BITMAPV5HEADER>(),
        )
    };

    let mut out = Vec::with_capacity(header_bytes.len() + pixel_bytes);
    out.extend_from_slice(header_bytes);

    // 采用自底向上行序，确保老版本 Win32 程序正确解析 DIBV5 位图。
    for row in (0..height).rev() {
        let start = row * stride;
        for &[b, g, r, _] in frame.bgra[start..start + stride].as_chunks::<4>().0 {
            out.extend_from_slice(&[b, g, r, 255]);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::parse_dib_bytes;

    fn dib32(pixels: &[[u8; 4]]) -> Vec<u8> {
        let mut v = vec![0u8; 40];
        v[0..4].copy_from_slice(&40u32.to_le_bytes());
        v[4..8].copy_from_slice(&(pixels.len() as i32).to_le_bytes());
        v[8..12].copy_from_slice(&(-1i32).to_le_bytes()); // top-down
        v[12..14].copy_from_slice(&1u16.to_le_bytes());
        v[14..16].copy_from_slice(&32u16.to_le_bytes());
        for p in pixels {
            v.extend_from_slice(p);
        }
        v
    }

    #[test]
    fn transparent_dib_alpha_is_preserved_and_zero_padding_alpha_becomes_opaque() {
        let with_alpha = parse_dib_bytes(&dib32(&[[10, 20, 30, 0], [40, 50, 60, 128]])).unwrap();
        assert_eq!(with_alpha.bgra[3], 0);
        assert_eq!(with_alpha.bgra[7], 128);

        let padding_zero = parse_dib_bytes(&dib32(&[[10, 20, 30, 0], [40, 50, 60, 0]])).unwrap();
        assert_eq!(padding_zero.bgra[3], 255);
        assert_eq!(padding_zero.bgra[7], 255);
    }

    #[test]
    fn v5_alpha_mask_with_all_zero_pixels_alpha_treated_as_opaque() {
        let mut v = vec![0u8; 124];
        v[0..4].copy_from_slice(&124u32.to_le_bytes());
        v[4..8].copy_from_slice(&2i32.to_le_bytes());
        v[8..12].copy_from_slice(&(-1i32).to_le_bytes());
        v[12..14].copy_from_slice(&1u16.to_le_bytes());
        v[14..16].copy_from_slice(&32u16.to_le_bytes());
        v[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask 非零声明
        v.extend_from_slice(&[10, 20, 30, 0, 40, 50, 60, 0]);
        let parsed = parse_dib_bytes(&v).unwrap();
        assert_eq!(parsed.bgra[3], 255);
        assert_eq!(parsed.bgra[7], 255);
    }
}
