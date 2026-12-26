//! 全屏截图收拢动画：落地缩略图分层窗口（自研实现，弹簧与时长参数见 motion.rs）。

use std::cell::RefCell;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::Once;
use std::time::Instant;

use rustpin_core::{CapturedFrame, PhysicalPoint, PhysicalRect};
use rustpin_motion::Animated;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC,
    DeleteObject, EndPaint, GetDC, ReleaseDC, SelectObject, SetStretchBltMode, StretchBlt,
    StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, COLORONCOLOR,
    DIB_RGB_COLORS, HALFTONE, HBITMAP, HDC, HGDIOBJ, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, KillTimer, RegisterClassW, SetTimer,
    ShowWindow, UpdateLayeredWindow, CS_HREDRAW, CS_VREDRAW, SW_SHOWNOACTIVATE, ULW_ALPHA,
    WM_ERASEBKGND, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_NCDESTROY, WM_PAINT, WM_TIMER, WM_USER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::floating_ui::{scale_for_point, track_mouse_leave, WM_MOUSELEAVE};
use crate::motion::{
    FLIGHT_CORNER_DP, FLIGHT_EXIT, FLIGHT_LAND, FLIGHT_MARGIN_DP, FLIGHT_STAY_MS,
    FLIGHT_THUMB_WIDTH_RATIO,
};

pub const WM_FULLSCREEN_EARLY_ACTION: u32 = WM_USER + 240;
pub const WM_FULLSCREEN_LAUNCH: u32 = WM_USER + 241;

const TIMER_FLIGHT_ANIM: usize = 1;
const TIMER_FLIGHT_STAY: usize = 2;
const FLIGHT_CLASS: PCWSTR = w!("RustPin.FullscreenFlightWindow");
static REGISTER_FLIGHT: Once = Once::new();

pub struct EarlyCopySave {
    pub frame: CapturedFrame,
    pub rect: PhysicalRect,
    pub is_save: bool,
}

pub struct FlightLaunch {
    pub frame: CapturedFrame,
    pub work_area: PhysicalRect,
}

struct HalfSource {
    dc: HDC,
    bmp: HBITMAP,
    prev: HGDIOBJ,
    w: i32,
    h: i32,
    pixels: Vec<u8>,
}

impl HalfSource {
    unsafe fn from_frame(frame: &CapturedFrame) -> Result<Self, windows::core::Error> {
        let fw = frame.width() as i32;
        let fh = frame.height() as i32;
        let hw = (fw / 2).max(1);
        let hh = (fh / 2).max(1);
        let screen_dc = GetDC(HWND::default());
        let full_dc = CreateCompatibleDC(screen_dc);
        let half_dc = CreateCompatibleDC(screen_dc);
        let mut full_bits = null_mut();
        let mut half_bits = null_mut();
        let full_bmp = CreateDIBSection(
            full_dc,
            &bmp_info(fw, fh),
            DIB_RGB_COLORS,
            &mut full_bits,
            None,
            0,
        )?;
        let half_bmp = CreateDIBSection(
            half_dc,
            &bmp_info(hw, hh),
            DIB_RGB_COLORS,
            &mut half_bits,
            None,
            0,
        )?;
        let full_prev = SelectObject(full_dc, full_bmp);
        let half_prev = SelectObject(half_dc, half_bmp);
        std::ptr::copy_nonoverlapping(frame.bgra.as_ptr(), full_bits as *mut u8, frame.bgra.len());
        SetStretchBltMode(half_dc, HALFTONE);
        let _ = StretchBlt(half_dc, 0, 0, hw, hh, full_dc, 0, 0, fw, fh, SRCCOPY);
        let half_slice =
            std::slice::from_raw_parts_mut(half_bits as *mut u8, hw as usize * hh as usize * 4);
        for px in half_slice.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        SelectObject(full_dc, full_prev);
        let _ = DeleteObject(full_bmp);
        let _ = DeleteDC(full_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        Ok(Self {
            dc: half_dc,
            bmp: half_bmp,
            prev: half_prev,
            w: hw,
            h: hh,
            pixels: half_slice.to_vec(),
        })
    }
}

impl Drop for HalfSource {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.prev);
            let _ = DeleteObject(self.bmp);
            let _ = DeleteDC(self.dc);
        }
    }
}

fn bmp_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

struct FlightCanvas {
    dc: HDC,
    bmp: HBITMAP,
    prev: HGDIOBJ,
    bits: *mut u8,
    stride_w: usize,
    stride_h: usize,
}

impl FlightCanvas {
    unsafe fn new(max_w: i32, max_h: i32) -> Result<Self, windows::core::Error> {
        let dc = CreateCompatibleDC(HDC::default());
        let mut bits = null_mut();
        let bmp = CreateDIBSection(
            dc,
            &bmp_info(max_w, max_h),
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )?;
        let prev = SelectObject(dc, bmp);
        Ok(Self {
            dc,
            bmp,
            prev,
            bits: bits as *mut u8,
            stride_w: max_w as usize,
            stride_h: max_h as usize,
        })
    }

    fn compose(&mut self, src: &HalfSource, p: FlightDrawParams) -> (i32, i32) {
        let m = p.margin_px.max(0) as usize;
        let win_w = (p.cur_w.max(1) + (m as i32) * 2) as usize;
        let win_h = (p.cur_h.max(1) + (m as i32) * 2) as usize;
        let draw_dc = self.dc;
        let dst =
            unsafe { std::slice::from_raw_parts_mut(self.bits, self.stride_w * self.stride_h * 4) };
        let sa = p.shadow_alpha;
        for py in 0..win_h {
            let row_off = py * self.stride_w * 4;
            let row = &mut dst[row_off..row_off + win_w * 4];
            if py < m || py >= m + p.cur_h.max(1) as usize {
                for px in row.as_chunks_mut::<4>().0 {
                    *px = [0, 0, 0, sa];
                }
            } else {
                for px in row[..m * 4].as_chunks_mut::<4>().0 {
                    *px = [0, 0, 0, sa];
                }
                for px in row[(m + p.cur_w.max(1) as usize) * 4..]
                    .as_chunks_mut::<4>()
                    .0
                {
                    *px = [0, 0, 0, sa];
                }
            }
        }

        unsafe {
            SetStretchBltMode(
                draw_dc,
                if p.final_quality {
                    HALFTONE
                } else {
                    COLORONCOLOR
                },
            );
            let _ = StretchBlt(
                draw_dc,
                m as i32,
                m as i32,
                p.cur_w.max(1),
                p.cur_h.max(1),
                src.dc,
                0,
                0,
                src.w,
                src.h,
                SRCCOPY,
            );
        }

        let outer_r = p.corner_radius.max(0.0) + m as f32;
        let cs = (outer_r.ceil() as i32).max(1).min(win_w.min(win_h) as i32);
        for py in 0..cs {
            for px in 0..cs {
                for (x, y, cx, cy) in [
                    (px, py, outer_r, outer_r),
                    (win_w as i32 - 1 - px, py, win_w as f32 - outer_r, outer_r),
                    (px, win_h as i32 - 1 - py, outer_r, win_h as f32 - outer_r),
                    (
                        win_w as i32 - 1 - px,
                        win_h as i32 - 1 - py,
                        win_w as f32 - outer_r,
                        win_h as f32 - outer_r,
                    ),
                ] {
                    apply_outer_corner(dst, self.stride_w, x, y, cx, cy, outer_r);
                }
            }
        }
        (win_w as i32, win_h as i32)
    }
}

impl Drop for FlightCanvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.prev);
            let _ = DeleteObject(self.bmp);
            let _ = DeleteDC(self.dc);
        }
    }
}

#[derive(Clone, Copy)]
struct FlightDrawParams {
    cur_w: i32,
    cur_h: i32,
    margin_px: i32,
    corner_radius: f32,
    shadow_alpha: u8,
    final_quality: bool,
}

fn apply_outer_corner(dst: &mut [u8], stride_w: usize, px: i32, py: i32, cx: f32, cy: f32, r: f32) {
    let dx = (px as f32 + 0.5 - cx).max(0.0);
    let dy = (py as f32 + 0.5 - cy).max(0.0);
    let dist = (dx * dx + dy * dy).sqrt() - r;
    let cov = (0.5 - dist).clamp(0.0, 1.0);
    if cov < 1.0 {
        let o = (py as usize * stride_w + px.max(0) as usize) * 4;
        for c in &mut dst[o..o + 4] {
            *c = (f32::from(*c) * cov).round() as u8;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlightPhase {
    Flying,
    Stay,
    Exit,
}

struct FlightWin {
    hwnd: HWND,
    full_frame: CapturedFrame,
    src: HalfSource,
    canvas: FlightCanvas,
    start_rect: PhysicalRect,
    target_rect: PhysicalRect,
    margin_px: i32,
    corner_px: f32,
    x_sp: Animated,
    y_sp: Animated,
    w_sp: Animated,
    h_sp: Animated,
    r_sp: Animated,
    phase: FlightPhase,
    start: Instant,
    stay_remaining_ms: u32,
    stay_started: Instant,
    exit_start: Instant,
    exit_x: Animated,
    exit_alpha: Animated,
    last_win_w: i32,
    last_win_h: i32,
    hovered: bool,
    tracking: bool,
    time_period: bool,
}

impl FlightWin {
    unsafe fn upload_pixels(&self, win_x: i32, win_y: i32, alpha: u8) {
        let screen_dc = GetDC(HWND::default());
        let dst_pos = POINT { x: win_x, y: win_y };
        let win_size = SIZE {
            cx: self.last_win_w,
            cy: self.last_win_h,
        };
        let src_pt = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: 0x00,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: 0x01,
        };
        let _ = UpdateLayeredWindow(
            self.hwnd,
            screen_dc,
            Some(&dst_pos),
            Some(&win_size),
            self.canvas.dc,
            Some(&src_pt),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        let _ = ReleaseDC(HWND::default(), screen_dc);
    }

    unsafe fn draw_frame(&mut self, p: FlightDrawParams, win_x: i32, win_y: i32, alpha: u8) {
        let (ww, wh) = self.canvas.compose(&self.src, p);
        self.last_win_w = ww;
        self.last_win_h = wh;
        self.upload_pixels(win_x, win_y, alpha);
    }
}

impl Drop for FlightWin {
    fn drop(&mut self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_FLIGHT_ANIM);
            let _ = KillTimer(self.hwnd, TIMER_FLIGHT_STAY);
        }
        if self.time_period {
            unsafe { timeEndPeriod(1) };
        }
    }
}

thread_local! {
    static ACTIVE_FLIGHT: RefCell<Option<FlightWin>> = const { RefCell::new(None) };
}

fn destroy_flight(hwnd: HWND) {
    let old = ACTIVE_FLIGHT.with(|s| {
        let mut guard = s.borrow_mut();
        if guard.as_ref().is_some_and(|f| f.hwnd == hwnd) {
            guard.take()
        } else {
            None
        }
    });
    unsafe {
        let _ = KillTimer(hwnd, TIMER_FLIGHT_ANIM);
        let _ = KillTimer(hwnd, TIMER_FLIGHT_STAY);
        let _ = DestroyWindow(hwnd);
    }
    drop(old);
}

pub fn start_flight(
    frame: CapturedFrame,
    work_area: PhysicalRect,
) -> Result<(), windows::core::Error> {
    if let Some(old) = ACTIVE_FLIGHT.with(|s| s.borrow().as_ref().map(|f| f.hwnd)) {
        destroy_flight(old);
    }
    register_flight_class();
    let scale = scale_for_point(PhysicalPoint::new(work_area.x + 10, work_area.y + 10));
    let margin_px = (10.0 * scale).round() as i32;
    let thumb_margin = (FLIGHT_MARGIN_DP * scale).round() as i32;
    let corner_px = FLIGHT_CORNER_DP * scale;
    let start_rect = frame.bounds;
    let thumb_w = (start_rect.width as f32 * FLIGHT_THUMB_WIDTH_RATIO)
        .round()
        .max(32.0) as i32;
    let thumb_h = (start_rect.height as f32 * thumb_w as f32 / start_rect.width.max(1) as f32)
        .round()
        .max(20.0) as i32;
    let tx = work_area.right() - thumb_w - thumb_margin;
    let ty = work_area.bottom() - thumb_h - thumb_margin;
    let target_rect = PhysicalRect::new(tx, ty, thumb_w as u32, thumb_h as u32);

    let hinstance = unsafe { GetModuleHandleW(None)? };
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            FLIGHT_CLASS,
            w!("RustPin"),
            WS_POPUP,
            start_rect.x - margin_px,
            start_rect.y - margin_px,
            start_rect.width as i32 + margin_px * 2,
            start_rect.height as i32 + margin_px * 2,
            None,
            None,
            hinstance,
            None,
        )?
    };
    crate::floating_ui::exclude_window_from_capture(hwnd);
    let src = unsafe { HalfSource::from_frame(&frame)? };
    let canvas = unsafe {
        FlightCanvas::new(
            start_rect.width as i32 + margin_px * 2,
            start_rect.height as i32 + margin_px * 2,
        )?
    };
    let mut state = FlightWin {
        hwnd,
        full_frame: frame,
        src,
        canvas,
        start_rect,
        target_rect,
        margin_px,
        corner_px,
        x_sp: Animated::new(f64::from(start_rect.x), f64::from(tx), FLIGHT_LAND, 0.0),
        y_sp: Animated::new(f64::from(start_rect.y), f64::from(ty), FLIGHT_LAND, 0.0),
        w_sp: Animated::new(
            f64::from(start_rect.width),
            f64::from(thumb_w),
            FLIGHT_LAND,
            0.0,
        ),
        h_sp: Animated::new(
            f64::from(start_rect.height),
            f64::from(thumb_h),
            FLIGHT_LAND,
            0.0,
        ),
        r_sp: Animated::new(0.0, f64::from(corner_px), FLIGHT_LAND, 0.0),
        phase: FlightPhase::Flying,
        start: Instant::now(),
        stay_remaining_ms: FLIGHT_STAY_MS,
        stay_started: Instant::now(),
        exit_start: Instant::now(),
        exit_x: Animated::new(0.0, 0.0, FLIGHT_EXIT, 0.0),
        exit_alpha: Animated::new(1.0, 0.0, FLIGHT_EXIT, 0.0),
        last_win_w: start_rect.width as i32 + margin_px * 2,
        last_win_h: start_rect.height as i32 + margin_px * 2,
        hovered: false,
        tracking: false,
        time_period: false,
    };
    unsafe { timeBeginPeriod(1) };
    state.time_period = true;
    ACTIVE_FLIGHT.with(|s| *s.borrow_mut() = Some(state));
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(hwnd, TIMER_FLIGHT_ANIM, 8, None);
        step_flight(hwnd);
    }
    Ok(())
}

unsafe fn step_flight(hwnd: HWND) {
    ACTIVE_FLIGHT.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(st) = guard.as_mut().filter(|s| s.hwnd == hwnd) else {
            return;
        };
        match st.phase {
            FlightPhase::Flying => {
                let now = st.start.elapsed().as_secs_f64();
                let done = (st.w_sp.settled_with(now, 0.5, 3.0)
                    && st.h_sp.settled_with(now, 0.5, 3.0)
                    && st.x_sp.settled_with(now, 0.5, 3.0)
                    && st.y_sp.settled_with(now, 0.5, 3.0))
                    || now > 1.8;
                if done {
                    let (tw, th) = (st.target_rect.width as i32, st.target_rect.height as i32);
                    let p = FlightDrawParams {
                        cur_w: tw,
                        cur_h: th,
                        margin_px: st.margin_px,
                        corner_radius: st.corner_px,
                        shadow_alpha: 70,
                        final_quality: true,
                    };
                    st.draw_frame(
                        p,
                        st.target_rect.x - st.margin_px,
                        st.target_rect.y - st.margin_px,
                        255,
                    );
                    let _ = KillTimer(hwnd, TIMER_FLIGHT_ANIM);
                    st.phase = FlightPhase::Stay;
                    st.stay_remaining_ms = FLIGHT_STAY_MS;
                    st.stay_started = Instant::now();
                    SetTimer(hwnd, TIMER_FLIGHT_STAY, FLIGHT_STAY_MS, None);
                } else {
                    let cur_w = st.w_sp.value(now).round().max(4.0) as i32;
                    let cur_h = st.h_sp.value(now).round().max(4.0) as i32;
                    let denom = (st.start_rect.width as f32 - st.target_rect.width as f32).max(1.0);
                    let progress = (1.0 - (cur_w as f32 - st.target_rect.width as f32) / denom)
                        .clamp(0.0, 1.0);
                    let cx = st.x_sp.value(now).round() as i32;
                    let cy = st.y_sp.value(now).round() as i32;
                    let p = FlightDrawParams {
                        cur_w,
                        cur_h,
                        margin_px: st.margin_px,
                        corner_radius: st.r_sp.value(now) as f32,
                        shadow_alpha: (progress * 70.0) as u8,
                        final_quality: false,
                    };
                    st.draw_frame(p, cx - st.margin_px, cy - st.margin_px, 255);
                }
            }
            FlightPhase::Exit => {
                let now = st.exit_start.elapsed().as_secs_f64();
                if now > 1.4 || st.exit_x.settled_with(now, 0.5, 5.0) {
                    drop(guard.take());
                    drop(guard);
                    destroy_flight(hwnd);
                    return;
                }
                let off = st.exit_x.value(now).round() as i32;
                let a = (st.exit_alpha.value(now).clamp(0.0, 1.0) * 255.0).round() as u8;
                st.upload_pixels(
                    st.target_rect.x + off - st.margin_px,
                    st.target_rect.y - st.margin_px,
                    a,
                );
            }
            FlightPhase::Stay => {}
        }
    });
}

fn begin_exit(hwnd: HWND) {
    ACTIVE_FLIGHT.with(|slot| {
        if let Some(st) = slot.borrow_mut().as_mut().filter(|s| s.hwnd == hwnd) {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_FLIGHT_STAY);
            }
            let now = Instant::now();
            let slide = f64::from(st.target_rect.width as i32 + st.margin_px * 3);
            st.phase = FlightPhase::Exit;
            st.exit_start = now;
            st.exit_x = Animated::new(0.0, slide, FLIGHT_EXIT, 0.0);
            st.exit_alpha = Animated::new(1.0, 0.0, FLIGHT_EXIT, 0.0);
        }
    });
    unsafe {
        SetTimer(hwnd, TIMER_FLIGHT_ANIM, 8, None);
        step_flight(hwnd);
    }
}

fn register_flight_class() {
    REGISTER_FLIGHT.call_once(|| unsafe {
        if let Ok(hinstance) = GetModuleHandleW(None) {
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(flight_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: FLIGHT_CLASS,
                ..Default::default()
            };
            RegisterClassW(&wc);
        }
    });
}

unsafe extern "system" fn flight_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_FLIGHT_ANIM => {
            step_flight(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_FLIGHT_STAY => {
            begin_exit(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            ACTIVE_FLIGHT.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut().filter(|s| s.hwnd == hwnd) {
                    if !st.tracking {
                        track_mouse_leave(hwnd);
                        st.tracking = true;
                    }
                    if !st.hovered {
                        st.hovered = true;
                        if st.phase == FlightPhase::Stay {
                            let elapsed = st.stay_started.elapsed().as_millis() as u32;
                            st.stay_remaining_ms =
                                st.stay_remaining_ms.saturating_sub(elapsed).max(60);
                            unsafe {
                                let _ = KillTimer(hwnd, TIMER_FLIGHT_STAY);
                            }
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            ACTIVE_FLIGHT.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut().filter(|s| s.hwnd == hwnd) {
                    st.hovered = false;
                    st.tracking = false;
                    if st.phase == FlightPhase::Stay {
                        st.stay_started = Instant::now();
                        unsafe { SetTimer(hwnd, TIMER_FLIGHT_STAY, st.stay_remaining_ms, None) };
                    }
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let frame = ACTIVE_FLIGHT.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .filter(|s| s.hwnd == hwnd && s.phase == FlightPhase::Stay)
                    .map(|s| s.full_frame.clone())
            });
            if let Some(frame) = frame {
                let _ = crate::pin::spawn_pin_window(frame);
                destroy_flight(hwnd);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let _ = KillTimer(hwnd, TIMER_FLIGHT_ANIM);
            let _ = KillTimer(hwnd, TIMER_FLIGHT_STAY);
            ACTIVE_FLIGHT.with(|slot| {
                let _ = slot.borrow_mut().take();
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    #[ignore = "flight frame benchmark run explicitly"]
    fn fullscreen_flight_benchmark() {
        let bounds = PhysicalRect::new(0, 0, 3840, 2160);
        let mut pixels = vec![255u8; 3840 * 2160 * 4];
        for (i, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (i % 251) as u8;
            px[1] = (i % 239) as u8;
            px[2] = ((i / 4) % 233) as u8;
            px[3] = 255;
        }
        let frame = CapturedFrame::new(bounds, pixels).unwrap();
        unsafe {
            let t_build = Instant::now();
            let src = HalfSource::from_frame(&frame).unwrap();
            let half_build_ms = t_build.elapsed().as_secs_f64() * 1000.0;
            let mut canvas = FlightCanvas::new(3840 + 40, 2160 + 40).unwrap();
            let sdc0 = GetDC(HWND::default());
            let fdc = CreateCompatibleDC(sdc0);
            let mut fbits = null_mut();
            let fbmp = CreateDIBSection(
                fdc,
                &bmp_info(3840, 2160),
                DIB_RGB_COLORS,
                &mut fbits,
                None,
                0,
            )
            .unwrap();
            let fprev = SelectObject(fdc, fbmp);
            std::ptr::copy_nonoverlapping(frame.bgra.as_ptr(), fbits as *mut u8, frame.bgra.len());
            SetStretchBltMode(canvas.dc, COLORONCOLOR);
            let t_full = Instant::now();
            for _ in 0..20 {
                StretchBlt(
                    canvas.dc, 10, 10, 3840, 2160, fdc, 0, 0, 3840, 2160, SRCCOPY,
                );
            }
            let full11_ms = t_full.elapsed().as_secs_f64() * 1000.0 / 20.0;
            let tb = Instant::now();
            for _ in 0..20 {
                windows::Win32::Graphics::Gdi::BitBlt(
                    canvas.dc, 10, 10, 3840, 2160, fdc, 0, 0, SRCCOPY,
                );
            }
            let bitblt_ms = tb.elapsed().as_secs_f64() * 1000.0 / 20.0;
            println!("FULL_1TO1 StretchBlt COLORONCOLOR 3840x2160: {full11_ms:.3} ms, BitBlt {bitblt_ms:.3} ms");
            SelectObject(fdc, fprev);
            let _ = DeleteObject(fbmp);
            let _ = DeleteDC(fdc);
            let _ = ReleaseDC(HWND::default(), sdc0);
            let cases = [
                ("start_4k", 3840, 2160, false, 0.0f32, 0u8),
                ("mid_flight", 2100, 1181, false, 5.0, 35u8),
                ("landed_halftone", 691, 388, true, 15.0, 70u8),
            ];
            for (name, cw, ch, fq, rad, sa) in cases {
                let p = FlightDrawParams {
                    cur_w: cw,
                    cur_h: ch,
                    margin_px: 10,
                    corner_radius: rad,
                    shadow_alpha: sa,
                    final_quality: fq,
                };
                let _ = canvas.compose(&src, p);
                let iters = 20u32;
                let t0 = Instant::now();
                for _ in 0..iters {
                    let _ = canvas.compose(&src, p);
                }
                let avg = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;
                let bi = bmp_info(src.w, src.h);
                let td = Instant::now();
                for _ in 0..iters {
                    SetStretchBltMode(canvas.dc, COLORONCOLOR);
                    StretchDIBits(
                        canvas.dc,
                        10,
                        10,
                        cw,
                        ch,
                        0,
                        0,
                        src.w,
                        src.h,
                        Some(src.pixels.as_ptr() as *const _),
                        &bi,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                }
                let dibits_ms = td.elapsed().as_secs_f64() * 1000.0 / iters as f64;
                // DDB 源路径测试
                let sdc = GetDC(HWND::default());
                let ddb_dc = CreateCompatibleDC(sdc);
                let ddb = CreateCompatibleBitmap(sdc, src.w, src.h);
                let ddb_prev = SelectObject(ddb_dc, ddb);
                let _ = windows::Win32::Graphics::Gdi::BitBlt(
                    ddb_dc, 0, 0, src.w, src.h, src.dc, 0, 0, SRCCOPY,
                );
                SetStretchBltMode(canvas.dc, COLORONCOLOR);
                let td2 = Instant::now();
                for _ in 0..iters {
                    StretchBlt(
                        canvas.dc, 10, 10, cw, ch, ddb_dc, 0, 0, src.w, src.h, SRCCOPY,
                    );
                }
                let ddb_ms = td2.elapsed().as_secs_f64() * 1000.0 / iters as f64;
                SelectObject(ddb_dc, ddb_prev);
                let _ = windows::Win32::Graphics::Gdi::DeleteObject(ddb);
                let _ = windows::Win32::Graphics::Gdi::DeleteDC(ddb_dc);
                let _ = windows::Win32::Graphics::Gdi::ReleaseDC(HWND::default(), sdc);
                println!("FLIGHT_BENCH {name} {cw}x{ch}: avg {avg:.3} ms, DIBits {dibits_ms:.3} ms, DDB-src StretchBlt {ddb_ms:.3} ms");
                if name == "start_4k" {
                    assert!(avg < 8.0, "4K start flight frame too slow: {avg:.3} ms");
                    // 验证内框中心 alpha 不透明
                    let stride = canvas.stride_w;
                    let off =
                        ((p.cur_h / 2 + 10) as usize * stride + (p.cur_w / 2 + 10) as usize) * 4;
                    assert_eq!(*canvas.bits.add(off + 3), 255);
                }
            }
            drop(canvas);
            drop(src);
        }
    }
}
