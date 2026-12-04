use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{GENERIC_READ, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap, ID2D1BitmapBrush, ID2D1Factory, ID2D1HwndRenderTarget,
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_BRUSH_PROPERTIES,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES, D2D1_BRUSH_PROPERTIES,
    D2D1_ELLIPSE, D2D1_EXTEND_MODE_CLAMP, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_IMMEDIATELY,
    D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HBRUSH, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapFrameDecode,
    IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
    WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand, WICRect,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_SZ,
    REG_VALUE_TYPE,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics,
    PeekMessageW, RegisterClassW, SetWindowPos, TranslateMessage, HTTRANSPARENT, HWND_BOTTOM,
    MA_NOACTIVATE, MSG, PM_REMOVE, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, WINDOWPOS, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST,
    WM_WINDOWPOSCHANGING, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    WS_POPUP,
};
use windows_numerics::{Matrix3x2, Vector2};

use crate::wallpaper::apply_wallpaper;

const REVEAL_CLASS_NAME: PCWSTR = w!("NorenWallpaperRevealWnd");
const SETTLE_AFTER_APPLY_MS: u64 = 180;

static REGISTER_CLASS_ONCE: Once = Once::new();
static TRANSITION_GEN: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug)]
pub struct RevealOrigin {
    pub screen_x: f32,
    pub screen_y: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WallpaperFit {
    Fill,
    Fit,
    Stretch,
    Center,
    Tile,
}

/// Smooth cubic ease-out curve for an immediate, responsive circular reveal.
pub fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    1.0 - inv * inv * inv
}

/// Returns the Euclidean distance from `(origin_x, origin_y)` to the farthest corner
/// across all given monitor rectangles.
pub fn max_distance_to_rects(origin_x: f32, origin_y: f32, rects: &[RECT]) -> f32 {
    let mut max_d = 0.0f32;
    for rc in rects {
        let xs = [rc.left as f32, rc.right as f32];
        let ys = [rc.top as f32, rc.bottom as f32];
        for &x in &xs {
            for &y in &ys {
                let d = (x - origin_x).hypot(y - origin_y);
                if d > max_d {
                    max_d = d;
                }
            }
        }
    }
    max_d
}

/// Launches a hardware-accelerated circular reveal transition expanding outward from `origin`
/// across all monitors, then applies the real Windows desktop wallpaper while the overlay
/// holds full coverage so the handoff is seamless and flicker-free.
pub fn start_circular_reveal(path: PathBuf, origin: RevealOrigin, duration_ms: u32) {
    let gen = TRANSITION_GEN.fetch_add(1, Ordering::SeqCst).wrapping_add(1);

    thread::spawn(move || {
        if duration_ms == 0 {
            if TRANSITION_GEN.load(Ordering::Acquire) == gen {
                let _ = apply_wallpaper(&path);
            }
            return;
        }

        if let Err(_e) = run_reveal_on_thread(&path, origin, duration_ms, gen) {
            if TRANSITION_GEN.load(Ordering::Acquire) == gen {
                let _ = apply_wallpaper(&path);
            }
        }
    });
}

struct ComGuard(bool);
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct MonitorOverlay {
    hwnd: HWND,
    rect: RECT,
    local_origin_x: f32,
    local_origin_y: f32,
    rt: ID2D1HwndRenderTarget,
    _bitmap: ID2D1Bitmap,
    brush: ID2D1BitmapBrush,
}

impl Drop for MonitorOverlay {
    fn drop(&mut self) {
        if self.hwnd != HWND::default() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

fn run_reveal_on_thread(
    path: &Path,
    origin: RevealOrigin,
    duration_ms: u32,
    gen: u64,
) -> Result<(), String> {
    if TRANSITION_GEN.load(Ordering::Acquire) != gen {
        return Ok(());
    }

    let _com = ComGuard(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() });

    let monitors = enumerate_monitors();
    if monitors.is_empty() {
        return Err("no monitors found".to_string());
    }

    let wic_factory: IWICImagingFactory = unsafe {
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("WIC factory failed: {e}"))?
    };
    let d2d_factory: ID2D1Factory = unsafe {
        D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
            .map_err(|e| format!("D2D factory failed: {e}"))?
    };

    let (fit, bg_rgb) = read_desktop_wallpaper_fit();
    let frame = unsafe { open_wallpaper_frame(&wic_factory, path)? };

    if TRANSITION_GEN.load(Ordering::Acquire) != gen {
        return Ok(());
    }

    register_reveal_window_class();

    let mut overlays: Vec<MonitorOverlay> = Vec::with_capacity(monitors.len());
    for (idx, &rc) in monitors.iter().enumerate() {
        let w = (rc.right - rc.left).max(1) as u32;
        let h = (rc.bottom - rc.top).max(1) as u32;

        let pixels = unsafe { decode_wallpaper_for_monitor(&wic_factory, &frame, w, h, fit, bg_rgb)? };

        if TRANSITION_GEN.load(Ordering::Acquire) != gen {
            return Ok(());
        }

        let hwnd = unsafe { create_overlay_window(rc)? };
        let present = if idx == 0 {
            D2D1_PRESENT_OPTIONS_NONE
        } else {
            D2D1_PRESENT_OPTIONS_IMMEDIATELY
        };

        let rt = unsafe { create_render_target(&d2d_factory, hwnd, w, h, present)? };
        let (bitmap, brush) = unsafe { create_bitmap_and_brush(&rt, w, h, &pixels)? };

        // Paint an initial fully-transparent frame before showing to prevent any flash.
        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
            let _ = rt.EndDraw(None, None);
        }

        overlays.push(MonitorOverlay {
            hwnd,
            rect: rc,
            local_origin_x: origin.screen_x - rc.left as f32,
            local_origin_y: origin.screen_y - rc.top as f32,
            rt,
            _bitmap: bitmap,
            brush,
        });
    }

    if TRANSITION_GEN.load(Ordering::Acquire) != gen {
        return Ok(());
    }

    // Show all overlays at HWND_BOTTOM without activating or stealing focus.
    for ov in &overlays {
        unsafe {
            let _ = SetWindowPos(
                ov.hwnd,
                Some(HWND_BOTTOM),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    let max_radius = max_distance_to_rects(origin.screen_x, origin.screen_y, &monitors) + 8.0;
    let duration_secs = (duration_ms.max(1) as f32) / 1000.0;
    let start = Instant::now();

    loop {
        if TRANSITION_GEN.load(Ordering::Acquire) != gen {
            return Ok(());
        }
        pump_messages();

        let elapsed = start.elapsed().as_secs_f32();
        let t = (elapsed / duration_secs).clamp(0.0, 1.0);
        let radius = ease_out_cubic(t) * max_radius;

        for ov in &overlays {
            unsafe {
                ov.rt.BeginDraw();
                ov.rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                ov.rt.Clear(Some(&D2D1_COLOR_F {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.0,
                }));
                if t >= 1.0 {
                    let full = D2D_RECT_F {
                        left: 0.0,
                        top: 0.0,
                        right: (ov.rect.right - ov.rect.left) as f32,
                        bottom: (ov.rect.bottom - ov.rect.top) as f32,
                    };
                    ov.rt.FillRectangle(&full, &ov.brush);
                } else if radius > 0.5 {
                    let ellipse = D2D1_ELLIPSE {
                        point: Vector2 {
                            X: ov.local_origin_x,
                            Y: ov.local_origin_y,
                        },
                        radiusX: radius,
                        radiusY: radius,
                    };
                    ov.rt.FillEllipse(&ellipse, &ov.brush);
                }
                let _ = ov.rt.EndDraw(None, None);
            }
        }

        if t >= 1.0 {
            break;
        }
    }

    if TRANSITION_GEN.load(Ordering::Acquire) != gen {
        return Ok(());
    }

    // Apply the real Windows desktop wallpaper while our full-screen overlay covers the desktop.
    let apply_done = Arc::new(AtomicBool::new(false));
    let apply_done_bg = Arc::clone(&apply_done);
    let path_owned = path.to_path_buf();
    thread::spawn(move || {
        let _ = apply_wallpaper(&path_owned);
        apply_done_bg.store(true, Ordering::Release);
    });

    while !apply_done.load(Ordering::Acquire) {
        if TRANSITION_GEN.load(Ordering::Acquire) != gen {
            return Ok(());
        }
        pump_messages();
        thread::sleep(Duration::from_millis(10));
    }

    // Brief settle window so Explorer/DWM finishes repainting the real desktop wallpaper behind us.
    let settle_start = Instant::now();
    while settle_start.elapsed() < Duration::from_millis(SETTLE_AFTER_APPLY_MS) {
        if TRANSITION_GEN.load(Ordering::Acquire) != gen {
            return Ok(());
        }
        pump_messages();
        thread::sleep(Duration::from_millis(12));
    }

    drop(overlays);
    Ok(())
}

fn pump_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn register_reveal_window_class() {
    REGISTER_CLASS_ONCE.call_once(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(reveal_wnd_proc),
            hInstance: hinst.into(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: REVEAL_CLASS_NAME,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
    });
}

unsafe extern "system" fn reveal_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_WINDOWPOSCHANGING => {
            let wp = lparam.0 as *mut WINDOWPOS;
            if !wp.is_null() {
                (*wp).hwndInsertAfter = HWND_BOTTOM;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn create_overlay_window(rc: RECT) -> Result<HWND, String> {
    let hinst = GetModuleHandleW(None).unwrap_or_default();
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
        REVEAL_CLASS_NAME,
        w!("Noren Wallpaper Transition"),
        WS_POPUP,
        rc.left,
        rc.top,
        w,
        h,
        None,
        None,
        Some(hinst.into()),
        None,
    )
    .map_err(|e| format!("CreateWindowExW failed: {e}"))?;

    let corner: u32 = DWMWCP_DONOTROUND.0 as u32;
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        (&corner as *const u32).cast::<c_void>(),
        4,
    );
    let disable_transitions: u32 = 1;
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_TRANSITIONS_FORCEDISABLED,
        (&disable_transitions as *const u32).cast::<c_void>(),
        4,
    );
    let no_backdrop: u32 = 1; // DWMSBT_NONE
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_SYSTEMBACKDROP_TYPE,
        (&no_backdrop as *const u32).cast::<c_void>(),
        4,
    );
    let margins = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);

    Ok(hwnd)
}

unsafe fn create_render_target(
    factory: &ID2D1Factory,
    hwnd: HWND,
    width: u32,
    height: u32,
    present_options: windows::Win32::Graphics::Direct2D::D2D1_PRESENT_OPTIONS,
) -> Result<ID2D1HwndRenderTarget, String> {
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        ..Default::default()
    };
    let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
        hwnd,
        pixelSize: D2D_SIZE_U {
            width: width.max(1),
            height: height.max(1),
        },
        presentOptions: present_options,
    };
    factory
        .CreateHwndRenderTarget(&props, &hwnd_props)
        .map_err(|e| format!("CreateHwndRenderTarget failed: {e}"))
}

unsafe fn create_bitmap_and_brush(
    rt: &ID2D1HwndRenderTarget,
    width: u32,
    height: u32,
    pixels: &[u8],
) -> Result<(ID2D1Bitmap, ID2D1BitmapBrush), String> {
    let bmp_props = D2D1_BITMAP_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
    };
    let bitmap = rt
        .CreateBitmap(
            D2D_SIZE_U { width, height },
            Some(pixels.as_ptr().cast::<c_void>()),
            width * 4,
            &bmp_props,
        )
        .map_err(|e| format!("CreateBitmap failed: {e}"))?;

    let bb_props = D2D1_BITMAP_BRUSH_PROPERTIES {
        extendModeX: D2D1_EXTEND_MODE_CLAMP,
        extendModeY: D2D1_EXTEND_MODE_CLAMP,
        interpolationMode: D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
    };
    let brush_props = D2D1_BRUSH_PROPERTIES {
        opacity: 1.0,
        transform: Matrix3x2::identity(),
    };
    let brush = rt
        .CreateBitmapBrush(Some(&bitmap), Some(&bb_props), Some(&brush_props))
        .map_err(|e| format!("CreateBitmapBrush failed: {e}"))?;
    Ok((bitmap, brush))
}

fn enumerate_monitors() -> Vec<RECT> {
    let mut rects: Vec<RECT> = Vec::new();
    unsafe extern "system" fn enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let out = &mut *(data.0 as *mut Vec<RECT>);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            out.push(info.rcMonitor);
        }
        BOOL(1)
    }

    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_proc),
            LPARAM((&mut rects as *mut Vec<RECT>) as isize),
        );
    }

    if rects.is_empty() {
        let w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1);
        let h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1);
        rects.push(RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        });
    }
    rects
}

fn read_reg_string(subkey: PCWSTR, value_name: PCWSTR) -> Option<String> {
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey, Some(0), KEY_READ, &mut hkey).is_err() {
            return None;
        }
        let mut typ = REG_VALUE_TYPE(0);
        let mut buf = [0u16; 128];
        let mut byte_len = (buf.len() * 2) as u32;
        let ok = RegQueryValueExW(
            hkey,
            value_name,
            None,
            Some(&mut typ),
            Some(buf.as_mut_ptr().cast::<u8>()),
            Some(&mut byte_len),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        if !ok || typ != REG_SZ {
            return None;
        }
        let u16_len = (byte_len as usize / 2).min(buf.len());
        let nul = buf[..u16_len]
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(u16_len);
        Some(String::from_utf16_lossy(&buf[..nul]))
    }
}

fn read_desktop_wallpaper_fit() -> (WallpaperFit, (u8, u8, u8)) {
    let style = read_reg_string(w!("Control Panel\\Desktop"), w!("WallpaperStyle"))
        .unwrap_or_else(|| "10".to_string());
    let tile = read_reg_string(w!("Control Panel\\Desktop"), w!("TileWallpaper"))
        .unwrap_or_else(|| "0".to_string());

    let fit = if tile.trim() == "1" {
        WallpaperFit::Tile
    } else {
        match style.trim() {
            "2" => WallpaperFit::Stretch,
            "6" => WallpaperFit::Fit,
            "0" => WallpaperFit::Center,
            _ => WallpaperFit::Fill,
        }
    };

    let bg = read_reg_string(w!("Control Panel\\Colors"), w!("Background"))
        .and_then(|s| {
            let parts: Vec<u8> = s
                .split_whitespace()
                .filter_map(|p| p.parse::<u8>().ok())
                .collect();
            (parts.len() == 3).then_some((parts[0], parts[1], parts[2]))
        })
        .unwrap_or((0, 0, 0));

    (fit, bg)
}

unsafe fn open_wallpaper_frame(
    factory: &IWICImagingFactory,
    path: &Path,
) -> Result<IWICBitmapFrameDecode, String> {
    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let decoder = factory
        .CreateDecoderFromFilename(
            PCWSTR(wide.as_ptr()),
            None,
            GENERIC_READ,
            WICDecodeMetadataCacheOnDemand,
        )
        .map_err(|e| format!("WIC CreateDecoderFromFilename failed: {e}"))?;
    decoder
        .GetFrame(0)
        .map_err(|e| format!("WIC GetFrame failed: {e}"))
}

unsafe fn decode_wallpaper_for_monitor(
    factory: &IWICImagingFactory,
    frame: &IWICBitmapFrameDecode,
    mon_w: u32,
    mon_h: u32,
    fit: WallpaperFit,
    bg_rgb: (u8, u8, u8),
) -> Result<Vec<u8>, String> {
    let mut src_w = 0u32;
    let mut src_h = 0u32;
    frame
        .GetSize(&mut src_w, &mut src_h)
        .map_err(|e| format!("WIC GetSize failed: {e}"))?;
    if src_w == 0 || src_h == 0 {
        return Err("empty image".to_string());
    }

    match fit {
        WallpaperFit::Fill => {
            let scale = (mon_w as f32 / src_w as f32).max(mon_h as f32 / src_h as f32);
            let scaled_w = ((src_w as f32 * scale).round() as u32).max(mon_w);
            let scaled_h = ((src_h as f32 * scale).round() as u32).max(mon_h);
            let crop = WICRect {
                X: ((scaled_w - mon_w) / 2) as i32,
                Y: ((scaled_h - mon_h) / 2) as i32,
                Width: mon_w as i32,
                Height: mon_h as i32,
            };
            scale_and_copy_pbgra(factory, frame, scaled_w, scaled_h, crop)
        }
        WallpaperFit::Stretch => {
            let crop = WICRect {
                X: 0,
                Y: 0,
                Width: mon_w as i32,
                Height: mon_h as i32,
            };
            scale_and_copy_pbgra(factory, frame, mon_w, mon_h, crop)
        }
        WallpaperFit::Fit => {
            let scale = (mon_w as f32 / src_w as f32).min(mon_h as f32 / src_h as f32);
            let fit_w = ((src_w as f32 * scale).round() as u32).clamp(1, mon_w);
            let fit_h = ((src_h as f32 * scale).round() as u32).clamp(1, mon_h);
            let crop = WICRect {
                X: 0,
                Y: 0,
                Width: fit_w as i32,
                Height: fit_h as i32,
            };
            let img = scale_and_copy_pbgra(factory, frame, fit_w, fit_h, crop)?;
            let mut canvas = solid_bgra_canvas(mon_w, mon_h, bg_rgb);
            let off_x = (mon_w - fit_w) / 2;
            let off_y = (mon_h - fit_h) / 2;
            blit_pbgra(&mut canvas, mon_w, &img, fit_w, fit_h, off_x, off_y);
            Ok(canvas)
        }
        WallpaperFit::Center => {
            let crop_w = src_w.min(mon_w);
            let crop_h = src_h.min(mon_h);
            let crop = WICRect {
                X: ((src_w - crop_w) / 2) as i32,
                Y: ((src_h - crop_h) / 2) as i32,
                Width: crop_w as i32,
                Height: crop_h as i32,
            };
            let img = scale_and_copy_pbgra(factory, frame, src_w, src_h, crop)?;
            let mut canvas = solid_bgra_canvas(mon_w, mon_h, bg_rgb);
            let off_x = (mon_w - crop_w) / 2;
            let off_y = (mon_h - crop_h) / 2;
            blit_pbgra(&mut canvas, mon_w, &img, crop_w, crop_h, off_x, off_y);
            Ok(canvas)
        }
        WallpaperFit::Tile => {
            let crop = WICRect {
                X: 0,
                Y: 0,
                Width: src_w as i32,
                Height: src_h as i32,
            };
            let tile = scale_and_copy_pbgra(factory, frame, src_w, src_h, crop)?;
            let mut canvas = vec![0u8; (mon_w * mon_h * 4) as usize];
            for y in 0..mon_h {
                let sy = y % src_h;
                let dst_row = (y * mon_w * 4) as usize;
                let src_row = (sy * src_w * 4) as usize;
                let mut x = 0u32;
                while x < mon_w {
                    let copy_w = src_w.min(mon_w - x) as usize;
                    let d = dst_row + (x as usize) * 4;
                    canvas[d..d + copy_w * 4].copy_from_slice(&tile[src_row..src_row + copy_w * 4]);
                    x += copy_w as u32;
                }
            }
            Ok(canvas)
        }
    }
}

unsafe fn scale_and_copy_pbgra(
    factory: &IWICImagingFactory,
    frame: &IWICBitmapFrameDecode,
    scaled_w: u32,
    scaled_h: u32,
    crop: WICRect,
) -> Result<Vec<u8>, String> {
    let scaler = factory
        .CreateBitmapScaler()
        .map_err(|e| format!("WIC CreateBitmapScaler failed: {e}"))?;
    scaler
        .Initialize(frame, scaled_w, scaled_h, WICBitmapInterpolationModeFant)
        .map_err(|e| format!("WIC scaler Initialize failed: {e}"))?;

    let converter = factory
        .CreateFormatConverter()
        .map_err(|e| format!("WIC CreateFormatConverter failed: {e}"))?;
    converter
        .Initialize(
            &scaler,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .map_err(|e| format!("WIC converter Initialize failed: {e}"))?;

    let out_w = crop.Width.max(1) as u32;
    let out_h = crop.Height.max(1) as u32;
    let mut pixels = vec![0u8; (out_w * out_h * 4) as usize];
    converter
        .CopyPixels(&crop, out_w * 4, &mut pixels)
        .map_err(|e| format!("WIC CopyPixels failed: {e}"))?;
    Ok(pixels)
}

fn solid_bgra_canvas(w: u32, h: u32, rgb: (u8, u8, u8)) -> Vec<u8> {
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let px = [rgb.2, rgb.1, rgb.0, 255];
    for chunk in buf.chunks_exact_mut(4) {
        chunk.copy_from_slice(&px);
    }
    buf
}

fn blit_pbgra(
    dst: &mut [u8],
    dst_w: u32,
    src: &[u8],
    src_w: u32,
    src_h: u32,
    off_x: u32,
    off_y: u32,
) {
    let row_bytes = (src_w * 4) as usize;
    for y in 0..src_h {
        let src_off = (y * src_w * 4) as usize;
        let dst_off = (((off_y + y) * dst_w + off_x) * 4) as usize;
        dst[dst_off..dst_off + row_bytes].copy_from_slice(&src[src_off..src_off + row_bytes]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ease_out_cubic_bounds_and_monotonic() {
        assert_eq!(ease_out_cubic(-0.5), 0.0);
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert_eq!(ease_out_cubic(1.5), 1.0);
        let mid = ease_out_cubic(0.5);
        assert!((mid - 0.875).abs() < 1e-5);
        assert!(ease_out_cubic(0.25) < mid);
        assert!(mid < ease_out_cubic(0.75));
    }

    #[test]
    fn max_distance_covers_farthest_monitor_corner() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        // Launcher sits centered horizontally (960) and ~25% from top (270).
        let d = max_distance_to_rects(960.0, 270.0, &[mon]);
        let expected = (960.0f32).hypot(1080.0 - 270.0);
        assert!((d - expected).abs() < 1e-3);

        // Multi-monitor: second monitor to the right should increase max distance.
        let mon2 = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        let d2 = max_distance_to_rects(960.0, 270.0, &[mon, mon2]);
        let expected2 = (3840.0f32 - 960.0).hypot(1080.0 - 270.0);
        assert!((d2 - expected2).abs() < 1e-3);
    }
}
