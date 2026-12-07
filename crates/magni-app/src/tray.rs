#[derive(Debug, Clone)]
pub enum TrayEvent {
    /// Global hotkey, tray left-click, or second-instance launch brought the window up.
    WindowShown,
    /// Second instance launched with `-q <query>` forwarded its query to the running window.
    SetQueryAndShow(String),
    ShowAbout,
    SyncAll,
    Quit,
}

#[cfg(windows)]
mod imp {
    use super::TrayEvent;
    use crate::i18n::Locale;
    use parking_lot::Mutex;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{
        BOOL, CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT,
        POINT, WPARAM,
    };
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        BI_BITFIELDS, BITMAPV5HEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
    };
    use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentProcessId};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey, VK_SPACE,
    };
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, AppendMenuW, BringWindowToTop, CreateIconIndirect,
        CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow,
        DispatchMessageW, EnumWindows, FindWindowW, GetCursorPos, GetForegroundWindow,
        GetMessageW, GetWindowTextW, GetWindowThreadProcessId, HICON, ICONINFO, IsIconic,
        IsWindowVisible, KillTimer, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetTimer,
        SetWindowPos, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
        TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_COMMAND, WM_CONTEXTMENU,
        WM_COPYDATA, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
        WM_TIMER, WM_USER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };

    const TRAY_ICON_SIZE: i32 = 32;
    const TRAY_UID: u32 = 0x4D47_4E49; // 'MGNI'
    const HOTKEY_ID: i32 = 1;
    const ANIM_TIMER_ID: usize = 101;
    const ANIM_INTERVAL_MS: u32 = 120;

    const WM_TRAY_ICON: u32 = WM_USER + 1;
    const WM_UPDATE_STATE: u32 = WM_USER + 2;
    const WM_SHUTDOWN_TRAY: u32 = WM_USER + 3;
    const WM_ACTIVATE_EXISTING: u32 = WM_USER + 4;

    const SINGLE_INSTANCE_MUTEX_NAME: &str = "Local\\MyMagni.SingleInstance.v1";
    const TRAY_WINDOW_CLASS: &str = "MyMagniTrayWindowClass";
    const TRAY_WINDOW_TITLE: &str = "MyMagniTrayHidden";
    const COPYDATA_QUERY_MAGIC: usize = 0x4D47_5152; // 'MGQR'

    /// Holds a Windows named mutex ensuring only one `mymagni` instance runs per user session.
    pub struct SingleInstanceGuard {
        handle: HANDLE,
    }

    impl SingleInstanceGuard {
        /// Try to acquire the default single-instance mutex.
        /// Returns `None` if another instance of MyMagni is already running.
        pub fn acquire() -> Option<Self> {
            Self::acquire_named(SINGLE_INSTANCE_MUTEX_NAME)
        }

        pub(crate) fn acquire_named(name: &str) -> Option<Self> {
            let wide = to_wide_null(name);
            unsafe {
                let handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
                if handle.is_null() {
                    tracing::warn!("CreateMutexW failed for single-instance guard");
                    return Some(Self {
                        handle: std::ptr::null_mut(),
                    });
                }
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    CloseHandle(handle);
                    return None;
                }
                Some(Self { handle })
            }
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }

    /// Bring the already-running MyMagni instance to the foreground (and optionally forward `-q`).
    pub fn activate_existing_instance(query: Option<&str>) {
        let class_wide = to_wide_null(TRAY_WINDOW_CLASS);
        let title_wide = to_wide_null(TRAY_WINDOW_TITLE);

        let mut tray_hwnd: HWND = std::ptr::null_mut();
        for _ in 0..10 {
            tray_hwnd = unsafe { FindWindowW(class_wide.as_ptr(), title_wide.as_ptr()) };
            if !tray_hwnd.is_null() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        if tray_hwnd.is_null() {
            return;
        }

        unsafe {
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(tray_hwnd, &mut pid);
            if pid != 0 {
                let _ = AllowSetForegroundWindow(pid);
            }

            if let Some(q) = query.filter(|s| !s.is_empty()) {
                let bytes = q.as_bytes();
                let cds = COPYDATASTRUCT {
                    dwData: COPYDATA_QUERY_MAGIC,
                    cbData: bytes.len().min(16 * 1024) as u32,
                    lpData: bytes.as_ptr() as *mut core::ffi::c_void,
                };
                SendMessageW(
                    tray_hwnd,
                    WM_COPYDATA,
                    0,
                    &cds as *const COPYDATASTRUCT as LPARAM,
                );
            } else {
                PostMessageW(tray_hwnd, WM_ACTIVATE_EXISTING, 0, 0);
            }
        }
    }

    const MENU_OPEN: usize = 1001;
    const MENU_STATUS: usize = 1002;
    const MENU_SYNC: usize = 1003;
    const MENU_ABOUT: usize = 1004;
    const MENU_QUIT: usize = 1005;

    const TRAY_IDLE_BGRA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tray_idle.bgra"));
    const TRAY_ANIM_BGRA: [&[u8]; 8] = [
        include_bytes!(concat!(env!("OUT_DIR"), "/tray_anim_0.bgra")),
        include_bytes!(concat!(env!("OUT_DIR"), "/tray_anim_1.bgra")),
        include_bytes!(concat!(env!("OUT_DIR"), "/tray_anim_2.bgra")),
        include_bytes!(concat!(env!("OUT_DIR"), "/tray_anim_3.bgra")),
        include_bytes!(concat!(env!("OUT_DIR"), "/tray_anim_4.bgra")),
        include_bytes!(concat!(env!("OUT_DIR"), "/tray_anim_5.bgra")),
        include_bytes!(concat!(env!("OUT_DIR"), "/tray_anim_6.bgra")),
        include_bytes!(concat!(env!("OUT_DIR"), "/tray_anim_7.bgra")),
    ];

    struct SharedState {
        indexing: bool,
        tooltip: String,
        hotkey_label: String,
        locale: Locale,
        evt_tx: Sender<TrayEvent>,
    }

    struct ThreadLocalTray {
        hwnd: HWND,
        idle_icon: HICON,
        anim_icons: [HICON; 8],
        anim_frame: usize,
        timer_active: bool,
        taskbar_created_msg: u32,
        shared: Arc<Mutex<SharedState>>,
    }

    static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
    static TRAY_PTR: AtomicUsize = AtomicUsize::new(0);

    #[derive(Clone)]
    pub struct TrayHandle {
        shared: Arc<Mutex<SharedState>>,
    }

    impl TrayHandle {
        pub fn spawn(locale: Locale) -> (Self, Receiver<TrayEvent>) {
            let (evt_tx, evt_rx) = mpsc::channel();
            let shared = Arc::new(Mutex::new(SharedState {
                indexing: false,
                tooltip: locale.tray_tooltip_ready("Alt+Space"),
                hotkey_label: "Alt+Space".into(),
                locale,
                evt_tx,
            }));

            let shared_bg = Arc::clone(&shared);
            let _ = std::thread::Builder::new()
                .name("magni-win32-tray".into())
                .spawn(move || run_tray_loop(shared_bg));

            (Self { shared }, evt_rx)
        }

        pub fn set_locale(&self, locale: Locale) {
            let mut st = self.shared.lock();
            st.locale = locale;
        }

        pub fn set_window_dark_mode(&self, is_dark: bool) -> bool {
            if let Some(hwnd) = find_app_hwnd() {
                let value: BOOL = if is_dark { 1 } else { 0 };
                unsafe {
                    let _ = DwmSetWindowAttribute(
                        hwnd,
                        DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                        &value as *const BOOL as *const core::ffi::c_void,
                        std::mem::size_of::<BOOL>() as u32,
                    );
                    SetWindowPos(
                        hwnd,
                        std::ptr::null_mut(),
                        0,
                        0,
                        0,
                        0,
                        SWP_FRAMECHANGED
                            | SWP_NOMOVE
                            | SWP_NOSIZE
                            | SWP_NOZORDER
                            | SWP_NOACTIVATE,
                    );
                }
                true
            } else {
                false
            }
        }

        pub fn hotkey_label(&self) -> String {
            self.shared.lock().hotkey_label.clone()
        }

        pub fn set_indexing(&self, active: bool, tooltip: String) {
            {
                let mut st = self.shared.lock();
                st.indexing = active;
                st.tooltip = tooltip;
            }
            let hwnd = TRAY_HWND.load(Ordering::Acquire) as HWND;
            if !hwnd.is_null() {
                unsafe {
                    PostMessageW(hwnd, WM_UPDATE_STATE, 0, 0);
                }
            }
        }

        pub fn set_idle_tooltip(&self, tooltip: String) {
            let is_indexing = {
                let mut st = self.shared.lock();
                if !st.indexing {
                    st.tooltip = tooltip;
                }
                st.indexing
            };
            if !is_indexing {
                let hwnd = TRAY_HWND.load(Ordering::Acquire) as HWND;
                if !hwnd.is_null() {
                    unsafe {
                        PostMessageW(hwnd, WM_UPDATE_STATE, 0, 0);
                    }
                }
            }
        }

        pub fn hide_app_window(&self) {
            if let Some(hwnd) = find_app_hwnd() {
                unsafe {
                    ShowWindow(hwnd, SW_HIDE);
                }
            }
        }

        pub fn shutdown(&self) {
            let hwnd = TRAY_HWND.load(Ordering::Acquire) as HWND;
            if !hwnd.is_null() {
                unsafe {
                    PostMessageW(hwnd, WM_SHUTDOWN_TRAY, 0, 0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn write_tip(dst: &mut [u16; 128], text: &str) {
        dst.fill(0);
        for (i, ch) in text.encode_utf16().take(127).enumerate() {
            dst[i] = ch;
        }
    }

    fn create_hicon_from_bgra(bgra: &[u8]) -> HICON {
        unsafe {
            let header = BITMAPV5HEADER {
                bV5Size: std::mem::size_of::<BITMAPV5HEADER>() as u32,
                bV5Width: TRAY_ICON_SIZE,
                bV5Height: -TRAY_ICON_SIZE, // top-down DIB
                bV5Planes: 1,
                bV5BitCount: 32,
                bV5Compression: BI_BITFIELDS,
                bV5SizeImage: bgra.len() as u32,
                bV5RedMask: 0x00FF_0000,
                bV5GreenMask: 0x0000_FF00,
                bV5BlueMask: 0x0000_00FF,
                bV5AlphaMask: 0xFF00_0000,
                ..std::mem::zeroed()
            };

            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let color_bmp = CreateDIBSection(
                std::ptr::null_mut(),
                &header as *const BITMAPV5HEADER as *const _,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            );
            if color_bmp.is_null() || bits.is_null() {
                return std::ptr::null_mut();
            }
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());

            let mask_bmp = CreateBitmap(TRAY_ICON_SIZE, TRAY_ICON_SIZE, 1, 1, std::ptr::null());
            let icon_info = ICONINFO {
                fIcon: 1,
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: mask_bmp,
                hbmColor: color_bmp,
            };
            let hicon = CreateIconIndirect(&icon_info);
            DeleteObject(color_bmp);
            if !mask_bmp.is_null() {
                DeleteObject(mask_bmp);
            }
            hicon
        }
    }

    fn find_app_hwnd() -> Option<HWND> {
        struct SearchCtx {
            pid: u32,
            tray_hwnd: HWND,
            found: HWND,
        }

        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            unsafe {
                let ctx = &mut *(lparam as *mut SearchCtx);
                if hwnd == ctx.tray_hwnd {
                    return 1;
                }
                let mut win_pid: u32 = 0;
                GetWindowThreadProcessId(hwnd, &mut win_pid);
                if win_pid != ctx.pid {
                    return 1;
                }
                let mut title_buf = [0u16; 128];
                let len = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
                if len > 0 {
                    let title = String::from_utf16_lossy(&title_buf[..len as usize]);
                    if title.starts_with("MyMagni") {
                        ctx.found = hwnd;
                        return 0; // stop enumerating
                    }
                }
                1
            }
        }

        let mut ctx = SearchCtx {
            pid: unsafe { GetCurrentProcessId() },
            tray_hwnd: TRAY_HWND.load(Ordering::Acquire) as HWND,
            found: std::ptr::null_mut(),
        };
        unsafe {
            EnumWindows(Some(enum_proc), &mut ctx as *mut SearchCtx as LPARAM);
        }
        if ctx.found.is_null() {
            None
        } else {
            Some(ctx.found)
        }
    }

    fn show_and_focus_hwnd(hwnd: HWND) {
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

    /// Toggle MyMagni window Spotlight-style:
    /// - If visible and currently focused -> hide to tray
    /// - Otherwise -> show, restore, and bring to front
    fn toggle_app_window() -> bool {
        let Some(hwnd) = find_app_hwnd() else {
            return false;
        };
        unsafe {
            let visible = IsWindowVisible(hwnd) != 0;
            let minimized = IsIconic(hwnd) != 0;
            let foreground = GetForegroundWindow() == hwnd;
            if visible && !minimized && foreground {
                ShowWindow(hwnd, SW_HIDE);
                false
            } else {
                show_and_focus_hwnd(hwnd);
                true
            }
        }
    }

    fn make_nid(hwnd: HWND, hicon: HICON, tip: &str) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_ICON;
        nid.hIcon = hicon;
        write_tip(&mut nid.szTip, tip);
        nid
    }

    fn sync_tray_visual(tl: &mut ThreadLocalTray, add: bool) {
        let (indexing, tooltip) = {
            let st = tl.shared.lock();
            (st.indexing, st.tooltip.clone())
        };

        unsafe {
            if indexing && !tl.timer_active {
                SetTimer(tl.hwnd, ANIM_TIMER_ID, ANIM_INTERVAL_MS, None);
                tl.timer_active = true;
            } else if !indexing && tl.timer_active {
                KillTimer(tl.hwnd, ANIM_TIMER_ID);
                tl.timer_active = false;
                tl.anim_frame = 0;
            }

            let icon = if indexing {
                tl.anim_icons[tl.anim_frame % tl.anim_icons.len()]
            } else {
                tl.idle_icon
            };
            let nid = make_nid(tl.hwnd, icon, &tooltip);
            let op = if add { NIM_ADD } else { NIM_MODIFY };
            Shell_NotifyIconW(op, &nid);
        }
    }

    fn show_context_menu(tl: &ThreadLocalTray) {
        let (indexing, hotkey_label, locale) = {
            let st = tl.shared.lock();
            (st.indexing, st.hotkey_label.clone(), st.locale)
        };
        let strings = locale.t();

        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }

            let open_label = to_wide_null(&locale.tray_open(&hotkey_label));
            let status_label = to_wide_null(if indexing {
                strings.tray_status_indexing
            } else {
                strings.tray_status_watching
            });
            let sync_label = to_wide_null(strings.tray_sync_all);
            let about_label = to_wide_null(strings.tray_about);
            let quit_label = to_wide_null(strings.tray_quit);

            AppendMenuW(menu, MF_STRING, MENU_OPEN, open_label.as_ptr());
            AppendMenuW(menu, MF_STRING | MF_GRAYED, MENU_STATUS, status_label.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, MENU_SYNC, sync_label.as_ptr());
            AppendMenuW(menu, MF_STRING, MENU_ABOUT, about_label.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, MENU_QUIT, quit_label.as_ptr());

            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            SetForegroundWindow(tl.hwnd);
            TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN,
                pt.x,
                pt.y,
                0,
                tl.hwnd,
                std::ptr::null(),
            );
            PostMessageW(tl.hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            let ptr = TRAY_PTR.load(Ordering::Acquire) as *mut ThreadLocalTray;
            if !ptr.is_null() {
                let tl = &mut *ptr;

                if msg == tl.taskbar_created_msg && tl.taskbar_created_msg != 0 {
                    sync_tray_visual(tl, true);
                    return 0;
                }

                match msg {
                    WM_HOTKEY if wparam == HOTKEY_ID as WPARAM => {
                        if toggle_app_window() {
                            let _ = tl.shared.lock().evt_tx.send(TrayEvent::WindowShown);
                        }
                        return 0;
                    }
                    WM_TRAY_ICON => {
                        let event = (lparam as u32) & 0xFFFF;
                        if event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK {
                            if toggle_app_window() {
                                let _ = tl.shared.lock().evt_tx.send(TrayEvent::WindowShown);
                            }
                        } else if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                            show_context_menu(tl);
                        }
                        return 0;
                    }
                    WM_COMMAND => {
                        let id = (wparam as usize) & 0xFFFF;
                        match id {
                            MENU_OPEN => {
                                if let Some(app_hwnd) = find_app_hwnd() {
                                    show_and_focus_hwnd(app_hwnd);
                                }
                                let _ = tl.shared.lock().evt_tx.send(TrayEvent::WindowShown);
                            }
                            MENU_SYNC => {
                                let _ = tl.shared.lock().evt_tx.send(TrayEvent::SyncAll);
                            }
                            MENU_ABOUT => {
                                if let Some(app_hwnd) = find_app_hwnd() {
                                    show_and_focus_hwnd(app_hwnd);
                                }
                                let _ = tl.shared.lock().evt_tx.send(TrayEvent::ShowAbout);
                            }
                            MENU_QUIT => {
                                let _ = tl.shared.lock().evt_tx.send(TrayEvent::Quit);
                            }
                            _ => {}
                        }
                        return 0;
                    }
                    WM_UPDATE_STATE => {
                        sync_tray_visual(tl, false);
                        return 0;
                    }
                    WM_ACTIVATE_EXISTING => {
                        if let Some(app_hwnd) = find_app_hwnd() {
                            show_and_focus_hwnd(app_hwnd);
                        }
                        let _ = tl.shared.lock().evt_tx.send(TrayEvent::WindowShown);
                        return 0;
                    }
                    WM_COPYDATA => {
                        if lparam != 0 {
                            let cds = &*(lparam as *const COPYDATASTRUCT);
                            if cds.dwData == COPYDATA_QUERY_MAGIC
                                && !cds.lpData.is_null()
                                && cds.cbData > 0
                                && cds.cbData <= 16 * 1024
                            {
                                let slice = std::slice::from_raw_parts(
                                    cds.lpData as *const u8,
                                    cds.cbData as usize,
                                );
                                if let Ok(query) = std::str::from_utf8(slice) {
                                    if let Some(app_hwnd) = find_app_hwnd() {
                                        show_and_focus_hwnd(app_hwnd);
                                    }
                                    let _ = tl
                                        .shared
                                        .lock()
                                        .evt_tx
                                        .send(TrayEvent::SetQueryAndShow(query.to_string()));
                                    return 1;
                                }
                            }
                        }
                        return 0;
                    }
                    WM_TIMER if wparam == ANIM_TIMER_ID => {
                        let (indexing, tooltip) = {
                            let st = tl.shared.lock();
                            (st.indexing, st.tooltip.clone())
                        };
                        if indexing {
                            tl.anim_frame = (tl.anim_frame + 1) % tl.anim_icons.len();
                            let nid = make_nid(tl.hwnd, tl.anim_icons[tl.anim_frame], &tooltip);
                            Shell_NotifyIconW(NIM_MODIFY, &nid);
                        } else {
                            sync_tray_visual(tl, false);
                        }
                        return 0;
                    }
                    WM_SHUTDOWN_TRAY => {
                        DestroyWindow(hwnd);
                        return 0;
                    }
                    WM_DESTROY => {
                        if tl.timer_active {
                            KillTimer(hwnd, ANIM_TIMER_ID);
                            tl.timer_active = false;
                        }
                        UnregisterHotKey(hwnd, HOTKEY_ID);
                        let nid = make_nid(hwnd, std::ptr::null_mut(), "");
                        Shell_NotifyIconW(NIM_DELETE, &nid);
                        PostQuitMessage(0);
                        return 0;
                    }
                    _ => {}
                }
            }

            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }

    fn run_tray_loop(shared: Arc<Mutex<SharedState>>) {
        unsafe {
            let hinstance = GetModuleHandleW(std::ptr::null());
            let class_name = to_wide_null(TRAY_WINDOW_CLASS);
            let wnd_title = to_wide_null(TRAY_WINDOW_TITLE);

            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinstance,
                lpszClassName: class_name.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                wnd_title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                tracing::warn!("failed to create MyMagni tray message window");
                return;
            }

            // Register global Spotlight hotkey: prefer Alt+Space, fall back to Ctrl+Alt+Space if taken.
            let hotkey_label = if RegisterHotKey(
                hwnd,
                HOTKEY_ID,
                MOD_ALT | MOD_NOREPEAT,
                VK_SPACE as u32,
            ) != 0
            {
                "Alt+Space".to_string()
            } else if RegisterHotKey(
                hwnd,
                HOTKEY_ID,
                MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                VK_SPACE as u32,
            ) != 0
            {
                "Ctrl+Alt+Space".to_string()
            } else {
                "Tray".to_string()
            };

            {
                let mut st = shared.lock();
                st.hotkey_label = hotkey_label.clone();
                if !st.indexing {
                    let loc = st.locale;
                    st.tooltip = loc.tray_tooltip_ready(&hotkey_label);
                }
            }

            let idle_icon = create_hicon_from_bgra(TRAY_IDLE_BGRA);
            let mut anim_icons = [std::ptr::null_mut(); 8];
            for (i, frame) in TRAY_ANIM_BGRA.iter().enumerate() {
                anim_icons[i] = create_hicon_from_bgra(frame);
            }

            let taskbar_msg_name = to_wide_null("TaskbarCreated");
            let taskbar_created_msg = RegisterWindowMessageW(taskbar_msg_name.as_ptr());

            let mut tl = Box::new(ThreadLocalTray {
                hwnd,
                idle_icon,
                anim_icons,
                anim_frame: 0,
                timer_active: false,
                taskbar_created_msg,
                shared,
            });

            TRAY_PTR.store(&mut *tl as *mut ThreadLocalTray as usize, Ordering::Release);
            TRAY_HWND.store(hwnd as isize, Ordering::Release);

            sync_tray_visual(&mut tl, true);

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            TRAY_HWND.store(0, Ordering::Release);
            TRAY_PTR.store(0, Ordering::Release);

            if !tl.idle_icon.is_null() {
                DestroyIcon(tl.idle_icon);
            }
            for icon in tl.anim_icons {
                if !icon.is_null() {
                    DestroyIcon(icon);
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::TrayEvent;
    use crate::i18n::Locale;
    use std::sync::mpsc::{self, Receiver};

    pub struct SingleInstanceGuard;

    impl SingleInstanceGuard {
        pub fn acquire() -> Option<Self> {
            Some(Self)
        }
    }

    pub fn activate_existing_instance(_query: Option<&str>) {}

    #[derive(Clone)]
    pub struct TrayHandle;

    impl TrayHandle {
        pub fn spawn(_locale: Locale) -> (Self, Receiver<TrayEvent>) {
            let (_tx, rx) = mpsc::channel();
            (Self, rx)
        }
        pub fn set_locale(&self, _locale: Locale) {}
        pub fn set_window_dark_mode(&self, _is_dark: bool) -> bool {
            true
        }
        pub fn hotkey_label(&self) -> String {
            "Alt+Space".into()
        }
        pub fn set_indexing(&self, _active: bool, _tooltip: String) {}
        pub fn set_idle_tooltip(&self, _tooltip: String) {}
        pub fn hide_app_window(&self) {}
        pub fn shutdown(&self) {}
    }
}

pub use imp::{SingleInstanceGuard, TrayHandle, activate_existing_instance};

#[cfg(all(test, windows))]
mod tests {
    use super::imp::SingleInstanceGuard;

    #[test]
    fn single_instance_guard_blocks_duplicate_until_dropped() {
        let name = format!(
            "Local\\MyMagni.TestSingleInstance.{}",
            std::process::id()
        );
        let first = SingleInstanceGuard::acquire_named(&name);
        assert!(first.is_some(), "first acquisition should succeed");

        let duplicate = SingleInstanceGuard::acquire_named(&name);
        assert!(
            duplicate.is_none(),
            "second acquisition while guard is held must be rejected"
        );

        drop(first);

        let after_drop = SingleInstanceGuard::acquire_named(&name);
        assert!(
            after_drop.is_some(),
            "acquisition after guard drop should succeed"
        );
    }
}
