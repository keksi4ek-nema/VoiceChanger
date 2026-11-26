use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::icons::slot_accent_rgb;

#[derive(Debug, Clone)]
pub struct HudMessage {
    pub slot_number: usize,
    pub active: bool,
    pub title: String,
    pub wide: bool,
}

/// Управляет компактной всплывающей плашкой HUD (196×34 px, не забирает фокус, сквозная для кликов).
#[derive(Clone)]
pub struct HudController {
    tx: Sender<HudCommand>,
}

enum HudCommand {
    Show(HudMessage),
    Shutdown,
}

impl HudController {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<HudCommand>();
        #[cfg(windows)]
        {
            let _ = thread::Builder::new()
                .name("vc-hud-overlay".to_string())
                .spawn(move || win32_hud::run_hud_thread(rx));
        }
        #[cfg(not(windows))]
        {
            let _ = rx;
        }
        Self { tx }
    }

    pub fn show(&self, slot_number: usize, active: bool, title: impl Into<String>) {
        let _ = self.tx.send(HudCommand::Show(HudMessage {
            slot_number,
            active,
            title: title.into(),
            wide: false,
        }));
    }

    /// Показывает компактное уведомление (например, «Свёрнуто в панели управления»).
    pub fn show_notice(&self, title: impl Into<String>) {
        let _ = self.tx.send(HudCommand::Show(HudMessage {
            slot_number: 2,
            active: true,
            title: title.into(),
            wide: true,
        }));
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(HudCommand::Shutdown);
    }
}

#[cfg(windows)]
mod win32_hud {
    use super::*;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::OnceLock;

    const WS_POPUP: u32 = 0x8000_0000;
    const WS_EX_TOPMOST: u32 = 0x0000_0008;
    const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const WS_EX_LAYERED: u32 = 0x0008_0000;
    const WS_EX_NOACTIVATE: u32 = 0x0800_0000;

    const SW_HIDE: i32 = 0;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const LWA_ALPHA: u32 = 0x0000_0002;
    const WM_PAINT: u32 = 0x000F;
    const WM_ERASEBKGND: u32 = 0x0014;
    const SPI_GETWORKAREA: u32 = 0x0030;
    const TRANSPARENT_BK: i32 = 1;
    const DT_LEFT: u32 = 0x0000_0000;
    const DT_VCENTER: u32 = 0x0000_0004;
    const DT_SINGLELINE: u32 = 0x0000_0020;
    const DT_END_ELLIPSIS: u32 = 0x0000_8000;
    const CLEARTYPE_QUALITY: u8 = 5;
    const DEFAULT_CHARSET: u8 = 1;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const HWND_TOPMOST: isize = -1;

    const HUD_W_COMPACT: i32 = 190;
    const HUD_W_WIDE: i32 = 256;
    const HUD_H: i32 = 32;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    type WndProc = unsafe extern "system" fn(isize, u32, usize, isize) -> isize;

    #[repr(C)]
    struct WndClassExW {
        cb_size: u32,
        style: u32,
        lpfn_wnd_proc: WndProc,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: isize,
        h_icon: isize,
        h_cursor: isize,
        hbr_background: isize,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
        h_icon_sm: isize,
    }

    #[repr(C)]
    struct PaintStruct {
        hdc: isize,
        f_erase: i32,
        rc_paint: Rect,
        f_restore: i32,
        f_inc_update: i32,
        rgb_reserved: [u8; 32],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            hwnd_parent: isize,
            h_menu: isize,
            h_instance: isize,
            lp_param: *mut c_void,
        ) -> isize;
        fn DestroyWindow(hwnd: isize) -> i32;
        fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn ShowWindow(hwnd: isize, n_cmd_show: i32) -> i32;
        fn SetWindowPos(
            hwnd: isize,
            hwnd_insert_after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
        fn SetLayeredWindowAttributes(hwnd: isize, cr_key: u32, b_alpha: u8, dw_flags: u32) -> i32;
        fn InvalidateRect(hwnd: isize, lp_rect: *const Rect, b_erase: i32) -> i32;
        fn UpdateWindow(hwnd: isize) -> i32;
        fn BeginPaint(hwnd: isize, lp_paint: *mut PaintStruct) -> isize;
        fn EndPaint(hwnd: isize, lp_paint: *const PaintStruct) -> i32;
        fn FillRect(hdc: isize, lprc: *const Rect, hbr: isize) -> i32;
        fn DrawTextW(
            hdc: isize,
            lpch_text: *const u16,
            cch_text: i32,
            lprc: *mut Rect,
            format: u32,
        ) -> i32;
        fn SetWindowRgn(hwnd: isize, hrgn: isize, b_redraw: i32) -> i32;
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut c_void,
            f_win_ini: u32,
        ) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn CreateSolidBrush(color: u32) -> isize;
        fn CreateRoundRectRgn(x1: i32, y1: i32, x2: i32, y2: i32, w: i32, h: i32) -> isize;
        fn CreatePen(i_style: i32, c_width: i32, color: u32) -> isize;
        fn CreateFontW(
            c_height: i32,
            c_width: i32,
            c_escapement: i32,
            c_orientation: i32,
            c_weight: i32,
            b_italic: u32,
            b_underline: u32,
            b_strike_out: u32,
            i_char_set: u32,
            i_out_precision: u32,
            i_clip_precision: u32,
            i_quality: u32,
            i_pitch_and_family: u32,
            psz_face_name: *const u16,
        ) -> isize;
        fn SelectObject(hdc: isize, h: isize) -> isize;
        fn DeleteObject(ho: isize) -> i32;
        fn SetBkMode(hdc: isize, mode: i32) -> i32;
        fn SetTextColor(hdc: isize, color: u32) -> u32;
        fn RoundRect(
            hdc: isize,
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
            w: i32,
            h: i32,
        ) -> i32;
        fn Ellipse(hdc: isize, left: i32, top: i32, right: i32, bottom: i32) -> i32;
    }

    fn rgb(r: u8, g: u8, b: u8) -> u32 {
        (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn hud_state() -> &'static Arc<Mutex<HudMessage>> {
        static STATE: OnceLock<Arc<Mutex<HudMessage>>> = OnceLock::new();
        STATE.get_or_init(|| {
            Arc::new(Mutex::new(HudMessage {
                slot_number: 1,
                active: false,
                title: "Обычный голос".to_string(),
                wide: false,
            }))
        })
    }

    unsafe extern "system" fn hud_wnd_proc(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        match msg {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps = std::mem::zeroed::<PaintStruct>();
                let hdc = BeginPaint(hwnd, &mut ps);
                let data = hud_state().lock().unwrap_or_else(|e| e.into_inner()).clone();
                let [ar, ag, ab] = if data.active {
                    slot_accent_rgb(data.slot_number)
                } else {
                    [100, 116, 139]
                };

                let cur_w = if data.wide { HUD_W_WIDE } else { HUD_W_COMPACT };
                let bg_brush = CreateSolidBrush(rgb(20, 25, 38));
                let full_rect = Rect {
                    left: 0,
                    top: 0,
                    right: cur_w,
                    bottom: HUD_H,
                };
                FillRect(hdc, &full_rect, bg_brush);

                let border_pen = CreatePen(0, 1, rgb(ar, ag, ab));
                let old_pen = SelectObject(hdc, border_pen);
                let old_brush = SelectObject(hdc, bg_brush);
                RoundRect(hdc, 0, 0, cur_w - 1, HUD_H - 1, 14, 14);

                // Маленькая цветная точка-индикатор слева (10×10 px)
                let dot_brush = CreateSolidBrush(rgb(ar, ag, ab));
                let dot_pen = CreatePen(0, 1, rgb(ar, ag, ab));
                SelectObject(hdc, dot_pen);
                SelectObject(hdc, dot_brush);
                Ellipse(hdc, 11, 11, 20, 20);

                SetBkMode(hdc, TRANSPARENT_BK);
                let face = to_wide("Segoe UI");
                let font_title = CreateFontW(
                    -13,
                    0,
                    0,
                    0,
                    600,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET as u32,
                    0,
                    0,
                    CLEARTYPE_QUALITY as u32,
                    0,
                    face.as_ptr(),
                );
                let old_font = SelectObject(hdc, font_title);
                SetTextColor(
                    hdc,
                    if data.active {
                        rgb(241, 245, 249)
                    } else {
                        rgb(168, 180, 198)
                    },
                );

                let mut title_rc = Rect {
                    left: 30,
                    top: 0,
                    right: cur_w - 10,
                    bottom: HUD_H,
                };
                let title_w = to_wide(&data.title);
                DrawTextW(
                    hdc,
                    title_w.as_ptr(),
                    -1,
                    &mut title_rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );

                SelectObject(hdc, old_font);
                SelectObject(hdc, old_pen);
                SelectObject(hdc, old_brush);
                DeleteObject(font_title);
                DeleteObject(dot_pen);
                DeleteObject(dot_brush);
                DeleteObject(border_pen);
                DeleteObject(bg_brush);

                EndPaint(hwnd, &ps);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn run_hud_thread(rx: mpsc::Receiver<HudCommand>) {
        unsafe {
            let h_instance = GetModuleHandleW(ptr::null());
            let class_name = to_wide("VoIceChangeHudOverlayWnd");
            let wc = WndClassExW {
                cb_size: std::mem::size_of::<WndClassExW>() as u32,
                style: 0,
                lpfn_wnd_proc: hud_wnd_proc,
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance,
                h_icon: 0,
                h_cursor: 0,
                hbr_background: 0,
                lpsz_menu_name: ptr::null(),
                lpsz_class_name: class_name.as_ptr(),
                h_icon_sm: 0,
            };
            RegisterClassExW(&wc);

            let title = to_wide("VoIceChange HUD");
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT
                    | WS_EX_LAYERED,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                HUD_W_COMPACT,
                HUD_H,
                0,
                0,
                h_instance,
                ptr::null_mut(),
            );
            if hwnd == 0 {
                return;
            }

            let rgn = CreateRoundRectRgn(0, 0, HUD_W_COMPACT + 1, HUD_H + 1, 14, 14);
            SetWindowRgn(hwnd, rgn, 0);

            let mut visible = false;
            let mut shown_at = Instant::now();
            let mut hold_dur = Duration::from_millis(1250);
            let fade_dur = Duration::from_millis(260);

            loop {
                if !crate::win32::pump_thread_messages() {
                    break;
                }

                let mut should_exit = false;
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        HudCommand::Show(data) => {
                            let is_wide = data.wide;
                            let cur_w = if is_wide { HUD_W_WIDE } else { HUD_W_COMPACT };
                            hold_dur = if is_wide {
                                Duration::from_millis(1900)
                            } else {
                                Duration::from_millis(1250)
                            };
                            if let Ok(mut guard) = hud_state().lock() {
                                *guard = data;
                            }
                            let rgn = CreateRoundRectRgn(0, 0, cur_w + 1, HUD_H + 1, 14, 14);
                            SetWindowRgn(hwnd, rgn, 0);
                            let mut wa = Rect::default();
                            SystemParametersInfoW(
                                SPI_GETWORKAREA,
                                0,
                                &mut wa as *mut Rect as *mut c_void,
                                0,
                            );
                            let x = (wa.right - cur_w - 14).max(10);
                            let y = (wa.bottom - HUD_H - 12).max(10);
                            SetLayeredWindowAttributes(hwnd, 0, 238, LWA_ALPHA);
                            SetWindowPos(
                                hwnd,
                                HWND_TOPMOST,
                                x,
                                y,
                                cur_w,
                                HUD_H,
                                SWP_NOACTIVATE | SWP_SHOWWINDOW,
                            );
                            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                            InvalidateRect(hwnd, ptr::null(), 1);
                            UpdateWindow(hwnd);
                            visible = true;
                            shown_at = Instant::now();
                        }
                        HudCommand::Shutdown => {
                            should_exit = true;
                            break;
                        }
                    }
                }
                if should_exit {
                    break;
                }

                if visible {
                    let elapsed = shown_at.elapsed();
                    if elapsed >= hold_dur + fade_dur {
                        ShowWindow(hwnd, SW_HIDE);
                        visible = false;
                    } else if elapsed > hold_dur {
                        let frac = 1.0
                            - ((elapsed - hold_dur).as_secs_f32() / fade_dur.as_secs_f32())
                                .clamp(0.0, 1.0);
                        let alpha = (frac * 235.0).round() as u8;
                        SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA);
                    }
                }

                thread::sleep(Duration::from_millis(16));
            }

            DestroyWindow(hwnd);
        }
    }
}
