//! A hidden top-level window owns the notification icon on the interactive desktop.
use crate::{Snapshot, dispatch, tick};
use anyhow::Result;
use std::{
    cell::Cell,
    io,
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::GetDoubleClickTime,
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
                NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, Shell_NotifyIconW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

const CALLBACK: u32 = WM_APP + 1;
const EVENT: u32 = WM_APP + 2;
const WAKE: u32 = WM_APP + 3;
const POLL: usize = 1;
const SINGLE_CLICK: usize = 2;

thread_local! {
    // Explorer broadcasts to top-level windows, excluding message-only windows.
    static TASKBAR_CREATED: u32 = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    static REINSTALL: Cell<bool> = const { Cell::new(false) };
}

/// Notify the desktop tray after publishing a request. No file names or
/// commands cross the window boundary. The polling timer covers startup races.
pub fn wake() {
    // SAFETY: FindWindowW borrows two static UTF-16 strings. PostMessageW
    // receives only a notification number and no pointers to process memory.
    unsafe {
        let hwnd = FindWindowW(w!("LANHub.Tray"), w!("LANHub"));
        if !hwnd.is_null() {
            PostMessageW(hwnd, WAKE, 0, 0);
        }
    }
}

/// Encode a bounded, NUL-terminated shell field without cutting a surrogate pair.
fn field<const N: usize>(text: &str) -> [u16; N] {
    let mut result = [0; N];
    let mut offset = 0;
    for ch in text.chars() {
        if ch == '\0' || offset + ch.len_utf16() >= N {
            break;
        }
        offset += ch.encode_utf16(&mut result[offset..]).len();
    }
    result
}

/// Keep actions outside the reentrant Win32 procedure, including while tracking menus.
unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: User32 supplies this live window and its synchronous message arguments.
    unsafe {
        if msg >= 0xc000 && TASKBAR_CREATED.with(|id| *id == msg) {
            REINSTALL.set(true);
            PostMessageW(hwnd, WM_NULL, 0, 0);
            return 0;
        }
        match msg {
            CALLBACK => {
                match lp as u32 {
                    WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONUP | NIN_BALLOONUSERCLICK => {
                        PostMessageW(hwnd, EVENT, 0, lp);
                    }
                    _ => {}
                }
                0
            }
            WM_CLOSE => {
                PostMessageW(hwnd, EVENT, 0, WM_CLOSE as LPARAM);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// Retain one owned file icon for the current state and any Explorer restart.
struct Icon(HICON);

impl Icon {
    /// Restrict resource names to known states, falling back to the base icon.
    fn load(state: &str) -> Self {
        let name = match state {
            "connected" | "stopped" | "waiting" | "disconnected" | "busy" => state,
            _ => "stopped",
        };
        for file in [format!("desktop/tray-{name}.ico"), "lanhub.ico".into()] {
            let path: Vec<_> = file.encode_utf16().chain([0]).collect();
            // SAFETY: path is terminated and lives through LoadImageW. LR_SHARED is absent.
            let icon = unsafe {
                LoadImageW(
                    null_mut(),
                    path.as_ptr(),
                    IMAGE_ICON,
                    GetSystemMetrics(SM_CXSMICON),
                    GetSystemMetrics(SM_CYSMICON),
                    LR_LOADFROMFILE,
                )
            };
            if !icon.is_null() {
                return Self(icon);
            }
        }
        Self(null_mut())
    }
}

impl Drop for Icon {
    /// Only file icons belong to us. Shared system handles are never stored here.
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DestroyIcon(self.0);
            }
        }
    }
}

/// Own the window, its timers, and the icon registration on one message thread.
struct Tray {
    hwnd: HWND,
    icon: Icon,
    present: bool,
}

impl Tray {
    /// Identify the same icon for add, modify, balloon and removal operations.
    fn identity(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        }
    }

    /// Explorer might not be running at logon. Retry failed registrations on the next tick.
    fn update(&mut self, snapshot: &Snapshot, changed: bool) {
        if self.present && !changed && snapshot.notification.is_none() {
            return;
        }
        let mut data = self.identity();
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = CALLBACK;
        data.szTip = field(&snapshot.title);
        // SAFETY: All fields use owned buffers and live handles. The shared fallback
        // remains owned by Windows for the lifetime of the process.
        unsafe {
            data.hIcon = if self.icon.0.is_null() {
                LoadIconW(null_mut(), IDI_APPLICATION)
            } else {
                self.icon.0
            };
            if let Some(text) = &snapshot.notification {
                data.uFlags |= NIF_INFO;
                data.dwInfoFlags = NIIF_INFO;
                data.szInfoTitle = field("LANHub");
                data.szInfo = field(text);
            }
            // A taskbar rebuild may preserve the old registration (e.g. a DPI
            // change), while restarting Explorer loses it completely.
            self.present =
                Shell_NotifyIconW(NIM_MODIFY, &data) != 0 || Shell_NotifyIconW(NIM_ADD, &data) != 0;
        }
    }

    /// Dispatch only a fixed action identifier. Dynamic status text is never a command.
    fn menu(&self, snapshot: &Snapshot) {
        let title = snapshot.title.replace('&', "&&");
        let checked = |value| if value { MF_CHECKED } else { MF_UNCHECKED };
        let entries = [
            ("打开 LANHub", "open", MF_STRING),
            ("", "", MF_SEPARATOR),
            (title.as_str(), "", MF_GRAYED),
            ("启用剪贴板同步", "toggle", checked(snapshot.enabled)),
            (
                "重新连接剪贴板",
                "reconnect",
                if snapshot.enabled {
                    MF_STRING
                } else {
                    MF_GRAYED
                },
            ),
            (
                "关闭键鼠共享",
                "inputStop",
                if std::path::Path::new("input-share.json").is_file() {
                    MF_STRING
                } else {
                    MF_GRAYED
                },
            ),
            ("", "", MF_SEPARATOR),
            ("发送文件…", "pick-files", MF_STRING),
            ("发送文件夹…", "pick-folder", MF_STRING),
            ("打开接收目录", "inbox", MF_STRING),
            ("传输任务", "tasks", MF_STRING),
            ("", "", MF_SEPARATOR),
            (
                "登录自动启动",
                "toggle-auto",
                if std::path::Path::new("portable.flag").is_file() {
                    MF_GRAYED
                } else {
                    checked(snapshot.auto)
                },
            ),
            ("", "", MF_SEPARATOR),
            ("退出 LANHub", "quit", MF_STRING),
        ];
        // SAFETY: AppendMenuW copies each string. The popup is destroyed before
        // dispatch and no pointer to Rust state crosses the nested menu loop.
        let selected = unsafe {
            let mut cursor = POINT::default();
            if GetCursorPos(&mut cursor) == 0 {
                return;
            }
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            for (index, (label, _, flags)) in entries.iter().enumerate() {
                let text: Vec<_> = label.encode_utf16().chain([0]).collect();
                AppendMenuW(menu, *flags, index + 1, text.as_ptr());
            }
            SetForegroundWindow(self.hwnd);
            let command = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                cursor.x,
                cursor.y,
                0,
                self.hwnd,
                null(),
            );
            // Ensure a click outside the menu dismisses it on subsequent opens.
            PostMessageW(self.hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            command as usize
        };
        if let Some((_, action, _)) = entries.get(selected.wrapping_sub(1))
            && !action.is_empty()
        {
            dispatch(action);
        }
    }
}

impl Drop for Tray {
    /// Destroying the hidden window also releases all remaining window timers.
    fn drop(&mut self) {
        // SAFETY: This thread owns hwnd and removes the icon before the window.
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &self.identity());
            DestroyWindow(self.hwnd);
        }
    }
}

/// Run once on the tray thread until the coordinator confirms shutdown.
/// Returns the Win32 error if window registration, timer setup or message retrieval fails.
pub fn run() -> Result<()> {
    // SAFETY: The class name is a static UTF-16 literal. The window has no
    // Rust state pointer, parent, menu, or visible styles.
    let hwnd = unsafe {
        let class = WNDCLASSW {
            hInstance: GetModuleHandleW(null()),
            lpszClassName: w!("LANHub.Tray"),
            lpfnWndProc: Some(window_proc),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        CreateWindowExW(
            0,
            class.lpszClassName,
            w!("LANHub"),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            class.hInstance,
            null(),
        )
    };
    if hwnd.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let mut view = tick();
    let mut tray = Tray {
        hwnd,
        icon: Icon::load(&view.state),
        present: false,
    };
    let mut pending_click = false;
    let mut msg = MSG::default();
    // SAFETY: The tray anchors hwnd through the entire message loop. GetMessageW
    // initializes msg before dispatch. No references are retained by User32.
    unsafe {
        if SetTimer(hwnd, POLL, 1500, None) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        tray.update(&view, true);
        while !view.quit {
            match GetMessageW(&mut msg, null_mut(), 0, 0) {
                -1 => return Err(io::Error::last_os_error().into()),
                0 => break,
                _ => {}
            }
            if REINSTALL.replace(false) {
                tray.present = false;
                view.notification = None;
                tray.update(&view, true);
            }
            match (msg.message, msg.wParam) {
                (WM_TIMER, POLL) | (WAKE, _) => {
                    let next = tick();
                    let changed = view.state != next.state || view.title != next.title;
                    if view.state != next.state {
                        tray.icon = Icon::load(&next.state);
                    }
                    tray.update(&next, changed);
                    view = next;
                }
                (WM_TIMER, SINGLE_CLICK) => {
                    KillTimer(hwnd, SINGLE_CLICK);
                    if std::mem::take(&mut pending_click) {
                        dispatch("open");
                    }
                }
                (EVENT, _) => match msg.lParam as u32 {
                    WM_LBUTTONDOWN => {
                        // A double-click replaces the second down message.
                        pending_click =
                            SetTimer(hwnd, SINGLE_CLICK, GetDoubleClickTime(), None) != 0;
                        if !pending_click {
                            dispatch("open");
                        }
                    }
                    WM_LBUTTONDBLCLK => {
                        pending_click = false;
                        KillTimer(hwnd, SINGLE_CLICK);
                        dispatch("inbox");
                    }
                    WM_RBUTTONUP => tray.menu(&view),
                    NIN_BALLOONUSERCLICK => dispatch("tasks"),
                    WM_CLOSE => dispatch("quit"),
                    _ => {}
                },
                _ => {
                    DispatchMessageW(&msg);
                }
            }
        }
    }
    Ok(())
}
