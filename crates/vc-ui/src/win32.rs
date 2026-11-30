#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::sync::{Mutex, OnceLock};

    pub const PM_REMOVE: u32 = 0x0001;
    pub const WM_QUIT: u32 = 0x0012;
    pub const WM_CLOSE: u32 = 0x0010;
    const WM_QUERYENDSESSION: u32 = 0x0011;
    const WM_ENDSESSION: u32 = 0x0016;
    pub const SW_HIDE: i32 = 0;
    pub const SW_SHOW: i32 = 5;
    pub const SW_RESTORE: i32 = 9;
    const SYNCHRONIZE: u32 = 0x0010_0000;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct Point {
        pub x: i32,
        pub y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    pub struct Msg {
        pub hwnd: isize,
        pub message: u32,
        pub wparam: usize,
        pub lparam: isize,
        pub time: u32,
        pub pt: Point,
    }

    type EnumWindowsProc = unsafe extern "system" fn(isize, isize) -> i32;
    type WndProc = unsafe extern "system" fn(isize, u32, usize, isize) -> isize;

    #[repr(C)]
    #[allow(dead_code)]
    struct WndClassW {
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
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcessId() -> u32;
        fn GetLastError() -> u32;
        fn CreateMutexW(
            lp_mutex_attributes: *mut c_void,
            b_initial_owner: i32,
            lp_name: *const u16,
        ) -> isize;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> isize;
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        fn CloseHandle(h_object: isize) -> i32;
        fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
    }

    #[link(name = "user32")]
    extern "system" {
        fn PeekMessageW(
            lp_msg: *mut Msg,
            hwnd: isize,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
            w_remove_msg: u32,
        ) -> i32;
        fn TranslateMessage(lp_msg: *const Msg) -> i32;
        fn DispatchMessageW(lp_msg: *const Msg) -> isize;
        fn EnumWindows(lp_enum_func: EnumWindowsProc, lparam: isize) -> i32;
        fn GetWindowThreadProcessId(hwnd: isize, lpdw_process_id: *mut u32) -> u32;
        fn GetWindowTextW(hwnd: isize, lp_string: *mut u16, n_max_count: i32) -> i32;
        fn GetClassNameW(hwnd: isize, lp_class_name: *mut u16, n_max_count: i32) -> i32;
        fn GetWindowRect(hwnd: isize, lp_rect: *mut Rect) -> i32;
        fn ShowWindow(hwnd: isize, n_cmd_show: i32) -> i32;
        fn ShowWindowAsync(hwnd: isize, n_cmd_show: i32) -> i32;
        fn IsIconic(hwnd: isize) -> i32;
        fn IsWindowVisible(hwnd: isize) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
        fn BringWindowToTop(hwnd: isize) -> i32;
        fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
        fn MessageBoxW(
            hwnd: isize,
            lp_text: *const u16,
            lp_caption: *const u16,
            u_type: u32,
        ) -> i32;
        fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: isize,
            h_menu: isize,
            h_instance: isize,
            lp_param: *mut c_void,
        ) -> isize;
        fn DestroyWindow(hwnd: isize) -> i32;
        fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
    }

    pub fn pump_thread_messages() -> bool {
        unsafe {
            let mut msg = std::mem::zeroed::<Msg>();
            while PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    return false;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        true
    }

    struct FindState {
        pid: u32,
        found_hwnd: isize,
        fallback_hwnd: isize,
    }

    unsafe extern "system" fn enum_proc(hwnd: isize, lparam: isize) -> i32 {
        let state = &mut *(lparam as *mut FindState);
        let mut win_pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut win_pid);
        if win_pid != state.pid {
            return 1;
        }

        let mut class_buf = [0u16; 128];
        let clen = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
        if clen > 0 {
            let cls = String::from_utf16_lossy(&class_buf[..clen as usize]);
            if cls == "VoIceChangeHudOverlayWnd" || cls == "VoIceChangeSessionEndWnd" {
                return 1;
            }
        }

        let mut rc = Rect::default();
        if GetWindowRect(hwnd, &mut rc) != 0 {
            let w = rc.right - rc.left;
            let h = rc.bottom - rc.top;
            if w < 300 || h < 200 {
                return 1;
            }
        }

        let mut title_buf = [0u16; 256];
        let tlen = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
        if tlen > 0 {
            let title = String::from_utf16_lossy(&title_buf[..tlen as usize]);
            if title.starts_with("VoIceChange") && title != "VoIceChange HUD" {
                state.found_hwnd = hwnd;
                return 0;
            }
        }

        if IsWindowVisible(hwnd) != 0 && state.fallback_hwnd == 0 {
            state.fallback_hwnd = hwnd;
        }
        1
    }

    /// Вызывать ТОЛЬКО с главного GUI-потока (иначе `GetWindowTextW` делает синхронный `WM_GETTEXT`).
    pub fn find_main_app_hwnd() -> isize {
        unsafe {
            let mut state = FindState {
                pid: GetCurrentProcessId(),
                found_hwnd: 0,
                fallback_hwnd: 0,
            };
            EnumWindows(enum_proc, (&mut state as *mut FindState as *mut c_void) as isize);
            if state.found_hwnd != 0 {
                state.found_hwnd
            } else {
                state.fallback_hwnd
            }
        }
    }

    pub fn hide_window(hwnd: isize) {
        if hwnd != 0 {
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
        }
    }

    /// Асинхронный показ окна из фонового потока трея (НИКОГДА не вызывает deadlock).
    pub fn show_window_async(hwnd: isize) {
        if hwnd != 0 {
            unsafe {
                let cmd = if IsIconic(hwnd) != 0 { SW_RESTORE } else { SW_SHOW };
                ShowWindowAsync(hwnd, cmd);
            }
        }
    }

    /// Выводит окно на передний план — вызывать с главного GUI-потока.
    pub fn focus_window_main_thread(hwnd: isize) {
        if hwnd != 0 {
            unsafe {
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                } else {
                    ShowWindow(hwnd, SW_SHOW);
                }
                BringWindowToTop(hwnd);
                SetForegroundWindow(hwnd);
            }
        }
    }

    pub fn is_window_visible(hwnd: isize) -> bool {
        if hwnd == 0 {
            return true;
        }
        unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 }
    }

    /// Асинхронно отправляет WM_CLOSE в очередь главного окна (никогда не блокирует поток трея).
    pub fn request_window_close(hwnd: isize) {
        if hwnd != 0 {
            unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }

    pub fn show_error_dialog(title: &str, message: &str) {
        let cap: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let txt: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
        const MB_OK_ICONERROR: u32 = 0x0000_0010;
        unsafe {
            MessageBoxW(0, txt.as_ptr(), cap.as_ptr(), MB_OK_ICONERROR);
        }
    }

    /// Занимает именованный мьютекс текущей сессии Windows. Возвращает `false`, если программа уже запущена.
    /// Дескриптор намеренно не закрывается: мьютекс освобождается вместе с завершением процесса.
    pub fn acquire_single_instance() -> bool {
        const ERROR_ALREADY_EXISTS: u32 = 183;
        let name: Vec<u16> = "Local\\VoIceChangeManager_SingleInstance"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let handle = CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr());
            if handle == 0 {
                // Не удалось создать мьютекс — не мешаем запуску.
                return true;
            }
            GetLastError() != ERROR_ALREADY_EXISTS
        }
    }

    pub fn wait_for_pid_exit(pid: u32, timeout_ms: u32) {
        unsafe {
            let handle = OpenProcess(SYNCHRONIZE, 0, pid);
            if handle != 0 {
                WaitForSingleObject(handle, timeout_ms);
                CloseHandle(handle);
            }
        }
    }

    type EndSessionFn = Box<dyn Fn() + Send + 'static>;
    static END_SESSION_CB: OnceLock<Mutex<Option<EndSessionFn>>> = OnceLock::new();

    unsafe extern "system" fn session_end_wnd_proc(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        match msg {
            WM_QUERYENDSESSION => {
                if let Some(lock) = END_SESSION_CB.get() {
                    if let Ok(guard) = lock.lock() {
                        if let Some(cb) = guard.as_ref() {
                            cb();
                        }
                    }
                }
                1
            }
            WM_ENDSESSION => {
                if wparam != 0 {
                    if let Some(lock) = END_SESSION_CB.get() {
                        if let Ok(guard) = lock.lock() {
                            if let Some(cb) = guard.as_ref() {
                                cb();
                            }
                        }
                    }
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    /// Скрытое системное окно для перехвата завершения сеанса Windows (`WM_QUERYENDSESSION`/`WM_ENDSESSION`),
    /// чтобы гарантированно вернуть микрофон до выключения или перезагрузки ПК.
    pub struct SessionEndGuard {
        hwnd: isize,
    }

    impl SessionEndGuard {
        pub fn install<F: Fn() + Send + 'static>(on_end_session: F) -> Self {
            let lock = END_SESSION_CB.get_or_init(|| Mutex::new(None));
            if let Ok(mut guard) = lock.lock() {
                *guard = Some(Box::new(on_end_session));
            }
            let class_name: Vec<u16> = "VoIceChangeSessionEndWnd\0".encode_utf16().collect();
            let title: Vec<u16> = "VoIceChangeSessionEnd\0".encode_utf16().collect();
            let hwnd = unsafe {
                let hinst = GetModuleHandleW(std::ptr::null());
                let wc = WndClassW {
                    style: 0,
                    lpfn_wnd_proc: session_end_wnd_proc,
                    cb_cls_extra: 0,
                    cb_wnd_extra: 0,
                    h_instance: hinst,
                    h_icon: 0,
                    h_cursor: 0,
                    hbr_background: 0,
                    lpsz_menu_name: std::ptr::null(),
                    lpsz_class_name: class_name.as_ptr(),
                };
                let _ = RegisterClassW(&wc);
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    hinst,
                    std::ptr::null_mut(),
                )
            };
            Self { hwnd }
        }
    }

    impl Drop for SessionEndGuard {
        fn drop(&mut self) {
            if self.hwnd != 0 {
                unsafe {
                    let _ = DestroyWindow(self.hwnd);
                }
                self.hwnd = 0;
            }
            if let Some(lock) = END_SESSION_CB.get() {
                if let Ok(mut guard) = lock.lock() {
                    *guard = None;
                }
            }
        }
    }
}

#[cfg(windows)]
pub use imp::{
    acquire_single_instance, find_main_app_hwnd, focus_window_main_thread, hide_window, is_window_visible,
    pump_thread_messages, request_window_close, show_error_dialog, show_window_async, wait_for_pid_exit,
    SessionEndGuard,
};

#[cfg(not(windows))]
pub fn pump_thread_messages() -> bool { true }
#[cfg(not(windows))]
pub fn find_main_app_hwnd() -> isize { 0 }
#[cfg(not(windows))]
pub fn hide_window(_hwnd: isize) {}
#[cfg(not(windows))]
pub fn show_window_async(_hwnd: isize) {}
#[cfg(not(windows))]
pub fn focus_window_main_thread(_hwnd: isize) {}
#[cfg(not(windows))]
pub fn is_window_visible(_hwnd: isize) -> bool { true }
#[cfg(not(windows))]
pub fn request_window_close(_hwnd: isize) {}
#[cfg(not(windows))]
pub fn show_error_dialog(_title: &str, _message: &str) {}
#[cfg(not(windows))]
pub fn wait_for_pid_exit(_pid: u32, _timeout_ms: u32) {}
#[cfg(not(windows))]
pub fn acquire_single_instance() -> bool { true }
#[cfg(not(windows))]
pub struct SessionEndGuard;
#[cfg(not(windows))]
impl SessionEndGuard {
    pub fn install<F: Fn() + Send + 'static>(_on_end_session: F) -> Self { Self }
}
