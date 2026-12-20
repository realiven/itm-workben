//! 联齐消防工作台 · 原生界面（Win32 + Direct2D + DirectWrite）。
//!
//! 视觉语言：墨黑导航 + 冷灰工作区 + 消防信号橙（ADR-0005）。
//! 数据来自 `itm-import` 产物；界面只读，编辑与同步在后续里程碑接入。

#![windows_subsystem = "windows"]
// Win32/Direct2D 全链路都是 FFI：窗口过程与绘制函数本身必须 unsafe。
#![allow(unsafe_op_in_unsafe_fn)]

mod a11y;
mod data;
mod gallery;
mod security;
mod sort;

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use data::{date_key, Dataset, InspectionRow, LedgerRow, Stats, TenantVisitRow};
use itm_docs::{
    write_ledger_docx, write_ledger_xlsx_6col, write_tenant_ledger_docx,
    write_tenant_ledger_xlsx, Ledger6Row, LedgerExportRow, TenantLedgerRow,
};
use itm_sync::blob::BlobStore;
use itm_sync::identity::DeviceIdentity;
use itm_sync::replica::{client_sync_with_photos, serve_once};
use itm_sync::transport::Connection;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Condvar, Mutex, OnceLock};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use itm_store::{
    InspectionEntry, LedgerEdit, ManualLedger, Store, TenantVisitEntry, restore_backup_zip,
    write_backup_zip,
};
use windows::Foundation::Numerics::Matrix3x2;
use windows::core::{w, HSTRING, Interface, IntoParam, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    BOOL, COLORREF, CloseHandle, GetLastError, SYSTEMTIME, ERROR_ALREADY_EXISTS, HWND, LPARAM,
    LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D_POINT_2F, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::UI::Accessibility::{IAccessible, LresultFromObject};
use windows::Win32::UI::Accessibility::{HIGHCONTRASTW, HCF_HIGHCONTRASTON};
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, OBJID_CLIENT, SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    WM_GETOBJECT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_ALIASED, D2D1CreateFactory, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, ID2D1DCRenderTarget, ID2D1Factory,
    ID2D1RenderTarget, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_WORD_WRAPPING_NO_WRAP,
    IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    ClientToScreen,
    BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawFocusRect, DrawTextW, EndPaint,
    FillRect, FrameRect, GetDC, GetMonitorInfoW, GetTextFaceW, IntersectClipRect, MonitorFromWindow,
    ReleaseDC, RestoreDC, RoundRect, SaveDC, MONITOR_DEFAULTTONEAREST, MONITORINFO, PS_SOLID, NULL_BRUSH,
    HDC, HGDIOBJ, InvalidateRect, ScreenToClient, SelectObject, SetBkColor, SetBkMode, SetTextColor, UpdateWindow,
    HBRUSH, HFONT, PAINTSTRUCT, DT_CENTER, DT_SINGLELINE, DT_VCENTER, TRANSPARENT,
    StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY, DT_END_ELLIPSIS,
    DT_LEFT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GetProcessHeap, HeapOptimizeResources, HeapSetInformation,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetCurrentThreadId, OpenProcess, SetProcessWorkingSetSize,
    WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE,
    TRACKMOUSEEVENT, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::Controls::{
    SetWindowTheme, DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED, ODT_BUTTON,
};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::{
    DragAcceptFiles, DragFinish, DragQueryFileW, HDROP,
    DefSubclassProc, SetWindowSubclass, ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE,
    NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, EnumChildWindows, EnumThreadWindows, FindWindowW, GetClassNameW, GetClientRect,
    GetCursorPos, KillTimer, RegisterWindowMessageW, SetTimer, WindowFromPoint,
    GetDlgCtrlID, GetDlgItem, GetLastActivePopup, GetMessageW, GetParent, GetWindowTextW,
    IsWindowVisible,
    IsZoomed,
    GetWindowRect, GetWindowLongPtrW, GWL_STYLE, IsDialogMessageW, IsWindow, LoadCursorW, LoadIconW,
    MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW, SendMessageW, SetForegroundWindow,
    SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER,
    SetWindowTextW, ShowWindow, TrackPopupMenu, TranslateMessage,
    BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_OWNERDRAW, BS_PUSHBUTTON, CW_USEDEFAULT, ES_AUTOHSCROLL,
    ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY, ES_WANTRETURN, WS_VSCROLL, HMENU, HTCLIENT,
    LBS_NOTIFY, LBS_MULTIPLESEL, LB_SETSEL, LB_GETSEL, LBN_SELCHANGE, LB_ADDSTRING, LB_GETCURSEL, LB_RESETCONTENT, LB_SETCURSEL,
    LB_DELETESTRING, LB_INSERTSTRING,
    CBS_DROPDOWNLIST, CBS_DROPDOWN, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CB_GETLBTEXT,
    CB_GETLBTEXTLEN, CB_RESETCONTENT,
    CS_DBLCLKS, WM_LBUTTONDBLCLK,
    HWND_MESSAGE,
    IDC_ARROW, IDC_HAND,
    IDCANCEL, IDI_APPLICATION, IDNO, IDOK, IDYES, MB_DEFBUTTON1, MB_DEFBUTTON2, MB_ICONERROR,
    MB_ICONINFORMATION, MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_OKCANCEL, MB_YESNO,
    MB_YESNOCANCEL, MF_SEPARATOR,
    MESSAGEBOX_RESULT, MESSAGEBOX_STYLE,
    MF_STRING, MF_CHECKED,
    MSG, SW_HIDE, SW_RESTORE, SW_SHOWMAXIMIZED,
    SW_SHOW, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, TPM_RIGHTBUTTON, TPM_RETURNCMD, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE,
    WM_COMMAND, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP,
    HICON, LoadImageW, SetCursor, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE,
    WM_CTLCOLORBTN, WM_CTLCOLORDLG, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_DRAWITEM, WM_GETFONT,
    WM_KEYDOWN,
    WM_GETTEXT, WM_GETTEXTLENGTH, WM_MOUSEMOVE, WM_TIMER,
    WM_MOUSEWHEEL, WM_NULL, WM_PAINT, WM_QUERYENDSESSION, WM_RBUTTONUP, WM_SETICON,
    WM_SETTINGCHANGE,
    WM_SETFONT, WM_SETCURSOR, WM_SIZE, WNDCLASSW, WS_CAPTION,
    MINMAXINFO, WM_GETMINMAXINFO, WS_CHILD, WS_CLIPCHILDREN, WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME,
    WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE,
};

// ---------- 设计令牌：语义调色板（浅色 / 深色） ----------
type Rgb = (f32, f32, f32);

#[derive(Clone, Copy)]
struct Theme {
    bg: Rgb,
    surface: Rgb,
    surface_alt: Rgb,
    sidebar: Rgb,
    sidebar_hover: Rgb,
    sidebar_active: Rgb,
    sidebar_text: Rgb,
    sidebar_muted: Rgb,
    sidebar_card: Rgb,
    sidebar_divider: Rgb,
    sidebar_text_bright: Rgb,
    sidebar_strong_text: Rgb,
    text: Rgb,
    muted: Rgb,
    subtle: Rgb,
    border: Rgb,
    border_soft: Rgb,
    accent: Rgb,
    accent_dark: Rgb,
    accent_soft: Rgb,
    accent_ink: Rgb,
    success: Rgb,
    success_bg: Rgb,
    danger: Rgb,
    danger_bg: Rgb,
    warn_bg: Rgb,
    warn: Rgb,
    table_head: Rgb,
    table_row_hover: Rgb,
    blue: Rgb,
    blue_bg: Rgb,
    scrollbar: Rgb,
    white: Rgb,
}

impl Theme {
    fn light() -> Self {
        Self {
            bg: (0.957, 0.961, 0.969),
            surface: (1.0, 1.0, 1.0),
            surface_alt: (0.973, 0.978, 0.984),
            sidebar: (0.949, 0.957, 0.965),
            sidebar_hover: (0.925, 0.937, 0.949),
            sidebar_active: (0.894, 0.910, 0.929),
            sidebar_text: (0.290, 0.333, 0.388),
            sidebar_muted: (0.392, 0.427, 0.478),
            sidebar_card: (0.933, 0.945, 0.957),
            sidebar_divider: (0.855, 0.878, 0.902),
            sidebar_text_bright: (0.180, 0.220, 0.267),
            sidebar_strong_text: (0.086, 0.098, 0.118),
            text: (0.086, 0.098, 0.118),
            muted: (0.392, 0.427, 0.478),
            subtle: (0.440, 0.470, 0.520),
            border: (0.898, 0.910, 0.925),
            border_soft: (0.933, 0.941, 0.953),
            accent: (0.820, 0.240, 0.130),
            accent_dark: (0.720, 0.190, 0.100),
            accent_soft: (0.996, 0.941, 0.925),
            accent_ink: (0.700, 0.190, 0.090),
            success: (0.071, 0.502, 0.361),
            success_bg: (0.906, 0.965, 0.941),
            danger: (0.780, 0.235, 0.157),
            danger_bg: (0.992, 0.929, 0.914),
            warn_bg: (0.996, 0.953, 0.886),
            warn: (0.620, 0.320, 0.000),
            table_head: (0.969, 0.976, 0.984),
            table_row_hover: (0.914, 0.933, 0.953),
            blue: (0.235, 0.396, 0.855),
            blue_bg: (0.925, 0.945, 0.992),
            scrollbar: (0.700, 0.730, 0.770),
            white: (1.0, 1.0, 1.0),
        }
    }

    fn dark() -> Self {
        Self {
            bg: (0.063, 0.075, 0.090),
            surface: (0.098, 0.114, 0.137),
            surface_alt: (0.125, 0.145, 0.173),
            sidebar: (0.043, 0.051, 0.063),
            sidebar_hover: (0.090, 0.106, 0.129),
            sidebar_active: (0.141, 0.165, 0.196),
            sidebar_text: (0.608, 0.643, 0.686),
            sidebar_muted: (0.560, 0.600, 0.650),
            sidebar_card: (0.071, 0.082, 0.098),
            sidebar_divider: (0.145, 0.169, 0.200),
            sidebar_text_bright: (0.863, 0.886, 0.918),
            sidebar_strong_text: (0.961, 0.969, 0.980),
            text: (0.902, 0.914, 0.929),
            muted: (0.635, 0.671, 0.714),
            subtle: (0.520, 0.560, 0.610),
            border: (0.260, 0.290, 0.320),
            border_soft: (0.137, 0.157, 0.180),
            accent: (0.800, 0.300, 0.190),
            accent_dark: (0.680, 0.220, 0.130),
            accent_soft: (0.227, 0.129, 0.102),
            accent_ink: (1.000, 0.680, 0.540),
            success: (0.227, 0.796, 0.573),
            success_bg: (0.078, 0.200, 0.165),
            danger: (0.941, 0.443, 0.361),
            danger_bg: (0.227, 0.118, 0.102),
            warn_bg: (0.227, 0.165, 0.071),
            warn: (0.898, 0.639, 0.231),
            table_head: (0.125, 0.145, 0.173),
            table_row_hover: (0.165, 0.196, 0.231),
            blue: (0.482, 0.612, 1.0),
            blue_bg: (0.106, 0.145, 0.251),
            scrollbar: (0.290, 0.325, 0.376),
            white: (1.0, 1.0, 1.0),
        }
    }

    fn high_contrast() -> Self {
        Self {
            bg: (0.0, 0.0, 0.0),
            surface: (0.0, 0.0, 0.0),
            surface_alt: (0.08, 0.08, 0.08),
            sidebar: (0.0, 0.0, 0.0),
            sidebar_hover: (0.16, 0.16, 0.16),
            sidebar_active: (0.24, 0.24, 0.24),
            sidebar_text: (1.0, 1.0, 1.0),
            sidebar_muted: (0.92, 0.92, 0.92),
            sidebar_card: (0.0, 0.0, 0.0),
            sidebar_divider: (1.0, 1.0, 1.0),
            sidebar_text_bright: (1.0, 1.0, 1.0),
            sidebar_strong_text: (1.0, 0.92, 0.2),
            text: (1.0, 1.0, 1.0),
            muted: (0.92, 0.92, 0.92),
            subtle: (0.82, 0.82, 0.82),
            border: (1.0, 1.0, 1.0),
            border_soft: (0.62, 0.62, 0.62),
            accent: (1.0, 0.88, 0.1),
            accent_dark: (1.0, 0.78, 0.0),
            accent_soft: (0.18, 0.16, 0.0),
            accent_ink: (1.0, 0.9, 0.25),
            success: (0.35, 1.0, 0.55),
            success_bg: (0.0, 0.12, 0.05),
            danger: (1.0, 0.45, 0.45),
            danger_bg: (0.18, 0.0, 0.0),
            warn_bg: (0.18, 0.14, 0.0),
            warn: (1.0, 0.85, 0.2),
            table_head: (0.14, 0.14, 0.14),
            table_row_hover: (0.22, 0.22, 0.34),
            blue: (0.45, 0.85, 1.0),
            blue_bg: (0.0, 0.1, 0.16),
            scrollbar: (1.0, 1.0, 1.0),
            white: (0.0, 0.0, 0.0),
        }
    }

    fn is_dark(&self) -> bool {
        self.bg.0 < 0.5
    }
}

fn system_high_contrast() -> bool {
    let mut hc = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        dwFlags: HIGHCONTRASTW_FLAGS(0),
        lpszDefaultScheme: windows::core::PWSTR::null(),
    };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cbSize,
            Some(&mut hc as *mut _ as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    ok.is_ok() && (hc.dwFlags.0 & HCF_HIGHCONTRASTON.0) != 0
}

use windows::Win32::UI::Accessibility::HIGHCONTRASTW_FLAGS;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThemeMode {
    System,
    Light,
    Dark,
}

thread_local! {
    static PALETTE: RefCell<Theme> = RefCell::new(Theme::light());
}

fn palette() -> Theme {
    PALETTE.with(|slot| *slot.borrow())
}

fn set_palette(mode: ThemeMode) {
    let theme = if system_high_contrast() {
        Theme::high_contrast()
    } else {
        match mode {
            ThemeMode::Light => Theme::light(),
            ThemeMode::Dark => Theme::dark(),
            ThemeMode::System => {
                if system_prefers_light() {
                    Theme::light()
                } else {
                    Theme::dark()
                }
            }
        }
    };
    PALETTE.with(|slot| *slot.borrow_mut() = theme);
}

fn theme_tag(mode: ThemeMode) -> &'static str {
    match mode {
        ThemeMode::System => "system",
        ThemeMode::Light => "light",
        ThemeMode::Dark => "dark",
    }
}

fn theme_from_tag(tag: &str) -> ThemeMode {
    match tag {
        "light" => ThemeMode::Light,
        "dark" => ThemeMode::Dark,
        _ => ThemeMode::System,
    }
}

fn system_prefers_light() -> bool {
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD,
    };
    let key = HSTRING::from(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value = HSTRING::from("AppsUseLightTheme");
    let mut data: u32 = 1;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            &value,
            RRF_RT_REG_DWORD,
            None,
            Some(&mut data as *mut _ as *mut core::ffi::c_void),
            Some(&mut size),
        )
    };
    status.is_ok() && data != 0
}


const SIDEBAR_W: f32 = 240.0;
const PAD: f32 = 40.0;
// 间距与圆角令牌：新增/改动的绘制统一走这里，避免 8/9/10/12/14/16 混用。
const RADIUS_SM: f32 = 8.0;
const RADIUS_MD: f32 = 10.0;
const RADIUS_LG: f32 = 14.0;
const RADIUS_XL: f32 = 16.0;
const SPACE_SM: f32 = 18.0;
const SPACE_MD: f32 = 24.0;
const REPORTS_CONTENT_BOTTOM: f32 = 1248.0;
const SETTINGS_CONTENT_BOTTOM: f32 = 970.0;
const NAV_TOP: f32 = 136.0;
const NAV_STEP: f32 = 46.0;
const ROW_H: f32 = 46.0;
const TABLE_BODY_TOP: f32 = 214.0;
const WM_TRAY: u32 = WM_APP + 1;
const WM_SYNC_DONE: u32 = WM_APP + 12;
const WM_TASK_DONE: u32 = WM_APP + 13;
const WM_SEARCH_HOVER: u32 = WM_APP + 14;
const WM_SYNC_PROMPT: u32 = WM_APP + 15;
const EM_SETSEL: u32 = 0x00B1;
const EM_SETCUEBANNER: u32 = 0x1501;
const WM_CAPTURECHANGED: u32 = 0x0215;
const WM_SYNC_INCOMING: u32 = WM_APP + 17;
const WM_DISCOVERY_DONE: u32 = WM_APP + 18;
const WM_AUTO_UPDATE: u32 = WM_APP + 21;
const WM_GALLERY_PASTE_DONE: u32 = WM_APP + 22;
const WM_SERVER_SYNC_FAILED: u32 = WM_APP + 23;
/// 相册后台导入：进度与完成。
const WM_GALLERY_IMPORT_PROGRESS: u32 = WM_APP + 24;
const WM_GALLERY_IMPORT_DONE: u32 = WM_APP + 25;
/// 相册后台旋转完成。
const WM_GALLERY_ROTATE_DONE: u32 = WM_APP + 26;
static GALLERY_PASTE_RESULT: Mutex<Option<Result<PathBuf, String>>> = Mutex::new(None);
/// `Err(())` 表示导入线程异常退出。
static GALLERY_IMPORT_RESULT: Mutex<Option<Result<gallery::ImportOutcome, ()>>> =
    Mutex::new(None);
/// 旋转结果：(旧内容哈希, 新内容哈希, 新文件大小)。
static GALLERY_ROTATE_RESULT: Mutex<Option<Result<(String, String, u64), String>>> =
    Mutex::new(None);
/// 相册同一时间只跑一个后台任务（粘贴 / 导入 / 旋转）。
static GALLERY_BUSY: AtomicBool = AtomicBool::new(false);
/// 旋转前的文件大小，用来校正内存里的照片占用统计。
static GALLERY_ROTATE_OLD_BYTES: Mutex<Option<u64>> = Mutex::new(None);
static AUTO_UPDATE_MSG: Mutex<Option<(String, bool)>> = Mutex::new(None);
static SERVER_FAILURE: Mutex<Option<String>> = Mutex::new(None);
const SYNC_PORT: u16 = 7837;
static SERVER_STATUS: Mutex<String> = Mutex::new(String::new());
static DISCOVERED: Mutex<Vec<itm_sync::discover::DiscoveredPeer>> = Mutex::new(Vec::new());
static DISCOVERY_RUNNING: Mutex<bool> = Mutex::new(false);
static SYNC_RESULT: Mutex<Option<Result<String, String>>> = Mutex::new(None);
static SYNC_RUNNING: Mutex<bool> = Mutex::new(false);
static TASK_RUNNING: Mutex<bool> = Mutex::new(false);

/// 同步与恢复备份的互斥闸门：同步（客户端/服务端）持共享租约，恢复备份持独占租约。
/// 恢复期间拒绝新同步并等正在进行的同步结束；同步进行中拒绝恢复，避免互相踩数据库和照片目录。
#[derive(Default)]
struct DataGate {
    restoring: bool,
    active_syncs: usize,
}
static DATA_GATE: Mutex<DataGate> = Mutex::new(DataGate { restoring: false, active_syncs: 0 });
static DATA_GATE_CV: Condvar = Condvar::new();

struct SyncLease;
impl Drop for SyncLease {
    fn drop(&mut self) {
        if let Ok(mut gate) = DATA_GATE.lock() {
            gate.active_syncs = gate.active_syncs.saturating_sub(1);
            DATA_GATE_CV.notify_all();
        }
    }
}

struct RestoreLease;
impl Drop for RestoreLease {
    fn drop(&mut self) {
        if let Ok(mut gate) = DATA_GATE.lock() {
            gate.restoring = false;
            DATA_GATE_CV.notify_all();
        }
    }
}

fn acquire_sync_lease(timeout: Duration) -> Result<SyncLease, String> {
    let mut gate = DATA_GATE.lock().map_err(|_| "数据闸门异常".to_string())?;
    let deadline = Instant::now() + timeout;
    while gate.restoring {
        let now = Instant::now();
        if now >= deadline {
            return Err("本机正在恢复备份，请稍后重试同步".to_string());
        }
        let (next, _) = DATA_GATE_CV
            .wait_timeout(gate, deadline - now)
            .map_err(|_| "数据闸门异常".to_string())?;
        gate = next;
    }
    gate.active_syncs += 1;
    Ok(SyncLease)
}

fn acquire_restore_lease(timeout: Duration) -> Option<RestoreLease> {
    let mut gate = DATA_GATE.lock().ok()?;
    if gate.restoring {
        return None;
    }
    gate.restoring = true;
    let deadline = Instant::now() + timeout;
    while gate.active_syncs > 0 {
        let now = Instant::now();
        if now >= deadline {
            gate.restoring = false;
            DATA_GATE_CV.notify_all();
            return None;
        }
        let (next, _) = match DATA_GATE_CV.wait_timeout(gate, deadline - now) {
            Ok(pair) => pair,
            Err(_) => {
                let mut gate = DATA_GATE.lock().map_err(|_| ()).ok()?;
                gate.restoring = false;
                DATA_GATE_CV.notify_all();
                return None;
            }
        };
        gate = next;
    }
    Some(RestoreLease)
}

fn sync_or_restore_active() -> bool {
    DATA_GATE
        .lock()
        .map(|gate| gate.restoring || gate.active_syncs > 0)
        .unwrap_or(false)
}

/// 恢复备份被拒时的原因；同步进行中或另一恢复占用时返回提示文字。
fn restore_block_reason() -> Option<&'static str> {
    if SYNC_RUNNING.lock().map(|running| *running).unwrap_or(false) || sync_or_restore_active() {
        Some("正在同步，等同步完成后再恢复备份")
    } else {
        None
    }
}

/// 恢复旧备份会让本地操作日志/HLC 回退到备份时点；如果这台电脑参与过同步，
/// 必须先同步一次再录新数据，否则两端的操作记录会对不上。
const RESTORE_RESYNC_HINT: &str =
    "如果这台电脑和其他电脑同步过，恢复旧备份后请先同步一次，再继续录新数据，避免操作记录对不上。";

fn restore_confirm_message(name: &str) -> String {
    format!(
        "将用备份 {name} 覆盖当前数据库、导入数据与照片（保留本机设备身份）。\n\n{RESTORE_RESYNC_HINT}确定继续？"
    )
}

fn restore_success_message(count: usize) -> String {
    format!("已从备份恢复：{count} 个条目。如曾与其他电脑同步过，请先同步一次再继续录新数据")
}

static TASK_RESULT: Mutex<Option<TaskResult>> = Mutex::new(None);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static TRAY_ENABLED: AtomicBool = AtomicBool::new(false);
static TRAY_OK: AtomicBool = AtomicBool::new(false);
static OFFSCREEN: AtomicBool = AtomicBool::new(false);
static TRAY_ONLY: AtomicBool = AtomicBool::new(false);
static EXITING: AtomicBool = AtomicBool::new(false);
static SYNC_PROMPT_CODE: Mutex<Option<String>> = Mutex::new(None);
static SYNC_PROMPT_TX: Mutex<Option<mpsc::Sender<bool>>> = Mutex::new(None);
static FIRST_TRIM_DONE: AtomicBool = AtomicBool::new(false);
/// 界面缩放百分比（Ctrl+滚轮 / Ctrl+加号减号 / Ctrl+0 复位），保存在 ui-state.json。
static ZOOM_PCT: AtomicU32 = AtomicU32::new(100);

fn zoom_factor() -> f32 {
    ZOOM_PCT.load(Ordering::Relaxed) as f32 / 100.0
}
const WM_MOUSELEAVE: u32 = 0x02A3;
const SEARCH_HINT: &str = "搜索楼栋、系统或问题…";

fn search_hint(page: Page) -> &'static str {
    match page {
        Page::Ledger => "搜索楼栋、系统、问题、备注…",
        Page::Inspections => "搜索楼栋、月份、处理情况…",
        Page::Tenants => "搜索单位、状态、建议、问题…",
        _ => SEARCH_HINT,
    }
}

/// 窄窗口两行页头里第二行（筛选/次要按钮）的纵坐标。
const NARROW_ROW_Y: f32 = 62.0;

/// 标题区最少保留的宽度（四字标题 + 与工具栏的间距）。
fn header_title_reserve(page: Page) -> f32 {
    match page {
        Page::Ledger | Page::Inspections | Page::Tenants => 156.0,
        _ => 180.0,
    }
}

/// 工具条右侧固定宽度：主按钮 +（台账页）隔离待确认按钮及其间距。
fn header_right_fixed(page: Page) -> f32 {
    let primary_w = primary_metrics(page).map(|p| p.0).unwrap_or(0.0);
    primary_w + if page == Page::Ledger { 172.0 } else { 0.0 }
}

/// 搜索框左侧还有哪些控件：台账页是月份下拉（126）；巡检/承租页还有忽略设置（226）。
fn header_left_extra(page: Page) -> f32 {
    match page {
        Page::Ledger => 126.0,
        Page::Inspections | Page::Tenants => 226.0,
        _ => 0.0,
    }
}

/// 窄窗口时页头改为两行（第一行标题 + 主按钮，第二行筛选与工具按钮），
/// 避免标题被月份下拉、忽略设置、搜索框盖住。
fn header_narrow(page: Page, cw: f32) -> bool {
    let x0 = SIDEBAR_W + PAD;
    let content_w = cw - x0 - PAD;
    match page {
        Page::Ledger | Page::Inspections | Page::Tenants => {
            content_w
                < header_right_fixed(page)
                    + 12.0
                    + 150.0
                    + header_left_extra(page)
                    + 12.0
                    + header_title_reserve(page)
        }
        // 工作台：标题 + 项目切换 chip（最大 250）+ 刷新按钮（118）
        Page::Dashboard => content_w < 160.0 + 12.0 + 250.0 + 12.0 + 118.0,
        // 项目与楼栋：标题 + 项目信息（110）+ 管理承租单位（132）+ 新增楼栋（150）
        Page::Buildings => content_w < 180.0 + 12.0 + 110.0 + 8.0 + 132.0 + 12.0 + 150.0,
        // 规则库：标题 + 三个工具按钮（360）+ 新增短语（150）
        Page::Library => content_w < 150.0 + 12.0 + 360.0 + 12.0 + 150.0,
        // 报告导出：标题 + 回收站/照片包/运行日志（370）
        Page::Reports => content_w < 120.0 + 12.0 + 370.0,
        _ => false,
    }
}

/// 窄窗口第二行右对齐的一排按钮；内容再窄时按比例压缩宽度，保证不越界也不互相重叠。
fn narrow_row_rects(cw: f32, widths: &[f32], gap: f32) -> Vec<(f32, f32, f32, f32)> {
    let x0 = SIDEBAR_W + PAD;
    let content_w = (cw - x0 - PAD).max(40.0);
    let n = widths.len();
    let gaps = gap * n.saturating_sub(1) as f32;
    let raw_total: f32 = widths.iter().sum::<f32>() + gaps;
    let scale = if raw_total > content_w && raw_total > 0.0 {
        content_w / raw_total
    } else {
        1.0
    };
    let g = gap * scale;
    let scaled: Vec<f32> = widths.iter().map(|w| w * scale).collect();
    let total: f32 = scaled.iter().sum::<f32>() + g * n.saturating_sub(1) as f32;
    let mut x = cw - PAD - total;
    if x < x0 {
        x = x0;
    }
    let mut out = Vec::with_capacity(n);
    for w in scaled {
        out.push((x, NARROW_ROW_Y, w, 40.0));
        x += w + g;
    }
    out
}

fn primary_button_rect(page: Page, cw: f32) -> Option<(f32, f32, f32, f32)> {
    let (bw, _, _) = primary_metrics(page)?;
    let y = if header_narrow(page, cw) { 12.0 } else { 34.0 };
    Some((cw - PAD - bw, y, bw, 40.0))
}

fn search_width(content_w: f32, right_fixed: f32, left_extra: f32, title_reserve: f32) -> f32 {
    (content_w - right_fixed - 12.0 - left_extra - 12.0 - title_reserve).clamp(150.0, 300.0)
}

fn search_rect(cw: f32, page: Page) -> Option<(f32, f32, f32, f32)> {
    if !matches!(page, Page::Ledger | Page::Inspections | Page::Tenants) {
        return None;
    }
    let x0 = SIDEBAR_W + PAD;
    let content_w = cw - x0 - PAD;
    if header_narrow(page, cw) {
        return Some(match page {
            Page::Ledger => {
                let sx = x0 + 126.0;
                let end = cw - PAD - 160.0 - 12.0;
                let w = end - sx;
                if w < 24.0 {
                    return None;
                }
                (sx, NARROW_ROW_Y, w, 40.0)
            }
            _ => {
                let sx = x0 + 226.0;
                (sx, NARROW_ROW_Y, (content_w - 226.0).max(120.0), 40.0)
            }
        });
    }
    let right_fixed = header_right_fixed(page);
    let sw = search_width(content_w, right_fixed, header_left_extra(page), header_title_reserve(page));
    let sx = (cw - PAD - right_fixed - 12.0 - sw).max(x0 + header_title_reserve(page) + 12.0);
    Some((sx, 34.0, sw, 40.0))
}

/// 台账面板标题行右侧的「批量删除」按钮（放在面板内，避免与搜索/隔离按钮挤在一起）。
fn ledger_batch_rect(cw: f32) -> (f32, f32, f32, f32) {
    let x0 = SIDEBAR_W + PAD;
    let content_w = cw - x0 - PAD;
    (x0 + content_w - 24.0 - 96.0 - 10.0 - 124.0, 138.0, 124.0, 32.0)
}

/// 台账面板标题行右侧的「批量销号」按钮（在批量删除左边）。
fn ledger_close_rect(cw: f32) -> (f32, f32, f32, f32) {
    let (bx, by, _, bh) = ledger_batch_rect(cw);
    (bx - 8.0 - 132.0, by, 132.0, bh)
}

/// 规则库标题栏右侧三个工具按钮：恢复内置 / 备注常用语 / 匹配规则。
fn library_tool_rect(index: usize, cw: f32) -> (f32, f32, f32, f32) {
    if header_narrow(Page::Library, cw) {
        return narrow_row_rects(cw, &[96.0, 104.0, 96.0], 6.0)[index];
    }
    let widths = [116.0f32, 118.0, 110.0];
    let gap = 8.0;
    let total: f32 = widths.iter().sum::<f32>() + gap * 2.0;
    let right = cw - PAD - 150.0 - 12.0;
    let mut x = right - total;
    for i in 0..index {
        x += widths[i] + gap;
    }
    (x, 34.0, widths[index], 40.0)
}

/// 场所码资源（旧版 1.x 随包资源，仅「亳州学院」项目显示入口）。
const PROJECT_QR_PNG: &[u8] = include_bytes!("../../../assets/project-qr.png");

fn show_project_qr(data: &Dataset) -> bool {
    data.project_name.contains("亳州学院")
}

fn qr_button_rect(ch: f32) -> Option<(f32, f32, f32, f32)> {
    // 与底部状态卡（y = ch - 104）保持 12px 间距；放不下就隐藏，绝不重叠。
    let settings_bottom = NAV_TOP + NAV.len() as f32 * NAV_STEP + 34.0 + 48.0;
    let y = 592.0_f32.min(ch - 104.0 - 52.0);
    if y < settings_bottom || y + 40.0 > ch - 8.0 {
        None
    } else {
        Some((14.0, y, SIDEBAR_W - 28.0, 40.0))
    }
}

fn project_chip_rect(cw: f32) -> Option<(f32, f32, f32, f32)> {
    let x0 = SIDEBAR_W + PAD;
    let content_w = (cw - x0 - PAD).max(40.0);
    if header_narrow(Page::Dashboard, cw) {
        return Some((x0, NARROW_ROW_Y, content_w.min(280.0), 40.0));
    }
    let btn_w = 118.0;
    let chip_w = (content_w - btn_w - 12.0 - 12.0 - 160.0).clamp(140.0, 250.0);
    let chip_x = cw - PAD - btn_w - 12.0 - chip_w;
    Some((chip_x, 34.0, chip_w, 40.0))
}

fn tenant_manage_rect(cw: f32) -> Option<(f32, f32, f32, f32)> {
    if header_narrow(Page::Buildings, cw) {
        return Some(narrow_row_rects(cw, &[110.0, 132.0], 8.0)[1]);
    }
    let pw = primary_metrics(Page::Buildings).map(|p| p.0).unwrap_or(150.0);
    let bx = cw - PAD - pw;
    Some((bx - 132.0 - 12.0, 34.0, 132.0, 40.0))
}

fn project_info_rect(cw: f32) -> Option<(f32, f32, f32, f32)> {
    if header_narrow(Page::Buildings, cw) {
        return Some(narrow_row_rects(cw, &[110.0, 132.0], 8.0)[0]);
    }
    let (tx, ty, _, th) = tenant_manage_rect(cw)?;
    Some((tx - 8.0 - 110.0, ty, 110.0, th))
}

fn ignore_button_rect(cw: f32, page: Page) -> Option<(f32, f32, f32, f32)> {
    if !matches!(page, Page::Inspections | Page::Tenants) {
        return None;
    }
    if header_narrow(page, cw) {
        return Some((SIDEBAR_W + PAD, NARROW_ROW_Y, 92.0, 40.0));
    }
    let (mx, my, _mw, mh) = month_combo_rect(cw, page)?;
    Some((mx - 92.0 - 8.0, my, 92.0, mh))
}

fn month_combo_rect(cw: f32, page: Page) -> Option<(f32, f32, f32, f32)> {
    if !matches!(page, Page::Ledger | Page::Inspections | Page::Tenants) {
        return None;
    }
    if header_narrow(page, cw) {
        let x = if page == Page::Ledger {
            SIDEBAR_W + PAD
        } else {
            SIDEBAR_W + PAD + 100.0
        };
        return Some((x, NARROW_ROW_Y, 118.0, 40.0));
    }
    let (sx, sy, _sw, sh) = search_rect(cw, page)?;
    Some((sx - 118.0 - 8.0, sy, 118.0, sh))
}

fn month_options(data: &Dataset, page: Page) -> Vec<String> {
    let mut months: Vec<String> = Vec::new();
    match page {
        Page::Inspections => {
            for row in &data.inspections {
                if !row.month.is_empty() && !months.contains(&row.month) {
                    months.push(row.month.clone());
                }
            }
        }
        Page::Tenants => {
            for row in &data.visits {
                if !row.month.is_empty() && !months.contains(&row.month) {
                    months.push(row.month.clone());
                }
            }
        }
        Page::Ledger => {
            for row in &data.ledger {
                if !row.month.is_empty() && !months.contains(&row.month) {
                    months.push(row.month.clone());
                }
            }
        }
        _ => {}
    }
    months.sort();
    months.reverse();
    months
}

fn quarantine_button_rect(cw: f32) -> (f32, f32, f32, f32) {
    if header_narrow(Page::Ledger, cw) {
        (cw - PAD - 160.0, NARROW_ROW_Y, 160.0, 40.0)
    } else {
        (cw - PAD - 140.0 - 12.0 - 160.0, 34.0, 160.0, 40.0)
    }
}

fn table_row_hit_x(x: f32, cw: f32) -> bool {
    let x0 = SIDEBAR_W + PAD;
    let content_w = cw - x0 - PAD;
    let row_x = x0 + 20.0;
    let row_w = (content_w - 40.0).max(40.0);
    x >= row_x && x < row_x + row_w - 12.0
}

fn clear_search_box(_hwnd: HWND) {
    SEARCH.with(|slot| {
        if let Some(search) = *slot.borrow() {
            unsafe {
                let _ = SetWindowTextW(search, w!(""));
            }
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Dashboard,
    Buildings,
    Inspections,
    Tenants,
    Ledger,
    Reports,
    Library,
    Settings,
}

const NAV: [(&str, Page); 7] = [
    ("工作台", Page::Dashboard),
    ("项目与楼栋", Page::Buildings),
    ("巡检记录", Page::Inspections),
    ("承租单位", Page::Tenants),
    ("隐患台账", Page::Ledger),
    ("规则库", Page::Library),
    ("报告导出", Page::Reports),
];

#[derive(Clone, Copy)]
enum CellKind {
    Text,
    Muted,
    Ok,
    Bad,
    Warn,
}

#[derive(Clone)]
struct Cell {
    text: String,
    kind: CellKind,
}

impl Cell {
    fn text(s: impl Into<String>) -> Self {
        Self { text: s.into(), kind: CellKind::Text }
    }
    fn muted(s: impl Into<String>) -> Self {
        Self { text: s.into(), kind: CellKind::Muted }
    }
    fn ok(s: impl Into<String>) -> Self {
        Self { text: s.into(), kind: CellKind::Ok }
    }
    fn bad(s: impl Into<String>) -> Self {
        Self { text: s.into(), kind: CellKind::Bad }
    }
    fn warn(s: impl Into<String>) -> Self {
        Self { text: s.into(), kind: CellKind::Warn }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    None,
    Nav(usize),
    Button(u8),
    Row(usize),
    Scrollbar,
    Toast,
    Search,
}

struct DiagInfo {
    overview_rows: Vec<(String, String)>,
    storage_rows: Vec<(String, String)>,
    conflict_count: usize,
}

struct RowCache {
    page: Page,
    filter: String,
    month: String,
    rev: u64,
    rows: Vec<Vec<Cell>>,
}

struct App {
    page: Page,
    data: Dataset,
    scroll: i32,
    scroll_max: i32,
    last_h: f32,
    status: Option<(String, bool)>,
    filter: String,
    /// 列表页月份筛选（空 = 全部月份）。
    month_filter: String,
    /// 台账批量操作：已勾选的行（source_key）。
    ledger_selected: Vec<String>,
    search_focused: bool,
    theme_mode: ThemeMode,
    hover_nav: Option<usize>,
    hover_row: Option<usize>,
    hover_btn: Option<u8>,
    pressed_btn: Option<u8>,
    press_hit: Option<Hit>,
    search_hover: bool,
    scroll_dragging: bool,
    scrollbar_hover: bool,
    busy: Option<&'static str>,
    status_seen: Option<(String, bool)>,
    status_deadline: Option<Instant>,
    diag: Option<DiagInfo>,
    rows_cache: Option<RowCache>,
    device_id: String,
    focus: Option<Hit>,
    focus_row: usize,
}

thread_local! {
    static APP: RefCell<App> = RefCell::new(App {
        page: Page::Dashboard,
        data: Dataset::empty(PathBuf::new(), "未加载"),
        scroll: 0,
        scroll_max: 0,
        last_h: 0.0,
        status: None,
        filter: String::new(),
        month_filter: String::new(),
        ledger_selected: Vec::new(),
        search_focused: false,
        theme_mode: ThemeMode::System,
        hover_nav: None,
        hover_row: None,
        hover_btn: None,
        pressed_btn: None,
        press_hit: None,
        search_hover: false,
        scroll_dragging: false,
        scrollbar_hover: false,
        busy: None,
        status_seen: None,
        status_deadline: None,
        diag: None,
        rows_cache: None,
        device_id: String::new(),
        focus: None,
        focus_row: 0,
    });
}

#[cfg(debug_assertions)]
macro_rules! note_fmt {
    ($($arg:tt)*) => {
        note(format!($($arg)*))
    };
}

#[cfg(not(debug_assertions))]
macro_rules! note_fmt {
    ($($arg:tt)*) => {{
    }};
}

/// 运行日志：按天写 `data/logs/YYYY-MM-DD.log`，供「运行日志」页查看。
/// 只记操作与结果，不记照片内容与个人隐私字段。
/// 日志固定写程序目录，后台线程（导出/同步/更新）也能记录，不依赖主线程的 APP 状态。
/// 运行日志写入锁：后台线程（导出/同步/更新）会并发写日志。
/// 先把一整行拼好，再在锁内一次 write_all，避免 writeln! 的多次写把一行拆散、与其他线程交错。
static LOG_WRITE_LOCK: Mutex<()> = Mutex::new(());
fn op_log(message: &str) {
    let dir = logs_dir();
    let _ = fs::create_dir_all(&dir);
    let (_, date) = today_strings();
    let path = dir.join(format!("{date}.log"));
    let (year, time) = {
        let now: SYSTEMTIME = unsafe { GetLocalTime() };
        (
            now.wYear,
            format!("{:02}:{:02}:{:02}", now.wHour, now.wMinute, now.wSecond),
        )
    };
    let _ = year;
    let line = format!("[{time}] {}\n", security::redact_log(message));
    let _guard = LOG_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        use std::io::Write;
        let _ = file.write_all(line.as_bytes());
    }
}

fn note(msg: impl AsRef<str>) {
    #[cfg(debug_assertions)]
    {
        use std::io::Write;
        let path = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("itm-ui-debug.log")))
            .unwrap_or_else(|| PathBuf::from("itm-ui-debug.log"));
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{}", security::redact_log(msg.as_ref()));
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = msg;
}

struct Ui {
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    target: Option<ID2D1RenderTarget>,
    dc_target: Option<ID2D1DCRenderTarget>,
    brush: Option<ID2D1SolidColorBrush>,
    size: (u32, u32),
    h1: IDWriteTextFormat,
    h2: IDWriteTextFormat,
    body: IDWriteTextFormat,
    small: IDWriteTextFormat,
    tiny: IDWriteTextFormat,
    nav: IDWriteTextFormat,
    nav_active: IDWriteTextFormat,
    stat: IDWriteTextFormat,
    stat_label: IDWriteTextFormat,
    pill: IDWriteTextFormat,
    button: IDWriteTextFormat,
    logo: IDWriteTextFormat,
    chip: IDWriteTextFormat,
    table_head: IDWriteTextFormat,
    empty_title: IDWriteTextFormat,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
    static SEARCH: RefCell<Option<HWND>> = const { RefCell::new(None) };
    static SEARCH_FONT: RefCell<Option<HFONT>> = const { RefCell::new(None) };
    static SYNC_DIALOG: RefCell<Option<HWND>> = const { RefCell::new(None) };
    static TEXT_DIALOG: RefCell<Option<HWND>> = const { RefCell::new(None) };
    static QUARANTINE_DIALOG: RefCell<Option<HWND>> = const { RefCell::new(None) };
    static CONFLICT_DIALOG: RefCell<Option<HWND>> = const { RefCell::new(None) };
    static ONLINE_DIALOG: RefCell<Option<HWND>> = const { RefCell::new(None) };
}

fn load_theme_mode() -> ThemeMode {
    fs::read_to_string(state_path())
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value.get("theme").and_then(|v| v.as_str()).map(theme_from_tag))
        .unwrap_or(ThemeMode::System)
}

fn rgb_to_colorref(rgb: (f32, f32, f32)) -> u32 {
    let r = (rgb.0.clamp(0.0, 1.0) * 255.0) as u32;
    let g = (rgb.1.clamp(0.0, 1.0) * 255.0) as u32;
    let b = (rgb.2.clamp(0.0, 1.0) * 255.0) as u32;
    r | (g << 8) | (b << 16)
}

struct DialogBrushes {
    surface_color: u32,
    field_color: u32,
    surface: HBRUSH,
    field: HBRUSH,
}

thread_local! {
    static DIALOG_BRUSHES: RefCell<Option<DialogBrushes>> = const { RefCell::new(None) };
}

fn dialog_brushes() -> (HBRUSH, HBRUSH) {
    let theme = palette();
    let surface_color = rgb_to_colorref(theme.surface);
    let field_color = rgb_to_colorref(theme.surface_alt);
    DIALOG_BRUSHES.with(|slot| {
        let mut slot = slot.borrow_mut();
        let stale = slot
            .as_ref()
            .map(|b| b.surface_color != surface_color || b.field_color != field_color)
            .unwrap_or(true);
        if stale {
            if let Some(old) = slot.take() {
                unsafe {
                    let _ = DeleteObject(old.surface);
                    let _ = DeleteObject(old.field);
                }
            }
            let surface = unsafe { CreateSolidBrush(COLORREF(surface_color)) };
            let field = unsafe { CreateSolidBrush(COLORREF(field_color)) };
            *slot = Some(DialogBrushes { surface_color, field_color, surface, field });
        }
        let b = slot.as_ref().unwrap();
        (b.surface, b.field)
    })
}

unsafe extern "system" fn style_child(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    let mut buf = [0u16; 32];
    let n = GetClassNameW(hwnd, &mut buf).max(0) as usize;
    let class = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
    if class.eq_ignore_ascii_case("EDIT") {
        let _ = SendMessageW(hwnd, 0x00C5, WPARAM(500), LPARAM(0)); // EM_SETLIMITTEXT
    }
    if class.eq_ignore_ascii_case("BUTTON")
        || class.eq_ignore_ascii_case("EDIT")
        || class.eq_ignore_ascii_case("SCROLLBAR")
        || class.eq_ignore_ascii_case("COMBOBOX")
        || class.eq_ignore_ascii_case("LISTBOX")
    {
        let sub = if palette().is_dark() { w!("DarkMode_Explorer") } else { w!("Explorer") };
        let _ = SetWindowTheme(hwnd, sub, PCWSTR::null());
    }
    BOOL(1)
}

unsafe fn style_dialog_controls(dialog: HWND) {
    let _ = EnumChildWindows(dialog, Some(style_child), LPARAM(0));
}

thread_local! {
    /// 对话框里「回车 = 点某个辅助按钮」的输入框（输入框 HWND → 按钮 ID）。
    /// 例如问题项输入框配「添加」按钮，回车不能触发「保存并关窗」。
    static ENTER_TARGETS: RefCell<Vec<(isize, u16)>> = const { RefCell::new(Vec::new()) };
}

/// 注册辅助输入框的回车目标；对话框消息循环结束时自动撤销（支持嵌套对话框）。
struct EnterTargetGuard;
impl Drop for EnterTargetGuard {
    fn drop(&mut self) {
        ENTER_TARGETS.with(|slot| {
            slot.borrow_mut().pop();
        });
    }
}

unsafe fn push_enter_target(edit: HWND, command_id: u16) -> EnterTargetGuard {
    ENTER_TARGETS.with(|slot| slot.borrow_mut().push((edit.0, command_id)));
    EnterTargetGuard
}

fn enter_command_for(focus: HWND) -> u16 {
    ENTER_TARGETS
        .with(|slot| {
            slot.borrow()
                .iter()
                .rev()
                .find(|(hwnd, _)| *hwnd == focus.0)
                .map(|(_, id)| *id)
        })
        .unwrap_or(1)
}

unsafe fn dialog_pump(dialog: HWND, msg: &mut MSG) {
    if msg.message == WM_KEYDOWN {
        let key = msg.wParam.0 as u16;
        let repeat = (msg.lParam.0 >> 30) & 1 != 0;
        if repeat && (key == VK_RETURN.0 || key == VK_ESCAPE.0) {
            return;
        }
        if key == VK_RETURN.0 {
            let focus = GetFocus();
            let mut cls = [0u16; 32];
            let n = GetClassNameW(focus, &mut cls).max(0) as usize;
            let class = String::from_utf16_lossy(&cls[..n.min(cls.len())]);
            if class.eq_ignore_ascii_case("BUTTON") {
                let id = GetDlgCtrlID(focus);
                if id > 0 {
                    let _ = SendMessageW(dialog, WM_COMMAND, WPARAM(id as usize), LPARAM(0));
                    return;
                }
            } else if class.eq_ignore_ascii_case("EDIT") {
                // 可编辑下拉框的焦点其实在内部 EDIT 上：回车交给组合框处理，
                // 不能当成普通输入框触发「确定/保存」（否则在楼栋/单位下拉框里回车就保存关窗）。
                let parent = GetParent(focus);
                let mut pcls = [0u16; 32];
                let pn = GetClassNameW(parent, &mut pcls).max(0) as usize;
                let pclass = String::from_utf16_lossy(&pcls[..pn.min(pcls.len())]);
                if !pclass.eq_ignore_ascii_case("COMBOBOX") {
                    // 多行输入框里回车应换行，不能当成“确定”提交。
                    let style = GetWindowLongPtrW(focus, GWL_STYLE) as u32;
                    if style & ES_MULTILINE as u32 != 0 {
                        if !IsDialogMessageW(dialog, msg).as_bool() {
                            let _ = TranslateMessage(msg);
                            DispatchMessageW(msg);
                        }
                        return;
                    }
                    let _ = SendMessageW(
                        dialog,
                        WM_COMMAND,
                        WPARAM(enter_command_for(focus) as usize),
                        LPARAM(0),
                    );
                    return;
                }
            }
            // 列表/下拉框上的回车不隐式触发“确定/处理”类动作，避免误操作。
            if !IsDialogMessageW(dialog, msg).as_bool() {
                let _ = TranslateMessage(msg);
                DispatchMessageW(msg);
            }
            return;
        }
        if key == VK_ESCAPE.0 {
            // Esc 只关闭/取消，不映射到按钮 ID（有的对话框 1/2 是真实数据操作）。
            let _ = SendMessageW(dialog, WM_CLOSE, WPARAM(0), LPARAM(0));
            return;
        }
    }
    if !IsDialogMessageW(dialog, msg).as_bool() {
        let _ = TranslateMessage(msg);
        DispatchMessageW(msg);
    }
}

/// 统一的系统提示框入口。离屏模式（自动化测试）下绝不把系统弹窗显示到用户屏幕：
/// 内容写入运行日志，确认类弹窗按安全默认返回「否」，避免测试误触发删除/覆盖。
unsafe fn message_box<P0, P1, P2>(
    hwnd: P0,
    lptext: P1,
    lpcaption: P2,
    utype: MESSAGEBOX_STYLE,
) -> MESSAGEBOX_RESULT
where
    P0: IntoParam<HWND>,
    P1: IntoParam<PCWSTR>,
    P2: IntoParam<PCWSTR>,
{
    let hwnd = hwnd.into_param().abi();
    let lptext = lptext.into_param().abi();
    let lpcaption = lpcaption.into_param().abi();
    if OFFSCREEN.load(Ordering::Relaxed) {
        let text = lptext.to_string().unwrap_or_default();
        let caption = lpcaption.to_string().unwrap_or_default();
        op_log(&format!("提示框（离屏未显示）[{caption}] {}", text.replace('\n', " / ")));
        let is_question = (utype.0 & MB_YESNO.0) == MB_YESNO.0
            || (utype.0 & MB_OKCANCEL.0) == MB_OKCANCEL.0;
        return if is_question { IDNO } else { IDOK };
    }
    MessageBoxW(hwnd, lptext, lpcaption, utype)
}

fn dialog_common_message(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    let theme = palette();
    let (surface, field) = dialog_brushes();
    unsafe {
        match msg {
            WM_ERASEBKGND => {
                let hdc = HDC(wparam.0 as isize);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                FillRect(hdc, &rc, surface);
                Some(LRESULT(1))
            }
            WM_CTLCOLORDLG => Some(LRESULT(surface.0 as isize)),
            WM_CTLCOLORSTATIC => {
                let hdc = HDC(wparam.0 as isize);
                SetBkColor(hdc, COLORREF(rgb_to_colorref(theme.surface)));
                SetTextColor(hdc, COLORREF(rgb_to_colorref(theme.text)));
                Some(LRESULT(surface.0 as isize))
            }
            WM_CTLCOLOREDIT => {
                let hdc = HDC(wparam.0 as isize);
                SetBkColor(hdc, COLORREF(rgb_to_colorref(theme.surface_alt)));
                SetTextColor(hdc, COLORREF(rgb_to_colorref(theme.text)));
                Some(LRESULT(field.0 as isize))
            }
            WM_CTLCOLORBTN => {
                let hdc = HDC(wparam.0 as isize);
                SetBkColor(hdc, COLORREF(rgb_to_colorref(theme.surface)));
                SetTextColor(hdc, COLORREF(rgb_to_colorref(theme.text)));
                Some(LRESULT(surface.0 as isize))
            }
            0x0134 => { // WM_CTLCOLORLISTBOX
                let hdc = HDC(wparam.0 as isize);
                SetBkColor(hdc, COLORREF(rgb_to_colorref(theme.surface_alt)));
                SetTextColor(hdc, COLORREF(rgb_to_colorref(theme.text)));
                Some(LRESULT(field.0 as isize))
            }
            0x0137 => { // WM_CTLCOLORSCROLLBAR
                let hdc = HDC(wparam.0 as isize);
                SetBkColor(hdc, COLORREF(rgb_to_colorref(theme.surface)));
                SetTextColor(hdc, COLORREF(rgb_to_colorref(theme.text)));
                Some(LRESULT(surface.0 as isize))
            }
            WM_GETFONT => None,
            WM_DRAWITEM => {
                let dis = &*(lparam.0 as *const DRAWITEMSTRUCT);
                if dis.CtlType != ODT_BUTTON {
                    return None;
                }
                let disabled = dis.itemState.0 & ODS_DISABLED.0 != 0;
                let pressed = dis.itemState.0 & ODS_SELECTED.0 != 0;
                let (bg, fg, border) = if disabled {
                    (theme.surface_alt, theme.subtle, theme.border_soft)
                } else {
                    match dis.CtlID {
                        1 => (
                            if pressed { theme.accent_dark } else { theme.accent },
                            theme.white,
                            theme.accent,
                        ),
                        3 => (theme.danger_bg, theme.danger, theme.danger),
                        _ => (
                            if pressed { theme.surface_alt } else { theme.surface },
                            theme.text,
                            theme.border,
                        ),
                    }
                };
                // 先铺满对话框底色，再画与主界面一致的圆角按钮。
                FillRect(dis.hDC, &dis.rcItem, surface);
                let dpi = GetDpiForWindow(dis.hwndItem) as f32;
                let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
                let radius = ((RADIUS_MD * scale).round() as i32).max(4);
                // 控件字体选进 DC 后若未恢复，对话框销毁时 DeleteObject 会失败（GDI 泄漏）。
                // 用 SaveDC/RestoreDC 包住整段绘制，一次性恢复画刷/画笔/字体与文本状态。
                let saved = SaveDC(dis.hDC);
                let brush = CreateSolidBrush(COLORREF(rgb_to_colorref(bg)));
                let pen = CreatePen(PS_SOLID, 1, COLORREF(rgb_to_colorref(border)));
                let old_brush = SelectObject(dis.hDC, HGDIOBJ(brush.0));
                let old_pen = SelectObject(dis.hDC, HGDIOBJ(pen.0));
                let _ = RoundRect(
                    dis.hDC,
                    dis.rcItem.left + 1,
                    dis.rcItem.top + 1,
                    dis.rcItem.right - 1,
                    dis.rcItem.bottom - 1,
                    radius,
                    radius,
                );
                SelectObject(dis.hDC, old_brush);
                SelectObject(dis.hDC, old_pen);
                let _ = DeleteObject(HGDIOBJ(brush.0));
                let _ = DeleteObject(HGDIOBJ(pen.0));
                SetBkMode(dis.hDC, TRANSPARENT);
                SetTextColor(dis.hDC, COLORREF(rgb_to_colorref(fg)));
                let font = SendMessageW(dis.hwndItem, WM_GETFONT, WPARAM(0), LPARAM(0));
                if font.0 != 0 {
                    SelectObject(dis.hDC, HGDIOBJ(font.0));
                }
                let mut buf = [0u16; 64];
                let n = GetWindowTextW(dis.hwndItem, &mut buf).max(0) as usize;
                let len = n.min(buf.len());
                let mut rc = dis.rcItem;
                rc.left += 4;
                rc.right -= 4;
                DrawTextW(
                    dis.hDC,
                    &mut buf[..len],
                    &mut rc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                if dis.itemState.0 & ODS_FOCUS.0 != 0 {
                    let mut fr = dis.rcItem;
                    fr.left += 5;
                    fr.top += 5;
                    fr.right -= 5;
                    fr.bottom -= 5;
                    let _ = DrawFocusRect(dis.hDC, &fr);
                }
                let _ = RestoreDC(dis.hDC, saved);
                Some(LRESULT(1))
            }
            _ => None,
        }
    }
}

fn apply_frame_style(hwnd: HWND) {
    // Windows 11：标题栏颜色跟随主题，窗口圆角交给系统。
    let theme = palette();
    let dark = windows::Win32::Foundation::BOOL(if theme.is_dark() { 1 } else { 0 });
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<windows::Win32::Foundation::BOOL>() as u32,
        );
        let caption = rgb_to_colorref(if theme.is_dark() { theme.sidebar } else { theme.bg });
        let text = rgb_to_colorref(theme.text);
        let border = rgb_to_colorref(theme.border);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &caption as *const _ as *const core::ffi::c_void, 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_TEXT_COLOR, &text as *const _ as *const core::ffi::c_void, 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &border as *const _ as *const core::ffi::c_void, 4);
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corner as *const _ as *const core::ffi::c_void, 4);
    }
}

unsafe extern "system" fn repaint_thread_child(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    let _ = InvalidateRect(hwnd, None, true);
    BOOL(1)
}

unsafe extern "system" fn repaint_thread_window(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    let mut cls = [0u16; 64];
    let n = GetClassNameW(hwnd, &mut cls).max(0) as usize;
    let class = String::from_utf16_lossy(&cls[..n.min(cls.len())]);
    if class.starts_with("Itm") {
        apply_frame_style(hwnd);
        style_dialog_controls(hwnd);
        let _ = EnumChildWindows(hwnd, Some(repaint_thread_child), LPARAM(0));
        let _ = InvalidateRect(hwnd, None, false);
    }
    BOOL(1)
}

/// 主题切换时把新配色广播到本线程所有窗口（主窗、各对话框、画廊）。
fn broadcast_theme() {
    unsafe {
        let tid = GetCurrentThreadId();
        let _ = EnumThreadWindows(tid, Some(repaint_thread_window), LPARAM(0));
    }
}

thread_local! {
    static APP_ICON_HANDLE: RefCell<Option<HICON>> = const { RefCell::new(None) };
}

fn app_icon() -> HICON {
    let cached = APP_ICON_HANDLE.with(|slot| *slot.borrow());
    if let Some(icon) = cached {
        if icon.0 != 0 {
            return icon;
        }
    }

    let candidates = [
        exe_dir().join("itm-workbench.ico"),
        exe_dir().join("..").join("..").join("dist").join("itm-workbench.ico"),
        exe_dir().join("..").join("itm-workbench.ico"),
    ];
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        let wide = HSTRING::from(path.to_string_lossy().to_string());
        if let Ok(handle) = unsafe {
            LoadImageW(None, &wide, IMAGE_ICON, 0, 0, LR_LOADFROMFILE | LR_DEFAULTSIZE)
        } {
            let icon = HICON(handle.0);
            APP_ICON_HANDLE.with(|slot| *slot.borrow_mut() = Some(icon));
            return icon;
        }
    }
    let fallback = unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() };
    APP_ICON_HANDLE.with(|slot| *slot.borrow_mut() = Some(fallback));
    fallback
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

thread_local! {
    static FONT_FACE: RefCell<Option<&'static str>> = const { RefCell::new(None) };
}

/// GDI 路径（对话框/搜索框/画廊）与 DirectWrite 使用同一套字体回退顺序。
fn font_face() -> &'static str {
    FONT_FACE.with(|slot| {
        if let Some(face) = *slot.borrow() {
            return face;
        }
        let mut chosen: &'static str = "Microsoft YaHei UI";
        unsafe {
            let hdc = GetDC(None);
            if hdc.0 != 0 {
                for name in ["Microsoft YaHei UI", "Microsoft YaHei", "SimHei", "SimSun", "Segoe UI"] {
                    let font = CreateFontW(
                        -12,
                        0,
                        0,
                        0,
                        400,
                        0,
                        0,
                        0,
                        1,
                        0,
                        0,
                        5,
                        0,
                        &HSTRING::from(name),
                    );
                    if font.0 == 0 {
                        continue;
                    }
                    let old = SelectObject(hdc, HGDIOBJ(font.0));
                    let mut buf = [0u16; 64];
                    let n = GetTextFaceW(hdc, Some(&mut buf));
                    let face = if n > 0 {
                        String::from_utf16_lossy(&buf[..(n as usize).saturating_sub(1).min(buf.len())])
                    } else {
                        String::new()
                    };
                    let _ = SelectObject(hdc, old);
                    let _ = DeleteObject(HGDIOBJ(font.0));
                    if face.eq_ignore_ascii_case(name) {
                        chosen = name;
                        break;
                    }
                }
                let _ = ReleaseDC(None, hdc);
            }
        }
        *slot.borrow_mut() = Some(chosen);
        chosen
    })
}

unsafe fn work_area_for(parent: HWND) -> RECT {
    let mut wa = RECT {
        left: 0,
        top: 0,
        right: windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN,
        ),
        bottom: windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows::Win32::UI::WindowsAndMessaging::SM_CYSCREEN,
        ),
    };
    let mon = MonitorFromWindow(parent, MONITOR_DEFAULTTONEAREST);
    if mon.0 != 0 {
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            wa = mi.rcWork;
        }
    }
    wa
}

unsafe fn work_area_for_point(x: i32, y: i32) -> RECT {
    // 保存的坐标可能落在副屏：按坐标找显示器，不能用仍在默认位置的窗口去找。
    let mon = windows::Win32::Graphics::Gdi::MonitorFromPoint(
        POINT { x, y },
        MONITOR_DEFAULTTONEAREST,
    );
    if mon.0 != 0 {
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            return mi.rcWork;
        }
    }
    RECT {
        left: 0,
        top: 0,
        right: windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN,
        ),
        bottom: windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows::Win32::UI::WindowsAndMessaging::SM_CYSCREEN,
        ),
    }
}

/// 把窗口左上角夹进指定工作区；工作区比窗口还小时贴左上角，不让坐标跑到屏幕外。
fn clamp_window_position(x: i32, y: i32, w: i32, h: i32, wa: RECT) -> (i32, i32) {
    (
        x.clamp(wa.left, (wa.right - w).max(wa.left)),
        y.clamp(wa.top, (wa.bottom - h).max(wa.top)),
    )
}

unsafe fn outer_dialog_size(
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    logical_w: f32,
    logical_h: f32,
    scale: f32,
    dpi: f32,
) -> (i32, i32) {
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: (logical_w * scale).round() as i32,
        bottom: (logical_h * scale).round() as i32,
    };
    let dpi_u = if dpi > 0.0 { dpi.round() as u32 } else { 96 };
    if AdjustWindowRectExForDpi(&mut rc, style, false, ex_style, dpi_u).is_err() {
        let _ = AdjustWindowRectExForDpi(&mut rc, style, false, ex_style, 96);
    }
    ((rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1))
}

/// 统一对话框外框尺寸（含标题栏/边框）、工作区裁剪与居中，并按需要缩小布局比例。
unsafe fn dialog_layout(
    parent: HWND,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    logical_w: f32,
    logical_h: f32,
    base_scale: f32,
    dpi: f32,
) -> (i32, i32, i32, i32, f32) {
    let wa = work_area_for(parent);
    let max_w = (((wa.right - wa.left) as f32) * 0.94).max(320.0) as i32;
    let max_h = (((wa.bottom - wa.top) as f32) * 0.92).max(240.0) as i32;
    let mut scale = base_scale;
    let (mut w, mut h) = outer_dialog_size(style, ex_style, logical_w, logical_h, scale, dpi);
    if w > max_w || h > max_h {
        let factor = (max_w as f32 / w as f32).min(max_h as f32 / h as f32) * 0.98;
        scale = (scale * factor).max(0.5);
        let size = outer_dialog_size(style, ex_style, logical_w, logical_h, scale, dpi);
        w = size.0;
        h = size.1;
    }
    let mut pr = RECT::default();
    let _ = GetWindowRect(parent, &mut pr);
    let mut x = pr.left + ((pr.right - pr.left) - w) / 2;
    let mut y = pr.top + ((pr.bottom - pr.top) - h) / 2;
    // 离屏模式（自动化测试）下父窗口在屏幕外，子窗口保持跟随父窗口，不能被拉回屏幕内。
    if !OFFSCREEN.load(Ordering::Relaxed) {
        x = x.clamp(wa.left, (wa.right - w).max(wa.left));
        y = y.clamp(wa.top, (wa.bottom - h).max(wa.top));
    }
    (x, y, w, h, scale)
}

/// Win32 多行 EDIT 控件只认 CRLF 换行，统一把文本转成 CRLF 再显示。
fn crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n")
}

unsafe fn set_edit_cue(hwnd: HWND, text: &str) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let _ = SendMessageW(hwnd, EM_SETCUEBANNER, WPARAM(1), LPARAM(wide.as_ptr() as isize));
}

fn today_strings() -> (String, String) {
    let now: SYSTEMTIME = unsafe { GetLocalTime() };
    (
        format!("{:04}-{:02}", now.wYear, now.wMonth),
        format!("{:04}-{:02}-{:02}", now.wYear, now.wMonth, now.wDay),
    )
}

fn page_tag(page: Page) -> &'static str {
    match page {
        Page::Dashboard => "dashboard",
        Page::Buildings => "buildings",
        Page::Inspections => "inspections",
        Page::Tenants => "tenants",
        Page::Ledger => "ledger",
        Page::Library => "library",
        Page::Reports => "reports",
        Page::Settings => "settings",
    }
}

fn page_from_tag(tag: &str) -> Page {
    match tag {
        "buildings" => Page::Buildings,
        "inspections" => Page::Inspections,
        "tenants" => Page::Tenants,
        "ledger" => Page::Ledger,
        "library" => Page::Library,
        "reports" => Page::Reports,
        "settings" => Page::Settings,
        _ => Page::Dashboard,
    }
}

fn state_path() -> PathBuf {
    exe_dir().join("data").join("ui-state.json")
}

unsafe fn save_state(hwnd: HWND) {
    let mut rc = RECT::default();
    if GetWindowRect(hwnd, &mut rc).is_err() {
        return;
    }
    // 离屏测试窗口不写状态，避免下次启动恢复到屏幕外。
    if rc.left < -5000 || rc.top < -5000 {
        return;
    }
    let (page, theme, project) = APP.with(|slot| {
        let app = slot.borrow();
        (page_tag(app.page), theme_tag(app.theme_mode), app.data.project_key.clone())
    });
    let value = serde_json::json!({
        "x": rc.left,
        "y": rc.top,
        "w": rc.right - rc.left,
        "h": rc.bottom - rc.top,
        "page": page,
        "theme": theme,
        "project": project,
        "zoom": ZOOM_PCT.load(Ordering::Relaxed),
    });
    let path = state_path();
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, value.to_string()).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

fn load_state() -> Option<(i32, i32, i32, i32, Page)> {
    let text = fs::read_to_string(state_path()).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let x = value.get("x")?.as_i64()? as i32;
    let y = value.get("y")?.as_i64()? as i32;
    if x < -5000 || y < -5000 {
        return None;
    }
    let w = value.get("w")?.as_i64()? as i32;
    let h = value.get("h")?.as_i64()? as i32;
    if w < 400 || h < 300 {
        return None;
    }
    let page = value.get("page").and_then(|v| v.as_str()).map(page_from_tag).unwrap_or(Page::Dashboard);
    Some((x, y, w, h, page))
}

fn tray_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW::default();
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = 1;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = app_icon();
    let tip: Vec<u16> = "联齐消防工作台".encode_utf16().collect();
    for (index, ch) in tip.iter().take(data.szTip.len() - 1).enumerate() {
        data.szTip[index] = *ch;
    }
    data
}

unsafe fn add_tray(hwnd: HWND) {
    // 只要调用过就表示进程需要托盘图标；即使首次添加失败，
    // 资源管理器发出 TaskbarCreated 后仍会重试。
    TRAY_ENABLED.store(true, Ordering::Relaxed);
    let data = tray_data(hwnd);
    let mut ok = Shell_NotifyIconW(NIM_ADD, &data).as_bool();
    if !ok {
        // 资源管理器重启后旧图标可能失效，先删后加再试一次。
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        ok = Shell_NotifyIconW(NIM_ADD, &data).as_bool();
    }
    TRAY_OK.store(ok, Ordering::Relaxed);
    note_fmt!("tray add: {ok}");
}

unsafe fn remove_tray(hwnd: HWND) {
    let data = tray_data(hwnd);
    let _ = Shell_NotifyIconW(NIM_DELETE, &data);
}

/// 从托盘再打开：最大化窗口先是隐藏而非最小化，直接 SW_RESTORE 会退回原始大小。
/// 原来最大化就恢复后再最大化，其余情况保持 SW_RESTORE 原行为。
unsafe fn show_window_from_tray(hwnd: HWND) {
    let was_maximized = IsZoomed(hwnd).as_bool();
    let _ = ShowWindow(hwnd, SW_RESTORE);
    if was_maximized {
        let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
    }
}

/// 从托盘激活主界面：模态弹窗打开时激活最上层弹窗；--tray 消息窗口则拉起正常实例。
unsafe fn activate_main_window(hwnd: HWND) {
    if TRAY_ONLY.load(Ordering::Relaxed) {
        let existing = FindWindowW(w!("ItmWorkbenchWindow"), w!("联齐消防工作台"));
        if existing.0 != 0 {
            show_window_from_tray(existing);
            let _ = SetForegroundWindow(existing);
            return;
        }
        if let Ok(exe) = std::env::current_exe() {
            let path = HSTRING::from(exe.to_string_lossy().to_string());
            let _ = ShellExecuteW(
                None,
                w!("open"),
                &path,
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
        return;
    }
    let popup = GetLastActivePopup(hwnd);
    let target = if popup.0 != 0 && popup != hwnd && IsWindowVisible(popup).as_bool() {
        popup
    } else {
        hwnd
    };
    show_window_from_tray(target);
    let _ = SetForegroundWindow(target);
    let _ = InvalidateRect(hwnd, None, false);
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let _ = AppendMenuW(menu, MF_STRING, 1, w!("打开工作台"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, 2, w!("退出"));
    let mut point = POINT::default();
    let _ = GetCursorPos(&mut point);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, point.x, point.y, 0, hwnd, None);
    let _ = DestroyMenu(menu);
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
}

/// 严格校验 YYYY-MM（月份 01–12，年份 1900–9999）。
fn valid_year_month(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 7 || bytes[4] != b'-' {
        return false;
    }
    if !bytes[..4].iter().all(|b| b.is_ascii_digit())
        || !bytes[5..].iter().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let Ok(year) = text[..4].parse::<u32>() else {
        return false;
    };
    let Ok(month) = text[5..7].parse::<u32>() else {
        return false;
    };
    (1900..=9999).contains(&year) && (1..=12).contains(&month)
}

/// 严格校验 YYYY-MM-DD（含大小月与闰年）。
fn valid_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !bytes[..4].iter().all(|b| b.is_ascii_digit())
        || !bytes[5..7].iter().all(|b| b.is_ascii_digit())
        || !bytes[8..].iter().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let Ok(year) = text[..4].parse::<u32>() else {
        return false;
    };
    let Ok(month) = text[5..7].parse::<u32>() else {
        return false;
    };
    let Ok(day) = text[8..10].parse::<u32>() else {
        return false;
    };
    if !(1900..=9999).contains(&year) || !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    day <= days
}

fn unique_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{prefix}_{nanos:x}_{:x}_{:x}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn new_manual_id() -> String {
    unique_id("m")
}

fn check_len(label: &str, value: &str, max: usize) -> Result<(), String> {
    if value.chars().count() > max {
        Err(format!("{label}不能超过 {max} 个字符"))
    } else {
        Ok(())
    }
}

fn sort_key(date: &str, month: &str) -> (i32, i32, i32) {
    if date.trim().is_empty() {
        date_key(month)
    } else {
        date_key(date)
    }
}

/// 批量新增的失败清单：哪几条、为什么。
fn batch_failure_list(failed: &[(String, String)]) -> String {
    failed
        .iter()
        .enumerate()
        .map(|(i, (item, err))| format!("{}. {} —— {err}", i + 1, conflict_short(item, 40)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn save_manual_entry(
    project: &str,
    project_id: &str,
    building: String,
    month: String,
    system: String,
    desc: String,
    found_date: String,
) -> Result<(), String> {
    let building = building.trim().to_string();
    let month = month.trim().to_string();
    let system = system.trim().to_string();
    let desc = desc.trim().to_string();
    let found_date = found_date.trim().to_string();
    if building.is_empty() {
        return Err("楼栋不能为空".to_string());
    }
    check_len("楼栋", &building, 100)?;
    if !valid_year_month(&month) {
        return Err("月份格式应为 YYYY-MM（如 2026-03）".to_string());
    }
    check_len("系统", &system, 100)?;
    check_len("问题描述", &desc, 500)?;
    if !found_date.is_empty() && !valid_date(&found_date) {
        return Err("发现日期格式应为 YYYY-MM-DD（可留空）".to_string());
    }
    if desc.is_empty() {
        return Err("问题描述不能为空".to_string());
    }
    let id = new_manual_id();
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        if app.data.ledger.iter().any(|r| {
            r.building == building && r.month == month && r.system == system && r.desc == desc
        }) {
            return Err("已存在相同台账记录，请勿重复新增".to_string());
        }
        let Some(store) = app.data.store.as_mut() else {
            return Err(app
                .data
                .store_error
                .clone()
                .unwrap_or_else(|| "数据库未打开".to_string()));
        };
        store.add_manual_ledger_refs(
            &ManualLedger {
                id: id.clone(),
                project: project.to_string(),
                building: building.clone(),
                month: month.clone(),
                system: system.clone(),
                desc: desc.clone(),
                found_date: found_date.clone(),
            },
            project_id,
        )?;
        let log_line = format!("新增手工台账：{building} · {desc}");
        app.data.ledger.push(LedgerRow {
            source_key: format!("manual:{id}"),
            source_kind: data::LedgerSource::Manual,
            source_ref: id.clone(),
            building,
            month,
            system,
            desc,
            found_date,
            remark: String::new(),
            repairer: String::new(),
            close_date: String::new(),
            source_deleted: false,
        });
        app.data.ledger.sort_by_cached_key(|a| {
            (
                std::cmp::Reverse(date_key(&a.month)),
                crate::sort::natural(&a.building),
                crate::sort::natural(&a.system),
            )
        });
        app.data.stats.ledger += 1;
        data::bump_rev();
        app.diag = None;
        app.status = Some(("手工台账已新增".to_string(), true));
        drop(app);
        op_log(&log_line);
        Ok(())
    })
}

struct ManualCtx {
    parent: HWND,
    values: [String; 5],
    font: HFONT,
}

thread_local! {
    static MANUAL: RefCell<Option<ManualCtx>> = const { RefCell::new(None) };
}

fn new_inspection_id() -> String {
    unique_id("i")
}

fn save_inspection_entry(
    project: &str,
    project_key: &str,
    building: String,
    month: String,
    date: String,
    handling: String,
) -> Result<(), String> {
    let building = building.trim().to_string();
    let month = month.trim().to_string();
    let date = date.trim().to_string();
    let handling = handling.trim().to_string();
    if building.is_empty() {
        return Err("楼栋不能为空".to_string());
    }
    check_len("楼栋", &building, 100)?;
    if !valid_year_month(&month) {
        return Err("月份格式应为 YYYY-MM（如 2026-03）".to_string());
    }
    if !valid_date(&date) {
        return Err("日期格式应为 YYYY-MM-DD".to_string());
    }
    check_len("处理情况", &handling, 500)?;
    let id = new_inspection_id();
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        if app.data.inspections.iter().any(|r| {
            r.building == building && r.month == month
        }) {
            return Err("该楼栋本月已有巡检记录，请直接在列表里点开编辑".to_string());
        }
        let existing_building_id = app
            .data
            .buildings
            .iter()
            .find(|b| b.name == building)
            .map(|b| b.id.clone());
        let building_is_new = existing_building_id.is_none();
        let building_id = existing_building_id.unwrap_or_else(itm_store::new_entity_id);
        let configured: Vec<String> = app.data.systems_for_building(&building);
        let project_key_owned = project_key.to_string();
        {
            let Some(store) = app.data.store.as_mut() else {
                return Err(app
                    .data
                    .store_error
                    .clone()
                    .unwrap_or_else(|| "数据库未打开".to_string()));
            };
            store.add_inspection_with_refs(
                &InspectionEntry {
                    id: id.clone(),
                    project: project.to_string(),
                    building: building.clone(),
                    month: month.clone(),
                    date: date.clone(),
                    handling: handling.clone(),
                },
                &project_key_owned,
                &building_id,
                if building_is_new {
                    Some((building_id.as_str(), building.as_str()))
                } else {
                    None
                },
            )?;
        }
        let mut systems: Vec<data::SystemRow> = configured
            .iter()
            .map(|name| data::SystemRow { name: name.clone(), findings: Vec::new(), ok: true })
            .collect();
        if !systems.iter().any(|s| s.name == "其他") {
            systems.push(data::SystemRow { name: "其他".to_string(), findings: Vec::new(), ok: true });
        }
        app.data.inspections.push(InspectionRow {
            id: id.clone(),
            custom: true,
            building_id: building_id.clone(),
            building: building.clone(),
            project: project.to_string(),
            project_key: project_key_owned,
            month,
            date,
            extra_dates: Vec::new(),
            systems,
            photos: 0,
            handling,
        });
        if building_is_new {
            // 新楼栋已随巡检在同一事务落库，这里同步内存视图。
            app.data.buildings.push(data::BuildingRow {
                id: building_id,
                name: building,
                project: project.to_string(),
                systems: Vec::new(),
                findings: 0,
                photos: 0,
            });
            app.data.buildings.sort_by_cached_key(|a| crate::sort::natural(&a.name));
            app.data.stats.buildings += 1;
        }
        app.data.inspections.sort_by_cached_key(|a| {
            (
                std::cmp::Reverse(sort_key(&a.date, &a.month)),
                std::cmp::Reverse(date_key(&a.month)),
                crate::sort::natural(&a.building),
            )
        });
        app.data.stats.inspections += 1;
        data::bump_rev();
        app.diag = None;
        app.status = Some(("巡检记录已新增".to_string(), true));
        Ok(())
    })
}

struct InspectionCtx {
    parent: HWND,
    values: [String; 4],
    font: HFONT,
}

thread_local! {
    static INSPECTION: RefCell<Option<InspectionCtx>> = const { RefCell::new(None) };
}

#[derive(Clone)]
struct EditFinding {
    id: String,
    system: String,
    desc: String,
    base: bool,
    deleted: bool,
    original_system: String,
    original_desc: String,
}

#[derive(Clone)]
struct EditSystem {
    name: String,
    findings: Vec<EditFinding>,
}

/// 「管理系统」编辑后的对齐结果：改名沿用原异常项，移除的系统留下删除标记。
struct SystemMerge {
    systems: Vec<EditSystem>,
    /// 识别为改名的 (旧名, 新名, 随之迁移的未删异常数)。
    renames: Vec<(String, String, usize)>,
    /// 真正被移除的系统名及其未删异常数。
    removed: Vec<(String, usize)>,
}

/// 同一行只改了名字就当作系统改名，异常项跟着过去；没匹配上的旧系统才算被移除。
fn merge_system_names(old: &[EditSystem], names: &[String]) -> SystemMerge {
    let old_named: Vec<&EditSystem> = old.iter().filter(|s| s.name != "其他").collect();
    let mut matched: Vec<Option<usize>> = vec![None; names.len()];
    let mut taken = vec![false; old_named.len()];
    // 1) 名字没变的直接对上。
    for (ni, name) in names.iter().enumerate() {
        if let Some(oi) = old_named.iter().position(|s| &s.name == name) {
            if !taken[oi] {
                matched[ni] = Some(oi);
                taken[oi] = true;
            }
        }
    }
    // 2) 同一行换了名字：按行位置识别为改名，把异常项一起带过去。
    let mut renames = Vec::new();
    for i in 0..names.len().min(old_named.len()) {
        if matched[i].is_none() && !taken[i] {
            matched[i] = Some(i);
            taken[i] = true;
            let live = old_named[i].findings.iter().filter(|f| !f.deleted).count();
            if live > 0 {
                renames.push((old_named[i].name.clone(), names[i].clone(), live));
            }
        }
    }
    let mut next: Vec<EditSystem> = Vec::new();
    for (ni, name) in names.iter().enumerate() {
        let sys = match matched[ni] {
            Some(oi) => {
                let mut s = old_named[oi].clone();
                if s.name != *name {
                    for f in &mut s.findings {
                        f.system = name.clone();
                    }
                    s.name = name.clone();
                }
                s
            }
            None => EditSystem { name: name.clone(), findings: Vec::new() },
        };
        next.push(sys);
    }
    let mut removed = Vec::new();
    let mut other = old
        .iter()
        .find(|s| s.name == "其他")
        .cloned()
        .unwrap_or_else(|| EditSystem { name: "其他".to_string(), findings: Vec::new() });
    for (oi, sys) in old_named.iter().enumerate() {
        if taken[oi] {
            continue;
        }
        let live = sys.findings.iter().filter(|f| !f.deleted).count();
        if live > 0 {
            removed.push((sys.name.clone(), live));
        }
        // 被移除系统下的未删异常项要留下墓碑，否则刷新后会从基线复活。
        for f in &sys.findings {
            if !f.deleted {
                let mut f = f.clone();
                f.deleted = true;
                other.findings.push(f);
            }
        }
    }
    next.push(other);
    SystemMerge { systems: next, renames, removed }
}

struct InspectionEditCtx {
    parent: HWND,
    inspection_id: String,
    building: String,
    month: String,
    photo_dir: PathBuf,
    custom: bool,
    date: String,
    extra_dates: Vec<String>,
    handling: String,
    /// 打开时的记录快照，保存时用来发现同步/恢复期间的并发改动。
    snapshot: InspectionSnapshot,
    systems: Vec<EditSystem>,
    font: HFONT,
    list: HWND,
    date_edit: HWND,
    extra_edit: HWND,
    handling_edit: HWND,
}

thread_local! {
    static INSPECTION_EDIT: RefCell<Option<InspectionEditCtx>> = const { RefCell::new(None) };
}

fn safe_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (ch as u32) < 32 {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let out = out.trim_end_matches(['.', ' ']).to_string();
    let upper = out.to_ascii_uppercase();
    let reserved = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let out = if reserved.contains(&upper.as_str()) {
        format!("{out}_")
    } else {
        out
    };
    let out: String = out.chars().take(200).collect();
    if out.is_empty() { "未命名".to_string() } else { out }
}

/// 拼音首字母表（由旧版 assets/pinyin.js 提取，构建期嵌入）。
fn pinyin_map() -> &'static HashMap<char, char> {
    static MAP: OnceLock<HashMap<char, char>> = OnceLock::new();
    MAP.get_or_init(|| {
        let raw = include_str!("../../../assets/pinyin.txt");
        let mut lines = raw.lines();
        let chars: Vec<char> = lines.next().unwrap_or("").chars().collect();
        let inits: Vec<char> = lines.next().unwrap_or("").chars().collect();
        chars.into_iter().zip(inits).collect()
    })
}

/// 汉字转拼音首字母（电信 → dx），非汉字保留字母数字，标点空格忽略。
fn pinyin_initials(text: &str) -> String {
    let map = pinyin_map();
    let mut out = String::new();
    for ch in text.chars() {
        if let Some(initial) = map.get(&ch) {
            out.push(*initial);
        } else if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

fn cn_number_to_arabic(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        return s.parse().ok();
    }
    let digit = |c: char| -> u32 {
        match c {
            '一' => 1,
            '二' => 2,
            '两' => 2,
            '三' => 3,
            '四' => 4,
            '五' => 5,
            '六' => 6,
            '七' => 7,
            '八' => 8,
            '九' => 9,
            _ => 0,
        }
    };
    let chars: Vec<char> = s.chars().collect();
    if chars.len() == 1 {
        if chars[0] == '十' {
            return Some(10);
        }
        let d = digit(chars[0]);
        return if d > 0 { Some(d) } else { None };
    }
    let ten = chars.iter().position(|c| *c == '十')?;
    let left: String = chars[..ten].iter().collect();
    let right: String = chars[ten + 1..].iter().collect();
    let l = if left.is_empty() {
        1
    } else {
        digit(left.chars().next().unwrap_or(' '))
    };
    if l == 0 {
        return None;
    }
    let r = if right.is_empty() {
        0
    } else {
        digit(right.chars().next().unwrap_or(' '))
    };
    Some(l * 10 + r)
}

fn chars_starts_with(chars: &[char], at: usize, pat: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    chars.len() >= at + p.len() && chars[at..at + p.len()] == p[..]
}

fn skip_spaces(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    i
}

fn parse_num_token(chars: &[char], at: usize, digits_only: bool) -> Option<(usize, u32)> {
    let mut i = at;
    if i < chars.len() && chars[i].is_ascii_digit() {
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        let s: String = chars[at..i].iter().collect();
        return Some((i, s.parse().ok()?));
    }
    if digits_only {
        return None;
    }
    let is_num = |c: char| matches!(c, '一' | '二' | '两' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十');
    if i < chars.len() && is_num(chars[i]) {
        let start = i;
        while i < chars.len() && is_num(chars[i]) && i - start < 3 {
            i += 1;
        }
        let s: String = chars[start..i].iter().collect();
        return Some((i, cn_number_to_arabic(&s)?));
    }
    None
}

/// 楼层写法归一（旧版 normalizeFloorText 原样移植）：
/// 一层→1F、地下一层→B1、第2层→2F、B1层→B1、首层→1F；「X号楼」「两楼之间」不动。
fn normalize_floor_text(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars_starts_with(&chars, i, "首层") {
            out.push_str("1F");
            i += 2;
            continue;
        }
        let mut done = false;
        // B1层 / b1 → B1
        if chars[i] == 'B' || chars[i] == 'b' {
            let j = skip_spaces(&chars, i + 1);
            if let Some((k, v)) = parse_num_token(&chars, j, true) {
                let mut end = skip_spaces(&chars, k);
                if end < chars.len() && chars[end] == '层' {
                    end += 1;
                }
                out.push('B');
                out.push_str(&v.to_string());
                i = end;
                done = true;
            }
        }
        if done {
            continue;
        }
        // 地下室/地下/负 + 第?num + 层/楼 → Bn
        for prefix in ["地下室", "地下", "负"] {
            if !chars_starts_with(&chars, i, prefix) {
                continue;
            }
            let p = prefix.chars().count();
            let mut j = skip_spaces(&chars, i + p);
            let mut has_di = false;
            if j < chars.len() && chars[j] == '第' {
                j += 1;
                has_di = true;
                j = skip_spaces(&chars, j);
            }
            let _ = has_di;
            if let Some((k, v)) = parse_num_token(&chars, j, false) {
                let k = skip_spaces(&chars, k);
                let floor_char = k < chars.len() && chars[k] == '层';
                let building_char = k < chars.len()
                    && chars[k] == '楼'
                    && !(k + 1 < chars.len() && chars[k + 1] == '号');
                if floor_char || building_char {
                    out.push('B');
                    out.push_str(&v.to_string());
                    i = k + 1;
                    done = true;
                    break;
                }
            }
        }
        if done {
            continue;
        }
        // 地上 / 第? + num + F/层/楼 → nF
        let mut j = i;
        let mut ground = false;
        if chars_starts_with(&chars, j, "地上") {
            j += 2;
            ground = true;
            j = skip_spaces(&chars, j);
        }
        if j < chars.len() && chars[j] == '第' {
            j += 1;
            j = skip_spaces(&chars, j);
        }
        if let Some((k, v)) = parse_num_token(&chars, j, false) {
            let k = skip_spaces(&chars, k);
            if k < chars.len() && (chars[k] == 'F' || chars[k] == 'f') {
                let mut end = k + 1;
                if end < chars.len() && chars[end] == '层' {
                    end += 1;
                }
                out.push_str(&format!("{v}F"));
                i = end;
                done = true;
            } else if k < chars.len() && chars[k] == '层' {
                out.push_str(&format!("{v}F"));
                i = k + 1;
                done = true;
            } else if k < chars.len()
                && chars[k] == '楼'
                && !(k + 1 < chars.len() && chars[k + 1] == '号')
            {
                let raw: String = chars[i..=k].iter().collect();
                let after: String = chars[k + 1..].iter().take(4).collect();
                let keep = !ground && raw.trim() == "两楼" && after.trim_start().starts_with("之间");
                if !keep {
                    out.push_str(&format!("{v}F"));
                    i = k + 1;
                    done = true;
                }
            }
        }
        if done {
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn clean_problem_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut seps = String::new();
    for ch in text.trim().chars() {
        if matches!(ch, '、' | '，' | ',' | '；' | ';' | '。' | '.') {
            seps.push(ch);
        } else {
            if seps.chars().count() >= 2 {
                out.push('；');
            } else {
                out.push_str(&seps);
            }
            seps.clear();
            out.push(ch);
        }
    }
    out.trim().to_string()
}

/// 承租问题拆分：拆分后每条做楼层归一（一层→1F 等），供承租走访使用。
fn split_tenant_problem_text(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for item in split_problem_text(text) {
        let cleaned = clean_problem_text(&item);
        if cleaned.is_empty() {
            continue;
        }
        let normalized = normalize_floor_text(&cleaned);
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    out
}

fn split_names(text: &str) -> Vec<String> {
    text.split(|c: char| matches!(c, '、' | ',' | '，' | '\n' | '\r') || c.is_whitespace())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn split_problem_text(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.split(['\n', '\r']) {
        for part in line.split(['；', ';', '。', '、', '，', ',']) {
            let item = part.trim();
            if !item.is_empty() {
                out.push(item.to_string());
            }
        }
    }
    out
}

/// 系统状态重算：有异常项一定不是「正常」；没有异常项才沿用原状态（新系统默认正常）。
/// 与数据层 build_system_rows 保持一致，保存后界面立刻显示正确状态。
fn system_ok_after_save(prev_ok: Option<bool>, finding_count: usize) -> bool {
    finding_count == 0 && prev_ok.unwrap_or(true)
}

/// 对话框打开时记下的巡检关键字段；保存时若内存里这条记录变了，说明期间有同步/恢复写入。
#[derive(Clone, PartialEq, Debug)]
struct InspectionSnapshot {
    date: String,
    extra: Vec<String>,
    handling: String,
    systems: Vec<(String, bool, Vec<(String, String, bool)>)>,
}

fn inspection_snapshot_from(
    date: &str,
    extra: &[String],
    handling: &str,
    systems: &[data::SystemRow],
) -> InspectionSnapshot {
    InspectionSnapshot {
        date: date.to_string(),
        extra: extra.to_vec(),
        handling: handling.to_string(),
        systems: systems
            .iter()
            .map(|s| {
                (
                    s.name.clone(),
                    s.ok,
                    s.findings
                        .iter()
                        .map(|f| (f.id.clone(), f.desc.clone(), f.base))
                        .collect(),
                )
            })
            .collect(),
    }
}

fn inspection_snapshot_now(app: &App, id: &str) -> Option<InspectionSnapshot> {
    let row = app.data.inspections.iter().find(|r| r.id == id)?;
    Some(inspection_snapshot_from(&row.date, &row.extra_dates, &row.handling, &row.systems))
}

/// 走访编辑对话框的同类快照。
#[derive(Clone, PartialEq, Debug)]
struct VisitSnapshot {
    date: String,
    status: String,
    advice: String,
    advice_src: String,
    issues: Vec<(String, String, bool)>,
}

fn visit_snapshot_from(
    date: &str,
    status: &str,
    advice: &str,
    advice_src: &str,
    issues: &[data::IssueItem],
) -> VisitSnapshot {
    VisitSnapshot {
        date: date.to_string(),
        status: status.to_string(),
        advice: advice.to_string(),
        advice_src: advice_src.to_string(),
        issues: issues
            .iter()
            .map(|i| (i.id.clone(), i.desc.clone(), i.base))
            .collect(),
    }
}

fn visit_snapshot_now(app: &App, id: &str) -> Option<VisitSnapshot> {
    let row = app.data.visits.iter().find(|r| r.id == id)?;
    Some(visit_snapshot_from(
        &row.date,
        &row.status,
        &row.advice,
        &row.advice_src,
        &row.issues,
    ))
}

/// 保存整份巡检：日期/补测/处理情况 + 系统清单 + 异常项增删改（同一事务）。
fn save_inspection_edit_full(
    inspection_id: &str,
    date: String,
    extra_dates: String,
    handling: String,
    systems: Vec<EditSystem>,
) -> Result<(), String> {
    let date = date.trim().to_string();
    let handling = handling.trim().to_string();
    if !date.is_empty() && !valid_date(&date) {
        return Err("日期格式应为 YYYY-MM-DD".to_string());
    }
    check_len("处理情况", &handling, 500)?;
    let extra_list = split_names(&extra_dates);
    for d in &extra_list {
        if !valid_date(d) {
            return Err(format!("补测日期格式应为 YYYY-MM-DD：{d}"));
        }
    }
    let names: Vec<String> = systems.iter().map(|s| s.name.clone()).collect();
    let systems_json = serde_json::to_string(&names).map_err(|e| e.to_string())?;
    let mut saves: Vec<itm_store::FindingSave> = Vec::new();
    for system in &systems {
        for f in &system.findings {
            if f.deleted {
                if f.base {
                    saves.push(itm_store::FindingSave {
                        id: f.id.clone(),
                        system: String::new(),
                        desc: String::new(),
                        deleted: true,
                        overlay: true,
                    });
                } else {
                    saves.push(itm_store::FindingSave {
                        id: f.id.clone(),
                        system: String::new(),
                        desc: String::new(),
                        deleted: true,
                        overlay: false,
                    });
                }
                continue;
            }
            if f.base {
                // 导入基线：没改就不写，避免把原异常当成新增再插一遍。
                let changed = f.desc != f.original_desc || system.name != f.original_system;
                if changed {
                    saves.push(itm_store::FindingSave {
                        id: f.id.clone(),
                        system: system.name.clone(),
                        desc: f.desc.clone(),
                        deleted: false,
                        overlay: true,
                    });
                }
            } else {
                // 本机新增：只在内容真改过时才写。每次保存都重写一遍会向同步日志灌入
                // 大量无意义操作，还会覆盖对方在对话框打开期间对这条异常做的修改。
                if f.desc != f.original_desc || system.name != f.original_system {
                    saves.push(itm_store::FindingSave {
                        id: f.id.clone(),
                        system: system.name.clone(),
                        desc: f.desc.clone(),
                        deleted: false,
                        overlay: false,
                    });
                }
            }
        }
    }
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        let Some(store) = app.data.store.as_mut() else {
            return Err(app
                .data
                .store_error
                .clone()
                .unwrap_or_else(|| "数据库未打开".to_string()));
        };
        store.save_inspection_full(
            inspection_id,
            &date,
            &handling,
            &extra_list.join("、"),
            Some(&systems_json),
            &saves,
        )?;
        // 更新内存行
        if let Some(row) = app.data.inspections.iter_mut().find(|r| r.id == inspection_id) {
            row.date = date;
            row.extra_dates = extra_list;
            row.handling = handling;
            let prev_ok: std::collections::BTreeMap<String, bool> =
                row.systems.iter().map(|s| (s.name.clone(), s.ok)).collect();
            let mut rows = Vec::new();
            for system in &systems {
                let findings: Vec<data::FindingItem> = system
                    .findings
                    .iter()
                    .filter(|f| !f.deleted)
                    .map(|f| data::FindingItem {
                        id: f.id.clone(),
                        system: system.name.clone(),
                        desc: f.desc.clone(),
                        base: f.base,
                    })
                    .collect();
                let ok = system_ok_after_save(
                    prev_ok.get(&system.name).copied(),
                    findings.len(),
                );
                rows.push(data::SystemRow { name: system.name.clone(), findings, ok });
            }
            row.systems = rows;
        }
        app.data.rebuild_ledger();
        app.data.inspections.sort_by_cached_key(|a| {
            (
                std::cmp::Reverse(sort_key(&a.date, &a.month)),
                std::cmp::Reverse(date_key(&a.month)),
                crate::sort::natural(&a.building),
            )
        });
        app.rows_cache = None;
        app.diag = None;
        app.status = Some(("巡检记录已保存".to_string(), true));
        drop(app);
        op_log(&format!("保存巡检记录 {inspection_id}"));
        Ok(())
    })
}

struct EditCtx {
    parent: HWND,
    key: String,
    source_kind: data::LedgerSource,
    source_ref: String,
    remark: HWND,
    repairer: HWND,
    close_date: HWND,
    staff_chips: Vec<String>,
    font: HFONT,
    /// 打开时三个可编辑字段的初始值，关闭前用来判断是否有未保存修改。
    initial: (String, String, String),
}

thread_local! {
    static EDIT: RefCell<Option<EditCtx>> = const { RefCell::new(None) };
}

/// 台账编辑：当前控件内容与打开时快照不一致，说明有未保存修改。
unsafe fn edit_has_unsaved() -> bool {
    EDIT.with(|slot| {
        slot.borrow().as_ref().is_some_and(|ctx| {
            let (close, repairer, remark) = &ctx.initial;
            unsafe {
                read_text(ctx.close_date) != *close
                    || read_text(ctx.repairer) != *repairer
                    || read_text(ctx.remark) != *remark
            }
        })
    })
}

/// 关闭前确认：有未保存修改时问一句，默认「否」（留在对话框里）。
/// 与保存时的「同步导致数据变化」确认是两回事，不会重复弹窗。
unsafe fn edit_confirm_discard(hwnd: HWND) -> bool {
    if !edit_has_unsaved() {
        return true;
    }
    message_box(
        hwnd,
        &HSTRING::from("刚填的销号日期、整改人或备注还没保存，确定放弃这些修改吗？"),
        w!("未保存的修改"),
        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
    ) == IDYES
}

fn save_ledger_edit(
    key: &str,
    remark: String,
    repairer: String,
    close_date: String,
) -> Result<(), String> {
    let remark = remark.trim().to_string();
    let repairer = repairer.trim().to_string();
    let close_date = close_date.trim().to_string();
    check_len("备注", &remark, 500)?;
    check_len("整改人", &repairer, 100)?;
    if !repairer.is_empty() && split_names(&repairer).len() > 2 {
        return Err("整改人最多两人，请用空格分隔。".to_string());
    }
    if !close_date.is_empty() && !valid_date(&close_date) {
        return Err("销号日期格式应为 YYYY-MM-DD（或留空）".to_string());
    }
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        if !close_date.is_empty() {
            if let Some(row) = app.data.ledger.iter().find(|r| r.source_key == key) {
                if !row.found_date.trim().is_empty()
                    && date_key(&close_date) < date_key(&row.found_date)
                {
                    return Err(format!("销号日期不能早于发现日期 {}", row.found_date));
                }
            }
        }
        app.data.save_edit(key, remark.clone(), repairer, close_date)?;
        if !remark.is_empty() {
            let _ = app.data.ensure_note(&remark);
        }
        app.diag = None;
        app.status = Some(("台账已保存".to_string(), true));
        drop(app);
        op_log(&format!("保存台账 {}", key));
        Ok(())
    })
}

/// 台账编辑：来源事实只读，只改销号日期 / 整改人 / 备注。
unsafe fn open_ledger_edit(parent: HWND, key: String) {
    if EDIT.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let snapshot = APP.with(|slot| {
        let app = slot.borrow();
        app.data.ledger.iter().find(|r| r.source_key == key).cloned()
    });
    let Some(row) = snapshot else {
        return;
    };
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        660.0,
        452.0,
        base_scale,
        dpi,
    );
    let title = format!("台账 · {} · {}", row.building, row.desc.chars().take(18).collect::<String>());
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmEditDialog"),
        &HSTRING::from(title),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let label = |text: PCWSTR, left: f32, top: f32, width: f32| {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            text,
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
            sx(left),
            sx(top - 4.0),
            sx(width),
            sx(28.0),
            dialog,
            None,
            instance,
            None,
        )
    };
    // 来源事实（只读，两行：元信息 / 描述）
    let src_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0
                | WS_VISIBLE.0
                | WS_VSCROLL.0
                | ES_READONLY as u32
                | ES_MULTILINE as u32
                | ES_WANTRETURN as u32
                | ES_AUTOVSCROLL as u32,
        ),
        sx(24.0),
        sx(58.0),
        sx(612.0),
        sx(48.0),
        dialog,
        None,
        instance,
        None,
    );
    let _ = SetWindowTextW(
        src_edit,
        &HSTRING::from(format!(
            "{} · {} · {}\r\n{}",
            row.found_date,
            row.source_kind.label(),
            if row.system.is_empty() { "承租单位".to_string() } else { row.system.clone() },
            row.desc
        )),
    );
    let l_src = label(w!("来源记录"), 24.0, 34.0, 90.0);
    let l_close = label(w!("销号日期"), 24.0, 118.0, 80.0);
    let close_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(104.0),
        sx(114.0),
        sx(160.0),
        sx(30.0),
        dialog,
        HMENU(101),
        instance,
        None,
    );
    let _ = SetWindowTextW(close_edit, &HSTRING::from(row.close_date.clone()));
    set_edit_cue(close_edit, "YYYY-MM-DD（可留空）");
    let l_repairer = label(w!("整改人"), 292.0, 118.0, 60.0);
    let repairer_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(354.0),
        sx(114.0),
        sx(180.0),
        sx(30.0),
        dialog,
        HMENU(102),
        instance,
        None,
    );
    let _ = SetWindowTextW(repairer_edit, &HSTRING::from(row.repairer.clone()));
    set_edit_cue(repairer_edit, "最多两人，空格分隔");
    let pick_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("选人"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(544.0),
        sx(114.0),
        sx(92.0),
        sx(30.0),
        dialog,
        HMENU(7),
        instance,
        None,
    );
    let l_remark = label(w!("备注"), 24.0, 170.0, 60.0);
    let remark_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(104.0),
        sx(166.0),
        sx(532.0),
        sx(30.0),
        dialog,
        HMENU(103),
        instance,
        None,
    );
    let _ = SetWindowTextW(remark_edit, &HSTRING::from(row.remark.clone()));
    let note_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("常用语"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(24.0),
        sx(206.0),
        sx(100.0),
        sx(30.0),
        dialog,
        HMENU(4),
        instance,
        None,
    );
    let hint = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(24.0),
        sx(244.0),
        sx(612.0),
        sx(60.0),
        dialog,
        None,
        instance,
        None,
    );
    let source_hint = if row.source_kind == data::LedgerSource::Manual {
        "这是手工台账，修改不会影响任何检查记录。".to_string()
    } else {
        format!(
            "来自「{}」的记录：问题事实只读，只能登记销号日期、整改人和备注。",
            row.source_kind.label()
        )
    };
    let _ = SetWindowTextW(hint, &HSTRING::from(source_hint));
    let go_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("去原记录查看"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(24.0),
        sx(324.0),
        sx(130.0),
        sx(34.0),
        dialog,
        HMENU(5),
        instance,
        None,
    );
    if row.source_kind == data::LedgerSource::Manual {
        let _ = ShowWindow(go_btn, SW_HIDE);
    }
    let save = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("保存"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(318.0),
        sx(380.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(436.0),
        sx(380.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    let delete = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("删除"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(24.0),
        sx(380.0),
        sx(100.0),
        sx(38.0),
        dialog,
        HMENU(6),
        instance,
        None,
    );
    if row.source_kind != data::LedgerSource::Manual {
        let _ = ShowWindow(delete, SW_HIDE);
    }
    for handle in [
        l_src, l_close, l_repairer, l_remark, src_edit, close_edit, repairer_edit, pick_btn,
        remark_edit, note_btn, hint, go_btn, save, cancel, delete,
    ] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    style_dialog_controls(dialog);
    EDIT.with(|slot| {
        *slot.borrow_mut() = Some(EditCtx {
            parent,
            key,
            source_kind: row.source_kind,
            source_ref: row.source_ref.clone(),
            remark: remark_edit,
            repairer: repairer_edit,
            close_date: close_edit,
            font,
            staff_chips: Vec::new(),
            initial: (row.close_date.clone(), row.repairer.clone(), row.remark.clone()),
        });
    });
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(close_edit);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn edit_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let Some((key, remark, repairer, close_date)) = EDIT.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| {
                        (
                            ctx.key.clone(),
                            read_text(ctx.remark),
                            read_text(ctx.repairer),
                            read_text(ctx.close_date),
                        )
                    })
                }) else {
                    return LRESULT(0);
                };
                match save_ledger_edit(&key, remark, repairer, close_date) {
                    Ok(()) => {
                        let _ = DestroyWindow(hwnd);
                    }
                    Err(e) => {
                        message_box(
                            hwnd,
                            &HSTRING::from(format!("保存失败：{e}")),
                            w!("保存失败"),
                            MB_OK | MB_ICONERROR,
                        );
                    }
                }
            } else if id == 2 {
                if edit_confirm_discard(hwnd) {
                    let _ = DestroyWindow(hwnd);
                }
            } else if id == 7 {
                let (staff, existing) = EDIT.with(|slot| {
                    let borrow = slot.borrow();
                    (
                        APP.with(|app| app.borrow().data.staff.clone()),
                        borrow
                            .as_ref()
                            .map(|ctx| read_text(ctx.repairer))
                            .unwrap_or_default(),
                    )
                });
                let mut pool = staff;
                for name in split_names(&existing) {
                    if !pool.contains(&name) {
                        pool.push(name);
                    }
                }
                if let Some(choice) = choose_from_list(hwnd, "选择整改人", &pool) {
                    let current = EDIT.with(|slot| {
                        slot.borrow().as_ref().map(|ctx| read_text(ctx.repairer)).unwrap_or_default()
                    });
                    let mut names = split_names(&current);
                    if !names.contains(&choice) {
                        if names.len() >= 2 {
                            message_box(
                                hwnd,
                                &HSTRING::from("整改人最多两人。"),
                                w!("提示"),
                                MB_OK | MB_ICONWARNING,
                            );
                            return LRESULT(0);
                        }
                        names.push(choice);
                    }
                    EDIT.with(|slot| {
                        if let Some(ctx) = slot.borrow().as_ref() {
                            let _ = SetWindowTextW(ctx.repairer, &HSTRING::from(names.join(" ")));
                        }
                    });
                }
            } else if id == 4 {
                let notes = APP.with(|slot| slot.borrow().data.note_library.clone());
                if let Some(choice) = open_search_list(hwnd, "备注常用语（输入筛选）", &notes) {
                    EDIT.with(|slot| {
                        if let Some(ctx) = slot.borrow().as_ref() {
                            let _ = SetWindowTextW(ctx.remark, &HSTRING::from(choice));
                        }
                    });
                }
            } else if id == 5 {
                let (kind, source_ref, parent) = EDIT.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|ctx| (ctx.source_kind, ctx.source_ref.clone(), ctx.parent))
                        .unwrap_or((data::LedgerSource::Manual, String::new(), hwnd))
                });
                // 「去原记录查看」也会关掉本对话框，刚填的销号日期/备注不能悄悄丢掉。
                if !edit_confirm_discard(hwnd) {
                    return LRESULT(0);
                }
                let _ = DestroyWindow(hwnd);
                match kind {
                    data::LedgerSource::Fire => unsafe {
                        open_inspection_edit_dialog(parent, source_ref);
                    },
                    data::LedgerSource::Tenant => unsafe {
                        open_tenant_edit_dialog(parent, source_ref);
                    },
                    data::LedgerSource::Manual => {}
                }
            } else if id == 6 {
                let Some(key) = EDIT.with(|slot| slot.borrow().as_ref().map(|ctx| ctx.key.clone()))
                else {
                    return LRESULT(0);
                };
                let answer = message_box(
                    hwnd,
                    &HSTRING::from("确定删除这条手工台账？删除后无法恢复。"),
                    w!("确认删除"),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                );
                if answer == IDYES {
                    let result = APP.with(|slot| {
                        let mut app = slot.borrow_mut();
                        let r = app.data.delete_manual_ledger(&key);
                        if r.is_ok() {
                            app.rows_cache = None;
                            app.status = Some(("手工台账已删除".to_string(), true));
                        }
                        r
                    });
                    match result {
                        Ok(()) => {
                            let _ = DestroyWindow(hwnd);
                        }
                        Err(e) => {
                            message_box(hwnd, &HSTRING::from(e), w!("删除失败"), MB_OK | MB_ICONERROR);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // Esc / 右上角 X 同样要拦：默认「否」即留在对话框里，避免误丢未保存内容。
            if edit_confirm_discard(hwnd) {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            EDIT.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn read_text(hwnd: HWND) -> String {
    let len = SendMessageW(hwnd, WM_GETTEXTLENGTH, WPARAM(0), LPARAM(0)).0.max(0) as usize;
    if len == 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len + 1];
    let n = SendMessageW(
        hwnd,
        WM_GETTEXT,
        WPARAM(buf.len()),
        LPARAM(buf.as_mut_ptr() as isize),
    )
    .0
    .max(0) as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

unsafe fn open_manual_dialog(parent: HWND) {
    if MANUAL.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        700.0,
        380.0,
        base_scale,
        dpi,
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmManualDialog"),
        w!("新增台账（手工补录）"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let label = |text: PCWSTR, top: f32| {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            text,
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
            sx(24.0),
            sx(top - 4.0),
            sx(88.0),
            sx(28.0),
            dialog,
            None,
            instance,
            None,
        )
    };
    let edit = |id: usize, top: f32, height: f32, multiline: bool| {
        let style = if multiline {
            WINDOW_STYLE(
                WS_CHILD.0
                    | WS_VISIBLE.0
                    | WS_TABSTOP.0
                    | WS_VSCROLL.0
                    | ES_MULTILINE as u32
                    | ES_WANTRETURN as u32
                    | ES_AUTOVSCROLL as u32,
            )
        } else {
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32)
        };
        CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("EDIT"),
            w!(""),
            style,
            sx(116.0),
            sx(top),
            sx(470.0),
            sx(height),
            dialog,
            HMENU(id as isize),
            instance,
            None,
        )
    };
    let l1 = label(w!("楼栋/单位"), 28.0);
    let l2 = label(w!("月份"), 78.0);
    let l3 = label(w!("发现日期"), 128.0);
    let l4 = label(w!("系统"), 178.0);
    let l5 = label(w!("问题描述"), 228.0);
    let building_edit = edit(201, 24.0, 30.0, false);
    let pick_building = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("选楼栋"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(592.0),
        sx(24.0),
        sx(84.0),
        sx(30.0),
        dialog,
        HMENU(206),
        instance,
        None,
    );
    let month_edit = edit(202, 74.0, 30.0, false);
    let date_edit = edit(203, 124.0, 30.0, false);
    let system_edit = edit(204, 174.0, 30.0, false);
    let desc_edit = edit(205, 224.0, 90.0, true);
    let save = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("保存"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(490.0),
        sx(324.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(610.0),
        sx(324.0),
        sx(66.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [l1, l2, l3, l4, l5, building_edit, pick_building, month_edit, date_edit, system_edit, desc_edit, save, cancel] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    let (today_month, today_date) = today_strings();
    let _ = SetWindowTextW(month_edit, &HSTRING::from(today_month.clone()));
    let _ = SetWindowTextW(date_edit, &HSTRING::from(today_date.clone()));
    set_edit_cue(building_edit, "楼栋或承租单位名称");
    set_edit_cue(month_edit, "YYYY-MM");
    set_edit_cue(date_edit, "YYYY-MM-DD");
    MANUAL.with(|slot| {
        *slot.borrow_mut() = Some(ManualCtx {
            parent,
            values: [
                String::new(),
                today_month,
                today_date,
                String::new(),
                String::new(),
            ],
            font,
        });
    });
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(building_edit);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn manual_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 206 {
                let (buildings, tenants) = APP.with(|slot| {
                    let app = slot.borrow();
                    (
                        app.data.buildings.iter().map(|b| b.name.clone()).collect::<Vec<_>>(),
                        app.data.tenant_names.clone(),
                    )
                });
                let mut pool = buildings;
                for t in tenants {
                    if !pool.contains(&t) {
                        pool.push(t);
                    }
                }
                if let Some(choice) = choose_from_list(hwnd, "选择楼栋/单位", &pool) {
                    let edit = GetDlgItem(hwnd, 201);
                    if edit.0 != 0 {
                        let _ = SetWindowTextW(edit, &HSTRING::from(choice));
                    }
                }
                return LRESULT(0);
            }
            if id == 1 {
                let values = MANUAL.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| {
                        (
                            read_text(GetDlgItem(hwnd, 201)),
                            read_text(GetDlgItem(hwnd, 202)),
                            read_text(GetDlgItem(hwnd, 203)),
                            read_text(GetDlgItem(hwnd, 204)),
                            read_text(GetDlgItem(hwnd, 205)),
                        )
                    })
                });
                let Some((building, month, date, system, desc)) = values else {
                    return LRESULT(0);
                };
                // 手填楼栋名带首尾空格时先去掉再匹配，避免误报「必须从列表中选择」。
                let building = building.trim().to_string();
                let known = APP.with(|slot| {
                    let app = slot.borrow();
                    app.data.buildings.iter().any(|b| b.name == building)
                        || app.data.tenant_names.iter().any(|t| t == &building)
                });
                if !building.is_empty() && !known {
                    message_box(
                        hwnd,
                        &HSTRING::from("楼栋名称必须从列表中选择（点「选楼栋」）。"),
                        w!("请选择楼栋"),
                        MB_OK | MB_ICONWARNING,
                    );
                    return LRESULT(0);
                }
                let (project, project_id) =
                    APP.with(|slot| slot.borrow().data.project_for_building(&building));
                // 手工补录支持一次粘贴多条：按换行/分号/顿号/逗号拆分；
                // 拆出多条时先确认，避免把一条含逗号的描述静默拆成多条台账。
                let items = split_problem_text(&desc);
                let items = if items.is_empty() { vec![desc.clone()] } else { items };
                let items = if items.len() > 1 {
                    let preview: Vec<String> = items.iter().take(6).map(|s| format!("· {s}")).collect();
                    let more = if items.len() > 6 {
                        format!("\n…等 {} 条", items.len())
                    } else {
                        String::new()
                    };
                    let answer = message_box(
                        hwnd,
                        &HSTRING::from(format!(
                            "这段描述按标点可拆成 {} 条台账：\n\n{}{}\n\n要拆成多条吗？选「否」将作为一条保存。",
                            items.len(),
                            preview.join("\n"),
                            more
                        )),
                        w!("确认拆分"),
                        MB_YESNOCANCEL | MB_ICONQUESTION | MB_DEFBUTTON1,
                    );
                    if answer == IDCANCEL {
                        return LRESULT(0);
                    }
                    if answer == IDYES {
                        items
                    } else {
                        vec![desc.clone()]
                    }
                } else {
                    items
                };
                let mut failed: Vec<(String, String)> = Vec::new();
                let mut ok_count = 0;
                for item in &items {
                    match save_manual_entry(
                        &project,
                        &project_id,
                        building.clone(),
                        month.clone(),
                        system.clone(),
                        item.clone(),
                        date.clone(),
                    ) {
                        Ok(()) => ok_count += 1,
                        Err(e) => failed.push((item.clone(), e)),
                    }
                }
                if ok_count == 0 {
                    message_box(
                        hwnd,
                        &HSTRING::from(batch_failure_list(&failed)),
                        w!("新增失败"),
                        MB_OK | MB_ICONERROR,
                    );
                } else {
                    APP.with(|slot| {
                        slot.borrow_mut().status = Some((
                            format!("已新增 {ok_count} 条手工台账{}", if failed.is_empty() { String::new() } else { format!("，{} 条失败", failed.len()) }),
                            failed.is_empty(),
                        ));
                    });
                    // 部分失败不能只在状态栏显示数字：弹清单说明哪几条、为什么。
                    if !failed.is_empty() {
                        message_box(
                            hwnd,
                            &HSTRING::from(format!(
                                "已新增 {ok_count} 条，以下 {} 条失败：\n\n{}",
                                failed.len(),
                                batch_failure_list(&failed)
                            )),
                            w!("部分新增失败"),
                            MB_OK | MB_ICONWARNING,
                        );
                    }
                    let _ = DestroyWindow(hwnd);
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            MANUAL.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn open_inspection_dialog(parent: HWND) {
    if INSPECTION.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        620.0,
        260.0,
        base_scale,
        dpi,
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmInspectionDialog"),
        w!("新增楼栋巡检"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let label = |text: PCWSTR, top: f32| {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            text,
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
            sx(24.0),
            sx(top - 4.0),
            sx(88.0),
            sx(28.0),
            dialog,
            None,
            instance,
            None,
        )
    };
    let (today_month, today_date) = today_strings();
    let l1 = label(w!("楼栋"), 28.0);
    let l2 = label(w!("月份"), 78.0);
    let l3 = label(w!("巡检日期"), 128.0);
    let building_combo = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("COMBOBOX"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | CBS_DROPDOWN as u32),
        sx(116.0),
        sx(24.0),
        sx(470.0),
        sx(280.0),
        dialog,
        HMENU(301),
        instance,
        None,
    );
    let month_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(116.0),
        sx(74.0),
        sx(470.0),
        sx(30.0),
        dialog,
        HMENU(302),
        instance,
        None,
    );
    let date_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(116.0),
        sx(124.0),
        sx(470.0),
        sx(30.0),
        dialog,
        HMENU(303),
        instance,
        None,
    );
    let save = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("保存"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(370.0),
        sx(170.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(490.0),
        sx(170.0),
        sx(96.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [l1, l2, l3, building_combo, month_edit, date_edit, save, cancel] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    let names = APP.with(|slot| {
        slot.borrow()
            .data
            .buildings
            .iter()
            .map(|b| b.name.clone())
            .collect::<Vec<_>>()
    });
    for name in &names {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(building_combo, CB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    }
    if !names.is_empty() {
        let _ = SetWindowTextW(building_combo, &HSTRING::from(names[0].clone()));
    }
    let _ = SetWindowTextW(month_edit, &HSTRING::from(today_month.clone()));
    let _ = SetWindowTextW(date_edit, &HSTRING::from(today_date.clone()));
    set_edit_cue(month_edit, "YYYY-MM");
    set_edit_cue(date_edit, "YYYY-MM-DD");
    INSPECTION.with(|slot| {
        *slot.borrow_mut() = Some(InspectionCtx {
            parent,
            values: [String::new(), String::new(), String::new(), String::new()],
            font,
        });
    });
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(building_combo);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn inspection_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let building = read_text(GetDlgItem(hwnd, 301));
                let month = read_text(GetDlgItem(hwnd, 302));
                let date = read_text(GetDlgItem(hwnd, 303));
                let (project, project_key) =
                    APP.with(|slot| slot.borrow().data.project_for_building(&building));
                let project_key = if project_key.is_empty() { project.clone() } else { project_key };
                match save_inspection_entry(
                    &project,
                    &project_key,
                    building,
                    month,
                    date,
                    String::new(),
                ) {
                    Ok(()) => {
                        let _ = DestroyWindow(hwnd);
                    }
                    Err(e) => {
                        message_box(
                            hwnd,
                            &HSTRING::from(e),
                            w!("新增失败"),
                            MB_OK | MB_ICONERROR,
                        );
                    }
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            INSPECTION.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn open_text_dialog(parent: HWND, title: &str, text: &str) {
    if TEXT_DIALOG.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        660.0,
        420.0,
        base_scale,
        dpi,
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmTextDialog"),
        &HSTRING::from(title),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let view_style = WINDOW_STYLE(
        WS_CHILD.0
            | WS_VISIBLE.0
            | WS_VSCROLL.0
            | ES_MULTILINE as u32
            | ES_READONLY as u32
            | ES_AUTOVSCROLL as u32,
    );
    let view = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        view_style,
        sx(24.0),
        sx(24.0),
        sx(612.0),
        sx(314.0),
        dialog,
        HMENU(901),
        instance,
        None,
    );
    let close = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("关闭"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(526.0),
        sx(358.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [view, close] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    style_dialog_controls(dialog);
    let _ = SendMessageW(view, 0x00C5, WPARAM(1_000_000), LPARAM(0)); // EM_SETLIMITTEXT
    let _ = SetWindowTextW(view, &HSTRING::from(crlf(text)));
    TEXT_DIALOG.with(|slot| *slot.borrow_mut() = Some(dialog));
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(close);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
    let _ = DeleteObject(HGDIOBJ(font.0));
}

unsafe extern "system" fn text_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            TEXT_DIALOG.with(|slot| *slot.borrow_mut() = None);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn wide_str(text: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    wide
}

unsafe fn quarantine_refresh_list(dialog: HWND) {
    let list = GetDlgItem(dialog, 101);
    let _ = SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    let rows = APP.with(|slot| slot.borrow().data.quarantine_rows.clone());
    for (index, q) in rows.iter().enumerate() {
        let item = format!(
            "{:02}  {} · {} · {} — {}",
            index + 1,
            if q.building.is_empty() { "未命名楼栋" } else { q.building.as_str() },
            q.month,
            if q.system.is_empty() { "未填写系统" } else { q.system.as_str() },
            q.desc
        );
        let wide = wide_str(&item);
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    }
    let count_text = if rows.is_empty() {
        "没有隔离待确认记录。".to_string()
    } else {
        format!("共 {} 行待确认，选中一行查看详情后点「转入台账」。", rows.len())
    };
    let _ = SetWindowTextW(GetDlgItem(dialog, 103), &HSTRING::from(count_text));
    quarantine_update_detail(dialog);
}

unsafe fn quarantine_update_detail(dialog: HWND) {
    let list = GetDlgItem(dialog, 101);
    let sel = SendMessageW(list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
    let detail = GetDlgItem(dialog, 102);
    if sel < 0 {
        let _ = SetWindowTextW(detail, &HSTRING::from("请在上方选择一条隔离记录查看隔离原因与原始字段。"));
        return;
    }
    let rows = APP.with(|slot| slot.borrow().data.quarantine_rows.clone());
    let Some(q) = rows.get(sel as usize) else {
        let _ = SetWindowTextW(detail, &HSTRING::from("请在上方选择一条隔离记录查看隔离原因与原始字段。"));
        return;
    };
    let kind_label = match q.kind.as_str() {
        "ambiguous_source" => "旧来源 ID 有歧义",
        "desc_mismatch" => "描述与源记录不一致",
        "unmatched_source" => "来源无法匹配",
        other => other,
    };
    let text = format!(
        "隔离类型：{kind_label}\r\n隔离原因：{reason}\r\n楼栋：{building}  月份：{month}  系统：{system}\r\n问题描述：{desc}\r\n发现日期：{date}  备注：{remark}  整改人：{repairer}\r\n销号日期：{close}  来源：{source}",
        reason = q.reason,
        building = q.building,
        month = q.month,
        system = q.system,
        desc = q.desc,
        date = q.found_date,
        remark = q.remark,
        repairer = q.repairer,
        close = q.close_date,
        source = q.source,
    );
    let _ = SetWindowTextW(detail, &HSTRING::from(text));
}

unsafe fn open_quarantine_dialog(parent: HWND) {
    if QUARANTINE_DIALOG.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        720.0,
        520.0,
        base_scale,
        dpi,
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmQuarantineDialog"),
        w!("隔离待确认台账"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let count = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!(""),
        WS_CHILD | WS_VISIBLE,
        sx(24.0),
        sx(20.0),
        sx(672.0),
        sx(24.0),
        dialog,
        HMENU(103),
        instance,
        None,
    );
    let list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_VSCROLL.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32,
        ),
        sx(24.0),
        sx(52.0),
        sx(672.0),
        sx(228.0),
        dialog,
        HMENU(101),
        instance,
        None,
    );
    let detail_style = WINDOW_STYLE(
        WS_CHILD.0
            | WS_VISIBLE.0
            | WS_VSCROLL.0
            | ES_MULTILINE as u32
            | ES_READONLY as u32
            | ES_AUTOVSCROLL as u32,
    );
    let detail = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        detail_style,
        sx(24.0),
        sx(292.0),
        sx(672.0),
        sx(136.0),
        dialog,
        HMENU(102),
        instance,
        None,
    );
    let transfer = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("转入台账"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(444.0),
        sx(458.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let close = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("关闭"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_PUSHBUTTON as u32,
        ),
        sx(586.0),
        sx(458.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [count, list, detail, transfer, close] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    style_dialog_controls(dialog);
    let _ = SendMessageW(detail, 0x00C5, WPARAM(1_000_000), LPARAM(0));
    QUARANTINE_DIALOG.with(|slot| *slot.borrow_mut() = Some(dialog));
    quarantine_refresh_list(dialog);
    let _ = SendMessageW(list, LB_SETCURSEL, WPARAM(0), LPARAM(0));
    quarantine_update_detail(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(list);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
    let _ = DeleteObject(HGDIOBJ(font.0));
}

fn confirm_quarantine_row(dialog: HWND) -> Result<(), String> {
    let list = unsafe { GetDlgItem(dialog, 101) };
    let sel = unsafe { SendMessageW(list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
    if sel < 0 {
        return Err("请先选择一条隔离记录".to_string());
    }
    let row = APP.with(|slot| {
        slot.borrow()
            .data
            .quarantine_rows
            .get(sel as usize)
            .cloned()
    });
    let Some(q) = row else {
        return Err("选中的隔离记录已不存在".to_string());
    };
    let answer = unsafe {
        message_box(
            dialog,
            &HSTRING::from(format!(
                "将把「{} · {} · {}」转入手工台账：\n{}\n\n确认继续？",
                q.building, q.month, q.system, q.desc
            )),
            w!("确认转入台账"),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        )
    };
    if answer != IDYES {
        return Ok(());
    }
    let id = new_manual_id();
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        let project = if q.project.is_empty() {
            app.data.project_name.clone()
        } else {
            q.project.clone()
        };
        let entry = ManualLedger {
            id: id.clone(),
            project,
            building: q.building.clone(),
            month: q.month.clone(),
            system: q.system.clone(),
            desc: q.desc.clone(),
            found_date: q.found_date.clone(),
        };
        let edit = LedgerEdit {
            remark: q.remark.clone(),
            repairer: q.repairer.clone(),
            close_date: q.close_date.clone(),
        };
        let project_id = app.data.project_key.clone();
        let Some(store) = app.data.store.as_mut() else {
            return Err(app
                .data
                .store_error
                .clone()
                .unwrap_or_else(|| "数据库未打开".to_string()));
        };
        store.confirm_quarantine_in_project(&q.id, &entry, &edit, &project_id)?;
        app.data.quarantine_rows.retain(|item| item.id != q.id);
        app.data.ledger.push(LedgerRow {
            source_key: format!("manual:{id}"),
            source_kind: data::LedgerSource::Manual,
            source_ref: id.clone(),
            building: q.building.clone(),
            month: q.month.clone(),
            system: q.system.clone(),
            desc: q.desc.clone(),
            found_date: q.found_date.clone(),
            remark: q.remark.clone(),
            repairer: q.repairer.clone(),
            close_date: q.close_date.clone(),
            source_deleted: false,
        });
        app.data.ledger.sort_by_cached_key(|a| {
            (
                std::cmp::Reverse(date_key(&a.month)),
                crate::sort::natural(&a.building),
                crate::sort::natural(&a.system),
            )
        });
        app.data.stats.ledger += 1;
        app.data.stats.quarantine = app.data.quarantine_rows.len();
        data::bump_rev();
        app.rows_cache = None;
        app.diag = None;
        app.status = Some(("隔离记录已转入台账".to_string(), true));
        Ok(())
    })
}

unsafe extern "system" fn quarantine_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            let notify = ((wparam.0 >> 16) & 0xffff) as u16;
            if id == 101 && notify == LBN_SELCHANGE as u16 {
                quarantine_update_detail(hwnd);
            } else if id == 1 {
                match confirm_quarantine_row(hwnd) {
                    Ok(()) => {
                        quarantine_refresh_list(hwnd);
                        if APP.with(|slot| slot.borrow().data.quarantine_rows.is_empty()) {
                            let _ = DestroyWindow(hwnd);
                        }
                    }
                    Err(e) => {
                        let text = HSTRING::from(e);
                        let _ = message_box(hwnd, &text, w!("转入失败"), MB_OK | MB_ICONERROR);
                    }
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            QUARANTINE_DIALOG.with(|slot| *slot.borrow_mut() = None);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn conflict_kind_label(kind: &str) -> &'static str {
    match kind {
        "ledger_override" => "台账人工字段",
        "photo_tombstone" => "照片删除",
        "ledger_manual" => "手工台账",
        "inspection" => "巡检记录",
        "inspection_system" => "巡检系统清单",
        "finding" => "隐患项",
        "tenant_visit" => "承租走访",
        "tenant_issue" => "走访问题",
        "building" => "楼栋",
        "tenant" => "承租单位",
        "project" => "项目信息",
        "system" => "系统配置",
        "person" => "人员",
        _ => "数据",
    }
}

fn conflict_field_label(field: &str) -> &'static str {
    match field {
        "remark" => "备注",
        "repairer" => "整改人",
        "close_date" => "销号日期",
        "found_date" => "发现日期",
        "date" => "日期",
        "handling" => "处理情况",
        "extra_dates" => "补测日期",
        "systems" => "系统配置",
        "systems_json" => "系统清单",
        "name" => "名称",
        "project_id" => "所属项目",
        "deleted" => "删除标记",
        "edit" => "编辑标记",
        "desc" => "描述",
        "system" => "系统",
        "advice" => "整改建议",
        "advice_src" => "整改建议来源",
        "items" => "词库内容",
        "reset" => "恢复内置标记",
        "kind" => "词库类型",
        "status" => "状态",
        "month" => "月份",
        "tenant" => "承租单位",
        "building" => "楼栋",
        "project" => "项目",
        "maint_unit" => "维保单位",
        "maint_people" => "维保人员",
        "tech_lead" => "技术负责人",
        "staff" => "人员库",
        "ignored_months" => "忽略楼栋",
        "ignored_tenants" => "忽略单位",
        "source_key" => "台账行标识",
        "inspection_id" => "巡检记录",
        "visit_id" => "走访记录",
        "overlay" => "覆盖标记",
        "project_key" => "项目标识",
        _ => "字段",
    }
}

fn conflict_short(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        text.to_string()
    } else {
        let mut out: String = chars.into_iter().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn conflict_entity_label(row: &itm_store::ConflictRow) -> String {
    // 稳定 UUID 迁移后 entity_key 多为 UUID；能查到名字时显示「名字（短ID）」，查不到再退回短 ID，
    // 避免冲突收件箱里全是无法辨认的十六进制串。
    let short = |s: &str| -> String { s.chars().take(8).collect() };
    let name = APP.with(|slot| {
        let app = slot.borrow();
        match row.kind.as_str() {
            "building" => app
                .data
                .buildings
                .iter()
                .find(|b| b.id == row.entity_key)
                .map(|b| b.name.clone()),
            "tenant" => app
                .data
                .tenant_names
                .iter()
                .find(|n| {
                    app.data
                        .tenant_ids
                        .get(*n)
                        .map(|id| id == &row.entity_key)
                        .unwrap_or(false)
                })
                .cloned(),
            "project" => {
                let is_current = app.data.project_key == row.entity_key;
                if is_current {
                    Some(app.data.project_name.clone())
                } else {
                    None
                }
            }
            _ => None,
        }
    });
    if let Some(name) = name.filter(|n| !n.trim().is_empty()) {
        return format!("{name}（{}）", short(&row.entity_key));
    }
    if row.kind == "building" || row.kind == "tenant" {
        if let Some((_, name)) = row.entity_key.split_once('|') {
            return name.to_string();
        }
    }
    short(&row.entity_key)
}

fn device_short(hex: &str) -> String {
    hex.chars().take(8).collect()
}

unsafe fn conflict_refresh_list(dialog: HWND) {
    let list = GetDlgItem(dialog, 101);
    let _ = SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    let rows = APP.with(|slot| slot.borrow().data.conflicts.clone());
    for (index, c) in rows.iter().enumerate() {
        let item = format!(
            "{:02}  {} · {}：当前「{}」／落败「{}」",
            index + 1,
            conflict_entity_label(c),
            conflict_field_label(&c.field),
            conflict_short(&c.winner_value, 26),
            conflict_short(&c.loser_value, 26),
        );
        let wide = wide_str(&item);
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    }
    let count_text = if rows.is_empty() {
        "没有待处理的冲突。".to_string()
    } else {
        format!("共 {} 条并发冲突，选中一条查看详情后选择处理方式。", rows.len())
    };
    let _ = SetWindowTextW(GetDlgItem(dialog, 103), &HSTRING::from(count_text));
    conflict_update_detail(dialog);
}

unsafe fn conflict_update_detail(dialog: HWND) {
    let list = GetDlgItem(dialog, 101);
    let sel = SendMessageW(list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
    let detail = GetDlgItem(dialog, 102);
    if sel < 0 {
        let _ = SetWindowTextW(
            detail,
            &HSTRING::from("请在上方选择一条冲突记录查看胜出值与落败值。"),
        );
        return;
    }
    let rows = APP.with(|slot| slot.borrow().data.conflicts.clone());
    let Some(c) = rows.get(sel as usize) else {
        let _ = SetWindowTextW(
            detail,
            &HSTRING::from("请在上方选择一条冲突记录查看胜出值与落败值。"),
        );
        return;
    };
    let text = format!(
        "实体：{}（{}）\r\n字段：{}\r\n\r\n当前胜出：{}\r\n  来自设备 {} · 第 {} 条操作\r\n并发落败：{}\r\n  来自设备 {} · 第 {} 条操作\r\n\r\n两端在互相看不到的情况下修改了同一字段，系统按「谁后改、哪台设备」确定当前胜出值。\r\n「采用落败值」会写入一条新的签名操作并同步给其他设备；「保留当前值」只在本地不再提示。",
        conflict_entity_label(c),
        conflict_kind_label(&c.kind),
        conflict_field_label(&c.field),
        c.winner_value,
        device_short(&c.winner_device),
        c.winner_seq,
        c.loser_value,
        device_short(&c.loser_device),
        c.loser_seq,
    );
    let _ = SetWindowTextW(detail, &HSTRING::from(text));
}

fn resolve_conflict_row(dialog: HWND, adopt: bool) -> Result<(), String> {
    let list = unsafe { GetDlgItem(dialog, 101) };
    let sel = unsafe { SendMessageW(list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
    if sel < 0 {
        return Err("请先选择一条冲突记录".to_string());
    }
    let row = APP.with(|slot| {
        slot.borrow()
            .data
            .conflicts
            .get(sel as usize)
            .cloned()
    });
    let Some(c) = row else {
        return Err("选中的冲突记录已不存在".to_string());
    };
    if adopt {
        let answer = unsafe {
            message_box(
                dialog,
                &HSTRING::from(format!(
                    "将采用落败值「{}」\n覆盖当前值「{}」，\n并生成新操作同步给其他设备。\n\n确认继续？",
                    conflict_short(&c.loser_value, 80),
                    conflict_short(&c.winner_value, 80),
                )),
                w!("采用落败值"),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            )
        };
        if answer != IDYES {
            return Ok(());
        }
    }
    let dir = APP.with(|slot| {
        let mut app = slot.borrow_mut();
        let Some(store) = app.data.store.as_mut() else {
            return Err(app
                .data
                .store_error
                .clone()
                .unwrap_or_else(|| "数据库未打开".to_string()));
        };
        store.resolve_conflict(
            &c.entity_id,
            &c.field,
            &c.loser_device,
            c.loser_seq,
            adopt,
        )?;
        let fresh = store
            .conflicts()
            .map_err(|e| format!("刷新冲突列表失败：{e}"))?;
        app.data.conflicts = fresh;
        Ok(app.data.dir.clone())
    })?;
    if adopt {
        // 采用落败值会改变投影数据：重新载入当前项目，让台账/报告立即反映新值。
        let fresh = Dataset::load(dir);
        APP.with(|slot| {
            let mut app = slot.borrow_mut();
            app.data = fresh;
            app.rows_cache = None;
            app.diag = None;
            app.status = Some(("已采用落败值并生成同步操作".to_string(), true));
        });
    } else {
        APP.with(|slot| {
            let mut app = slot.borrow_mut();
            data::bump_rev();
            app.rows_cache = None;
            app.diag = None;
            app.status = Some(("已保留当前值，不再提示该冲突".to_string(), true));
        });
    }
    Ok(())
}

unsafe fn open_conflict_dialog(parent: HWND) {
    if CONFLICT_DIALOG.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        780.0,
        560.0,
        base_scale,
        dpi,
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmConflictDialog"),
        w!("冲突收件箱"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let count = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!(""),
        WS_CHILD | WS_VISIBLE,
        sx(24.0),
        sx(20.0),
        sx(732.0),
        sx(24.0),
        dialog,
        HMENU(103),
        instance,
        None,
    );
    let list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_VSCROLL.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32,
        ),
        sx(24.0),
        sx(52.0),
        sx(732.0),
        sx(232.0),
        dialog,
        HMENU(101),
        instance,
        None,
    );
    let detail_style = WINDOW_STYLE(
        WS_CHILD.0
            | WS_VISIBLE.0
            | WS_VSCROLL.0
            | ES_MULTILINE as u32
            | ES_READONLY as u32
            | ES_AUTOVSCROLL as u32,
    );
    let detail = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        detail_style,
        sx(24.0),
        sx(296.0),
        sx(732.0),
        sx(158.0),
        dialog,
        HMENU(102),
        instance,
        None,
    );
    let adopt = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("采用落败值"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(360.0),
        sx(472.0),
        sx(128.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let keep = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("保留当前值"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_PUSHBUTTON as u32,
        ),
        sx(500.0),
        sx(472.0),
        sx(128.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    let close = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("关闭"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_PUSHBUTTON as u32,
        ),
        sx(640.0),
        sx(472.0),
        sx(116.0),
        sx(38.0),
        dialog,
        // ID 3 是自绘按钮的危险色（删除），关闭不该画成红色，改用 4。
        HMENU(4),
        instance,
        None,
    );
    for handle in [count, list, detail, adopt, keep, close] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    style_dialog_controls(dialog);
    let _ = SendMessageW(detail, 0x00C5, WPARAM(1_000_000), LPARAM(0));
    CONFLICT_DIALOG.with(|slot| *slot.borrow_mut() = Some(dialog));
    conflict_refresh_list(dialog);
    let _ = SendMessageW(list, LB_SETCURSEL, WPARAM(0), LPARAM(0));
    conflict_update_detail(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(list);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
    let _ = DeleteObject(HGDIOBJ(font.0));
}

unsafe extern "system" fn conflict_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            let notify = ((wparam.0 >> 16) & 0xffff) as u16;
            if id == 101 && notify == LBN_SELCHANGE as u16 {
                conflict_update_detail(hwnd);
            } else if id == 1 || id == 2 {
                match resolve_conflict_row(hwnd, id == 1) {
                    Ok(()) => {
                        conflict_refresh_list(hwnd);
                        if APP.with(|slot| slot.borrow().data.conflicts.is_empty()) {
                            let _ = DestroyWindow(hwnd);
                        }
                    }
                    Err(e) => {
                        let text = HSTRING::from(e);
                        let _ = message_box(hwnd, &text, w!("处理冲突失败"), MB_OK | MB_ICONERROR);
                    }
                }
            } else if id == 4 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            CONFLICT_DIALOG.with(|slot| *slot.borrow_mut() = None);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 编辑列表里系统标题行：状态异常但没登记描述，也不能显示成「正常」。
fn inspection_system_head(name: &str, ok: bool, finding_count: usize) -> String {
    if finding_count == 0 {
        if ok {
            format!("{name}  ·  正常")
        } else {
            format!("{name}  ·  异常（待补充描述）")
        }
    } else {
        format!("{name}  ·  异常 {finding_count} 项")
    }
}

unsafe fn inspection_edit_refresh(ctx: &InspectionEditCtx) {
    let list = ctx.list;
    let _ = SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    for system in &ctx.systems {
        let live: Vec<&EditFinding> = system.findings.iter().filter(|f| !f.deleted).collect();
        // 打开时记下的系统 ok 标志：第一批只修了保存后的重算，这里补上编辑列表的显示。
        let sys_ok = ctx
            .snapshot
            .systems
            .iter()
            .find(|(name, _, _)| name == &system.name)
            .map(|(_, ok, _)| *ok)
            .unwrap_or(true);
        let head = inspection_system_head(&system.name, sys_ok, live.len());
        let wide: Vec<u16> = head.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(
            list,
            LB_ADDSTRING,
            WPARAM(0),
            LPARAM(wide.as_ptr() as isize),
        );
        for finding in live {
            let line = format!("      · {}", finding.desc);
            let wide: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
            let _ = SendMessageW(
                list,
                LB_ADDSTRING,
                WPARAM(0),
                LPARAM(wide.as_ptr() as isize),
            );
        }
    }
}

/// 当前列表行对应的 (system, finding) 索引。
fn inspection_selected(ctx: &InspectionEditCtx) -> Option<(usize, Option<usize>)> {
    let sel = unsafe { SendMessageW(ctx.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
    if sel < 0 {
        return None;
    }
    let mut row = 0usize;
    let target = sel as usize;
    for (si, system) in ctx.systems.iter().enumerate() {
        let live = system.findings.iter().filter(|f| !f.deleted).count();
        if target == row {
            return Some((si, None));
        }
        row += 1;
        for (fi, f) in system.findings.iter().enumerate() {
            if f.deleted {
                continue;
            }
            if target == row {
                return Some((si, Some(fi)));
            }
            row += 1;
        }
        let _ = live;
    }
    None
}

struct FindingDialogCtx {
    parent: HWND,
    combo: HWND,
    desc: HWND,
    systems: Vec<String>,
    selected: usize,
    font: HFONT,
    allow_split: bool,
    result: Option<Vec<(String, String)>>,
}

thread_local! {
    static FINDING_DIALOG: RefCell<Option<FindingDialogCtx>> = const { RefCell::new(None) };
    static FINDING_RESULT: RefCell<Option<Vec<(String, String)>>> = const { RefCell::new(None) };
}

/// 添加/编辑异常项。返回 (系统, 描述) 列表；添加时支持整段粘贴自动拆分为多条。
unsafe fn open_finding_dialog(
    parent: HWND,
    systems: Vec<String>,
    initial: Option<(String, String)>,
    allow_split: bool,
) -> Option<Vec<(String, String)>> {
    if systems.is_empty() {
        message_box(
            parent,
            &HSTRING::from("本楼栋还没有系统，请先点「管理系统」添加。"),
            w!("提示"),
            MB_OK | MB_ICONWARNING,
        );
        return None;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return None;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        640.0,
        if allow_split { 360.0 } else { 300.0 },
        base_scale,
        dpi,
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmFindingDialog"),
        if initial.is_some() { w!("编辑异常项") } else { w!("添加异常项") },
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return None;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let label = |text: PCWSTR, top: f32| {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            text,
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
            sx(24.0),
            sx(top - 4.0),
            sx(88.0),
            sx(28.0),
            dialog,
            None,
            instance,
            None,
        )
    };
    let combo = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("COMBOBOX"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0,
        ),
        sx(24.0),
        sx(76.0),
        sx(592.0),
        sx(240.0),
        dialog,
        HMENU(11),
        instance,
        None,
    );
    let desc = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0
                | WS_VISIBLE.0
                | WS_TABSTOP.0
                | WS_VSCROLL.0
                | ES_MULTILINE as u32
                | ES_WANTRETURN as u32
                | ES_AUTOVSCROLL as u32,
        ),
        sx(24.0),
        sx(130.0),
        sx(592.0),
        sx(if allow_split { 150.0 } else { 90.0 }),
        dialog,
        HMENU(12),
        instance,
        None,
    );
    let save = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("确定"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(388.0),
        sx(if allow_split { 298.0 } else { 238.0 }),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(506.0),
        sx(if allow_split { 298.0 } else { 238.0 }),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    let l1 = label(w!("系统"), 24.0);
    let l2 = label(w!("异常项描述"), 96.0);
    let hint = if allow_split {
        "可整段粘贴：多条用换行、；、。、，分隔，保存时自动拆成多条"
    } else {
        "写清楼层、位置和现场处理结果"
    };
    let hint_label = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(24.0),
        sx(if allow_split { 282.0 } else { 222.0 }),
        sx(592.0),
        sx(20.0),
        dialog,
        None,
        instance,
        None,
    );
    let _ = SetWindowTextW(hint_label, &HSTRING::from(hint));
    for handle in [l1, l2, hint_label, combo, desc, save, cancel] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    for (index, name) in systems.iter().enumerate() {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(combo, CB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
        if let Some((init_system, _)) = &initial {
            if init_system == name {
                let _ = SendMessageW(combo, CB_SETCURSEL, WPARAM(index), LPARAM(0));
            }
        }
    }
    FINDING_RESULT.with(|slot| *slot.borrow_mut() = None);
    let mut selected = 0usize;
    if let Some((init_system, init_desc)) = &initial {
        let _ = SetWindowTextW(desc, &HSTRING::from(init_desc.clone()));
        selected = systems.iter().position(|s| s == init_system).unwrap_or(0);
        let _ = SendMessageW(combo, CB_SETCURSEL, WPARAM(selected), LPARAM(0));
    }
    style_dialog_controls(dialog);
    // 必须先统一样式再放宽上限，否则 style_child 会把 500 字上限覆盖回来。
    let _ = SendMessageW(desc, 0x00C5, WPARAM(4000), LPARAM(0));
    FINDING_DIALOG.with(|slot| {
        *slot.borrow_mut() = Some(FindingDialogCtx {
            parent,
            combo,
            desc,
            systems: systems.clone(),
            selected,
            font,
            allow_split,
            result: None,
        });
    });
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(desc);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let result = FINDING_RESULT.with(|slot| slot.borrow_mut().take());
    // font 已交给 FINDING_DIALOG，由它的 WM_DESTROY 统一释放，这里不再重复删除。
    let _ = InvalidateRect(parent, None, false);
    result
}

unsafe extern "system" fn finding_dialog_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let Some((system, desc_text, allow_split)) = FINDING_DIALOG.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| {
                        let index = SendMessageW(ctx.combo, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                        let system = if index >= 0 {
                            ctx.systems.get(index as usize).cloned().unwrap_or_default()
                        } else {
                            ctx.systems.first().cloned().unwrap_or_default()
                        };
                        (system, read_text(ctx.desc), ctx.allow_split)
                    })
                }) else {
                    return LRESULT(0);
                };
                let desc_text = desc_text.trim().to_string();
                if desc_text.is_empty() {
                    message_box(
                        hwnd,
                        &HSTRING::from("异常项描述不能为空。"),
                        w!("提示"),
                        MB_OK | MB_ICONWARNING,
                    );
                    return LRESULT(0);
                }
                let items: Vec<(String, String)> = if allow_split {
                    split_problem_text(&desc_text)
                        .into_iter()
                        .map(|d| (system.clone(), d))
                        .collect()
                } else {
                    vec![(system.clone(), desc_text.clone())]
                };
                FINDING_RESULT.with(|slot| *slot.borrow_mut() = Some(items));
                let _ = DestroyWindow(hwnd);
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            FINDING_DIALOG.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct InputDialogCtx {
    parent: HWND,
    edit: HWND,
    font: HFONT,
    multiline: bool,
    result: Option<String>,
}

thread_local! {
    static INPUT_DIALOG: RefCell<Option<InputDialogCtx>> = const { RefCell::new(None) };
    static INPUT_RESULT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// 通用单行/多行文本输入。返回 None 表示取消。
unsafe fn open_input_dialog(
    parent: HWND,
    title: &str,
    hint: &str,
    initial: &str,
    multiline: bool,
) -> Option<String> {
    let Ok(instance) = GetModuleHandleW(None) else {
        return None;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        560.0,
        if multiline { 420.0 } else { 220.0 },
        base_scale,
        dpi,
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmInputDialog"),
        &HSTRING::from(title),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return None;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let hint_label = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(24.0),
        sx(16.0),
        sx(512.0),
        sx(40.0),
        dialog,
        None,
        instance,
        None,
    );
    let _ = SetWindowTextW(hint_label, &HSTRING::from(hint));
    let edit_style = if multiline {
        WINDOW_STYLE(
            WS_CHILD.0
                | WS_VISIBLE.0
                | WS_TABSTOP.0
                | WS_VSCROLL.0
                | ES_MULTILINE as u32
                | ES_WANTRETURN as u32
                | ES_AUTOVSCROLL as u32,
        )
    } else {
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32)
    };
    let edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        edit_style,
        sx(24.0),
        sx(if multiline { 62.0 } else { 72.0 }),
        sx(512.0),
        sx(if multiline { 260.0 } else { 30.0 }),
        dialog,
        HMENU(21),
        instance,
        None,
    );
    let save = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("确定"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(308.0),
        sx(if multiline { 356.0 } else { 142.0 }),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(426.0),
        sx(if multiline { 356.0 } else { 142.0 }),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [hint_label, edit, save, cancel] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    let _ = SetWindowTextW(edit, &HSTRING::from(initial));
    INPUT_RESULT.with(|slot| *slot.borrow_mut() = None);
    style_dialog_controls(dialog);
    // 必须先统一样式再放宽上限，否则会被统一压回 500 字。
    let _ = SendMessageW(edit, 0x00C5, WPARAM(100_000), LPARAM(0));
    INPUT_DIALOG.with(|slot| {
        *slot.borrow_mut() = Some(InputDialogCtx {
            parent,
            edit,
            font,
            multiline,
            result: None,
        });
    });
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(edit);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let result = INPUT_RESULT.with(|slot| slot.borrow_mut().take());
    // font 已交给 INPUT_DIALOG，由它的 WM_DESTROY 统一释放，这里不再重复删除。
    let _ = InvalidateRect(parent, None, false);
    result
}

struct ListDialogCtx {
    parent: HWND,
    list: HWND,
    items: Vec<String>,
    font: HFONT,
    result: Option<String>,
}

thread_local! {
    static LIST_DIALOG: RefCell<Option<ListDialogCtx>> = const { RefCell::new(None) };
    static LIST_RESULT: RefCell<Option<String>> = const { RefCell::new(None) };
}

struct IgnoreDialogCtx {
    parent: HWND,
    page: Page,
    month: String,
    list: HWND,
    font: HFONT,
    names: Vec<String>,
    ignored: Vec<bool>,
    rebuilding: bool,
}

thread_local! {
    static IGNORE_DIALOG: RefCell<Option<IgnoreDialogCtx>> = const { RefCell::new(None) };
}

/// 「忽略设置」：按当前月份勾选不参与统计与导出的楼栋 / 承租单位。
unsafe fn open_ignore_dialog(parent: HWND) {
    if IGNORE_DIALOG.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let (page, month) = APP.with(|slot| {
        let app = slot.borrow();
        (app.page, app.month_filter.clone())
    });
    let building = page == Page::Inspections;
    let (names, ignored, fallback_month) = APP.with(|slot| {
        let app = slot.borrow();
        let month = if month.is_empty() {
            if building {
                app.data.inspections.iter().map(|r| r.month.clone()).max().unwrap_or_default()
            } else {
                app.data.visits.iter().map(|v| v.month.clone()).max().unwrap_or_default()
            }
        } else {
            month.clone()
        };
        let names: Vec<String> = if building {
            app.data.buildings.iter().map(|b| b.name.clone()).collect()
        } else {
            app.data.tenant_names.clone()
        };
        let ignored: Vec<bool> = names
            .iter()
            .map(|n| app.data.ignored_contains(&month, n, building))
            .collect();
        (names, ignored, month)
    });
    if names.is_empty() {
        message_box(
            parent,
            &HSTRING::from("没有可设置的名单。"),
            w!("忽略设置"),
            MB_OK | MB_ICONWARNING,
        );
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(parent, style, WS_EX_DLGMODALFRAME, 520.0, 520.0, base_scale, dpi);
    // 没有任何记录且未筛选时月份为空，标题不能留空让用户看到「忽略设置 ·  楼栋」。
    let month_label = if fallback_month.is_empty() {
        "未选月份".to_string()
    } else {
        fallback_month.clone()
    };
    let title = format!(
        "忽略设置 · {}{}",
        month_label,
        if building { " 楼栋" } else { " 承租单位" }
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmIgnoreDialog"),
        &HSTRING::from(title),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let hint = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("勾选后，本月不参与统计、进度和报告导出；\n记录与照片原样保留，可随时取消。"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0),
        sx(20.0),
        sx(14.0),
        sx(470.0),
        sx(44.0),
        dialog,
        None,
        instance,
        None,
    );
    let list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0
                | WS_VISIBLE.0
                | WS_TABSTOP.0
                | LBS_NOTIFY as u32
                | LBS_MULTIPLESEL as u32
                | WS_VSCROLL.0,
        ),
        sx(20.0),
        sx(62.0),
        sx(470.0),
        sx(352.0),
        dialog,
        HMENU(71),
        instance,
        None,
    );
    let ok = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("保存"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(270.0),
        sx(428.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(388.0),
        sx(428.0),
        sx(102.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [hint, list, ok, cancel] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    for (i, name) in names.iter().enumerate() {
        let line = if ignored[i] { format!("☑ {name}") } else { format!("☐ {name}") };
        let wide: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
        if ignored[i] {
            let _ = SendMessageW(list, LB_SETSEL, WPARAM(1), LPARAM(i as isize));
        }
    }
    IGNORE_DIALOG.with(|slot| {
        *slot.borrow_mut() = Some(IgnoreDialogCtx {
            parent,
            page,
            month: fallback_month,
            list,
            font,
            names,
            ignored,
            rebuilding: false,
        });
    });
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(list);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn ignore_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            let notify = ((wparam.0 >> 16) & 0xffff) as u16;
            if id == 71 && notify == LBN_SELCHANGE as u16 {
                let updates = IGNORE_DIALOG.with(|slot| {
                    let mut cell = slot.borrow_mut();
                    let Some(ctx) = cell.as_mut() else {
                        return None;
                    };
                    if ctx.rebuilding {
                        return None;
                    }
                    // 只刷新本次通知里真正变化的行。整表 LB_RESETCONTENT 会丢掉
                    // 列表框内部的连选锚点，导致 Shift / Ctrl 连选失效。
                    let changed: Vec<(usize, bool)> = (0..ctx.names.len())
                        .filter_map(|i| {
                            let sel = SendMessageW(ctx.list, LB_GETSEL, WPARAM(i), LPARAM(0)).0 > 0;
                            if sel != ctx.ignored[i] {
                                ctx.ignored[i] = sel;
                                Some((i, sel))
                            } else {
                                None
                            }
                        })
                        .collect();
                    if changed.is_empty() {
                        return None;
                    }
                    ctx.rebuilding = true;
                    Some((ctx.list, ctx.names.clone(), changed))
                });
                if let Some((list, names, changed)) = updates {
                    for (i, sel) in changed {
                        let line = if sel {
                            format!("☑ {}", names[i])
                        } else {
                            format!("☐ {}", names[i])
                        };
                        let wide: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
                        let _ = SendMessageW(list, LB_DELETESTRING, WPARAM(i), LPARAM(0));
                        let _ = SendMessageW(list, LB_INSERTSTRING, WPARAM(i), LPARAM(wide.as_ptr() as isize));
                        if sel {
                            let _ = SendMessageW(list, LB_SETSEL, WPARAM(1), LPARAM(i as isize));
                        }
                    }
                    IGNORE_DIALOG.with(|slot| {
                        if let Some(ctx) = slot.borrow_mut().as_mut() {
                            ctx.rebuilding = false;
                        }
                    });
                }
                return LRESULT(0);
            }
            if id == 1 {
                let Some((page, month, names, ignored)) = IGNORE_DIALOG.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| {
                        let n = ctx.names.len() as isize;
                        let state: Vec<bool> = (0..n)
                            .map(|i| SendMessageW(ctx.list, LB_GETSEL, WPARAM(i as usize), LPARAM(0)).0 > 0)
                            .collect();
                        (ctx.page, ctx.month.clone(), ctx.names.clone(), state)
                    })
                }) else {
                    return LRESULT(0);
                };
                let building = page == Page::Inspections;
                if month.is_empty() {
                    // 没有可确定的月份时不能直接保存，否则写入空月份 key，提示也会变成「 已忽略 N 个」。
                    message_box(
                        hwnd,
                        &HSTRING::from("当前没有可确定的月份，请先在页面上方选择月份后再设置忽略。"),
                        w!("提示"),
                        MB_OK | MB_ICONWARNING,
                    );
                    return LRESULT(0);
                }
                let result = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    for (name, flag) in names.iter().zip(ignored.iter()) {
                        app.data.set_ignored(building, name, &month, *flag);
                    }
                    app.data.persist_ignored()
                });
                match result {
                    Ok(()) => {
                        APP.with(|slot| {
                            let mut app = slot.borrow_mut();
                            app.rows_cache = None;
                            app.diag = None;
                            let count = ignored.iter().filter(|v| **v).count();
                            app.status = Some((
                                format!("{month} 已忽略 {count} 个"),
                                true,
                            ));
                        });
                        let _ = DestroyWindow(hwnd);
                    }
                    Err(e) => {
                        message_box(hwnd, &HSTRING::from(e), w!("保存失败"), MB_OK | MB_ICONERROR);
                    }
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            IGNORE_DIALOG.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn choose_from_list(parent: HWND, title: &str, items: &[String]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return None;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        480.0,
        460.0,
        base_scale,
        dpi,
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmListDialog"),
        &HSTRING::from(title),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return None;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32 | WS_VSCROLL.0),
        sx(20.0),
        sx(20.0),
        sx(424.0),
        sx(320.0),
        dialog,
        HMENU(61),
        instance,
        None,
    );
    let ok = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("确定"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(228.0),
        sx(358.0),
        sx(100.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(344.0),
        sx(358.0),
        sx(100.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [list, ok, cancel] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    for item in items {
        let wide: Vec<u16> = item.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    }
    let _ = SendMessageW(list, LB_SETCURSEL, WPARAM(0), LPARAM(0));
    LIST_RESULT.with(|slot| *slot.borrow_mut() = None);
    LIST_DIALOG.with(|slot| {
        *slot.borrow_mut() = Some(ListDialogCtx {
            parent,
            list,
            items: items.to_vec(),
            font,
            result: None,
        });
    });
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(list);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let result = LIST_RESULT.with(|slot| slot.borrow_mut().take());
    // font 已交给 LIST_DIALOG，由它的 WM_DESTROY 统一释放，这里不再重复删除。
    result
}

unsafe extern "system" fn list_dialog_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let choice = LIST_DIALOG.with(|slot| {
                    slot.borrow().as_ref().and_then(|ctx| {
                        let sel = SendMessageW(ctx.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                        if sel >= 0 {
                            ctx.items.get(sel as usize).cloned()
                        } else {
                            None
                        }
                    })
                });
                LIST_RESULT.with(|slot| *slot.borrow_mut() = choice);
                let _ = DestroyWindow(hwnd);
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            LIST_DIALOG.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn input_dialog_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let Some(text) = INPUT_DIALOG.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| read_text(ctx.edit))
                }) else {
                    return LRESULT(0);
                };
                INPUT_RESULT.with(|slot| *slot.borrow_mut() = Some(text));
                let _ = DestroyWindow(hwnd);
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            INPUT_DIALOG.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct SearchListCtx {
    parent: HWND,
    list: HWND,
    filter_edit: HWND,
    font: HFONT,
    items: Vec<String>,
    filtered: Vec<String>,
    result: Option<String>,
}

thread_local! {
    static SEARCH_LIST: RefCell<Option<SearchListCtx>> = const { RefCell::new(None) };
}

unsafe fn search_list_refresh(list: HWND, items: &[String], query: &str, filtered: &mut Vec<String>) {
    let query = query.trim().to_lowercase();
    filtered.clear();
    let _ = SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    for item in items {
        if matches_query(&[item], &query) {
            filtered.push(item.clone());
            let wide: Vec<u16> = item.encode_utf16().chain(std::iter::once(0)).collect();
            let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
        }
    }
    if filtered.is_empty() {
        let wide: Vec<u16> = "（没有匹配项）".encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    } else {
        let _ = SendMessageW(list, LB_SETCURSEL, WPARAM(0), LPARAM(0));
    }
}

/// 可输入过滤的列表选择框（备注常用语用：打字即时筛选）。
unsafe fn open_search_list(parent: HWND, title: &str, items: &[String]) -> Option<String> {
    if SEARCH_LIST.with(|slot| slot.borrow().is_some()) {
        return None;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return None;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(parent, style, WS_EX_DLGMODALFRAME, 540.0, 520.0, base_scale, dpi);
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmSearchListDialog"),
        &HSTRING::from(title),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return None;
    }
    apply_frame_style(dialog);
    let font = CreateWindowFont(scale);
    let sx = |v: f32| (v * scale) as i32;
    let filter_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(20.0),
        sx(18.0),
        sx(500.0),
        sx(30.0),
        dialog,
        HMENU(311),
        instance,
        None,
    );
    set_edit_cue(filter_edit, "输入关键词筛选（支持拼音首字母）…");
    let list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32 | WS_VSCROLL.0),
        sx(20.0),
        sx(58.0),
        sx(500.0),
        sx(356.0),
        dialog,
        HMENU(312),
        instance,
        None,
    );
    let ok = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("确定"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32),
        sx(300.0),
        sx(428.0),
        sx(104.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(416.0),
        sx(428.0),
        sx(104.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [filter_edit, list, ok, cancel] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    let mut filtered = Vec::new();
    search_list_refresh(list, items, "", &mut filtered);
    style_dialog_controls(dialog);
    SEARCH_LIST.with(|slot| {
        *slot.borrow_mut() = Some(SearchListCtx {
            parent,
            list,
            filter_edit,
            font,
            items: items.to_vec(),
            filtered,
            result: None,
        });
    });
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(filter_edit);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
    SEARCH_LIST.with(|slot| slot.borrow_mut().take().and_then(|ctx| ctx.result))
}

unsafe extern "system" fn search_list_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            let notify = ((wparam.0 >> 16) & 0xffff) as u16;
            if id == 311 && notify == 0x0300 {
                let query = read_text(HWND(lparam.0));
                SEARCH_LIST.with(|slot| {
                    if let Some(ctx) = slot.borrow_mut().as_mut() {
                        search_list_refresh(ctx.list, &ctx.items, &query, &mut ctx.filtered);
                    }
                });
            } else if id == 1 {
                SEARCH_LIST.with(|slot| {
                    if let Some(ctx) = slot.borrow_mut().as_mut() {
                        let sel = SendMessageW(ctx.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                        if sel >= 0 {
                            ctx.result = ctx.filtered.get(sel as usize).cloned();
                        }
                    }
                });
                let _ = DestroyWindow(hwnd);
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            SEARCH_LIST.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn open_inspection_edit_dialog(parent: HWND, inspection_id: String) {
    if INSPECTION_EDIT.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let snapshot = APP.with(|slot| {
        let app = slot.borrow();
        app.data
            .inspections
            .iter()
            .find(|r| r.id == inspection_id)
            .map(|r| {
                (
                    r.building.clone(),
                    r.month.clone(),
                    r.custom,
                    r.date.clone(),
                    r.extra_dates.clone(),
                    r.handling.clone(),
                    r.systems.clone(),
                    app.data.inspection_photo_dir(r),
                )
            })
    });
    let Some((building, month, custom, date, extra_dates, handling, systems, photo_dir)) = snapshot
    else {
        return;
    };
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        720.0,
        620.0,
        base_scale,
        dpi,
    );
    let title = format!("编辑巡检 · {building} · {month}");
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmInspectionEditDialog"),
        &HSTRING::from(title),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let label = |text: PCWSTR, top: f32, left: f32, width: f32| {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            text,
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
            sx(left),
            sx(top - 4.0),
            sx(width),
            sx(28.0),
            dialog,
            None,
            instance,
            None,
        )
    };
    let edit = |id: usize, left: f32, top: f32, width: f32| {
        CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("EDIT"),
            w!(""),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
            sx(left),
            sx(top),
            sx(width),
            sx(30.0),
            dialog,
            HMENU(id as isize),
            instance,
            None,
        )
    };
    let button = |text: PCWSTR, left: f32, top: f32, width: f32, id: isize, extra: u32| {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            text,
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | extra | BS_OWNERDRAW as u32),
            sx(left),
            sx(top),
            sx(width),
            sx(36.0),
            dialog,
            HMENU(id),
            instance,
            None,
        )
    };
    let l_date = label(w!("巡检日期"), 24.0, 24.0, 90.0);
    let l_extra = label(w!("补测日期"), 24.0, 330.0, 90.0);
    let date_edit = edit(31, 116.0, 20.0, 190.0);
    let extra_edit = edit(32, 420.0, 20.0, 270.0);
    let l_handling = label(w!("处理情况"), 70.0, 24.0, 90.0);
    let handling_edit = edit(33, 116.0, 66.0, 574.0);
    let l_systems = label(w!("系统状态与异常项"), 116.0, 24.0, 200.0);
    let list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32 | WS_VSCROLL.0,
        ),
        sx(24.0),
        sx(142.0),
        sx(666.0),
        sx(320.0),
        dialog,
        HMENU(34),
        instance,
        None,
    );
    let add_btn = button(w!("＋ 添加异常"), 24.0, 472.0, 118.0, 5, BS_PUSHBUTTON as u32);
    let edit_btn = button(w!("编辑选中"), 150.0, 472.0, 100.0, 6, BS_PUSHBUTTON as u32);
    let del_btn = button(w!("删除选中"), 258.0, 472.0, 100.0, 7, BS_PUSHBUTTON as u32);
    let sys_btn = button(w!("管理系统"), 366.0, 472.0, 100.0, 8, BS_PUSHBUTTON as u32);
    let photo_btn = button(w!("查看照片"), 474.0, 472.0, 100.0, 4, BS_PUSHBUTTON as u32);
    let save = button(w!("保存"), 452.0, 560.0, 110.0, 1, BS_DEFPUSHBUTTON as u32);
    let cancel = button(w!("取消"), 570.0, 560.0, 110.0, 2, BS_PUSHBUTTON as u32);
    let delete = button(w!("删除记录"), 24.0, 560.0, 110.0, 3, BS_PUSHBUTTON as u32);
    if !custom {
        let _ = ShowWindow(delete, SW_HIDE);
    }
    let hint = label(
        w!("提示：展开系统录入异常；登记了异常即视为异常系统，不登记即正常。"),
        514.0,
        24.0,
        660.0,
    );
    let _ = SetWindowTextW(hint, &HSTRING::from("提示：登记了异常即视为异常系统，不登记即正常；异常项可整段粘贴自动拆分。"));
    for handle in [
        l_date, l_extra, l_handling, l_systems, date_edit, extra_edit, handling_edit, list,
        add_btn, edit_btn, del_btn, sys_btn, photo_btn, save, cancel, delete, hint,
    ] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    let _ = SetWindowTextW(date_edit, &HSTRING::from(date.clone()));
    let _ = SetWindowTextW(extra_edit, &HSTRING::from(extra_dates.join("、")));
    let _ = SetWindowTextW(handling_edit, &HSTRING::from(handling.clone()));
    set_edit_cue(date_edit, "YYYY-MM-DD");
    set_edit_cue(extra_edit, "多个补测日期用、分隔，可留空");
    // 从只读视图转成可编辑状态
    let mut edit_systems: Vec<EditSystem> = systems
        .iter()
        .map(|sys| EditSystem {
            name: sys.name.clone(),
            findings: sys
                .findings
                .iter()
                .map(|f| EditFinding {
                    id: f.id.clone(),
                    system: sys.name.clone(),
                    desc: f.desc.clone(),
                    base: f.base,
                    deleted: false,
                    original_system: sys.name.clone(),
                    original_desc: f.desc.clone(),
                })
                .collect(),
        })
        .collect();
    // 保证「其他」永远存在，方便录不属于任何系统的异常。
    if !edit_systems.iter().any(|s| s.name == "其他") {
        edit_systems.push(EditSystem { name: "其他".to_string(), findings: Vec::new() });
    }
    let snapshot = inspection_snapshot_from(&date, &extra_dates, &handling, &systems);
    INSPECTION_EDIT.with(|slot| {
        *slot.borrow_mut() = Some(InspectionEditCtx {
            parent,
            inspection_id,
            building,
            month,
            photo_dir,
            custom,
            date,
            extra_dates,
            handling,
            snapshot,
            systems: edit_systems,
            font,
            list,
            date_edit,
            extra_edit,
            handling_edit,
        });
    });
    INSPECTION_EDIT.with(|slot| {
        if let Some(ctx) = slot.borrow().as_ref() {
            inspection_edit_refresh(ctx);
        }
    });
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(list);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn inspection_edit_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            let notify = ((wparam.0 >> 16) & 0xffff) as u16;
            if id == 34 && notify == LBN_SELCHANGE as u16 {
                return LRESULT(0);
            }
            if id == 1 {
                // 打开期间若同步/恢复改写了这条记录，先让用户确认，别用旧内容盖掉对方。
                let stale = INSPECTION_EDIT.with(|slot| {
                    let borrow = slot.borrow();
                    let Some(ctx) = borrow.as_ref() else { return false };
                    APP.with(|app_slot| {
                        let app = app_slot.borrow();
                        inspection_snapshot_now(&app, &ctx.inspection_id)
                            .map(|now| now != ctx.snapshot)
                            .unwrap_or(false)
                    })
                });
                if stale {
                    let answer = message_box(
                        hwnd,
                        &HSTRING::from("这条记录在打开期间被更新过（可能是同步或恢复备份带来的）。继续保存会用你现在的内容覆盖对方对这条记录的修改。确定保存吗？"),
                        w!("记录已变化"),
                        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                    );
                    if answer != IDYES {
                        return LRESULT(0);
                    }
                }
                let Some((inspection_id, date, extra, handling, systems)) = INSPECTION_EDIT.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| {
                        (
                            ctx.inspection_id.clone(),
                            read_text(ctx.date_edit),
                            read_text(ctx.extra_edit),
                            read_text(ctx.handling_edit),
                            ctx.systems.clone(),
                        )
                    })
                }) else {
                    return LRESULT(0);
                };
                match save_inspection_edit_full(&inspection_id, date, extra, handling, systems) {
                    Ok(()) => {
                        let _ = DestroyWindow(hwnd);
                    }
                    Err(e) => {
                        message_box(
                            hwnd,
                            &HSTRING::from(format!("保存失败：{e}")),
                            w!("保存失败"),
                            MB_OK | MB_ICONERROR,
                        );
                    }
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            } else if id == 3 {
                let Some(key) = INSPECTION_EDIT.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| ctx.inspection_id.clone())
                }) else {
                    return LRESULT(0);
                };
                let answer = message_box(
                    hwnd,
                    &HSTRING::from("确定删除这条新增巡检？删除后无法恢复。"),
                    w!("确认删除"),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                );
                if answer == IDYES {
                    let result = APP.with(|slot| {
                        let mut app = slot.borrow_mut();
                        let r = app.data.delete_inspection(&key);
                        if r.is_ok() {
                            app.data.rebuild_ledger();
                            app.rows_cache = None;
                            app.status = Some(("巡检记录已删除".to_string(), true));
                        }
                        r
                    });
                    match result {
                        Ok(()) => {
                            let _ = DestroyWindow(hwnd);
                        }
                        Err(e) => {
                            message_box(
                                hwnd,
                                &HSTRING::from(e),
                                w!("删除失败"),
                                MB_OK | MB_ICONERROR,
                            );
                        }
                    }
                }
            } else if id == 4 {
                let dir = INSPECTION_EDIT.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| ctx.photo_dir.clone())
                });
                let Some(dir) = dir else {
                    return LRESULT(0);
                };
                // 目录不存在时相册显示空即可；真正导入照片时 gallery 自会建目录。
                open_gallery(hwnd, dir, false);
            } else if id == 5 {
                let systems: Vec<String> = INSPECTION_EDIT.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|ctx| ctx.systems.iter().map(|s| s.name.clone()).collect())
                        .unwrap_or_default()
                });
                if let Some(items) = open_finding_dialog(hwnd, systems, None, true) {
                    INSPECTION_EDIT.with(|slot| {
                        if let Some(ctx) = slot.borrow_mut().as_mut() {
                            for (system, desc) in items {
                                let id = unique_id("f");
                                if let Some(sys) = ctx.systems.iter_mut().find(|s| s.name == system) {
                                    sys.findings.push(EditFinding {
                                        id,
                                        system: system.clone(),
                                        desc,
                                        base: false,
                                        deleted: false,
                                        original_system: system.clone(),
                                        original_desc: String::new(),
                                    });
                                }
                            }
                            inspection_edit_refresh(ctx);
                        }
                    });
                    let _ = InvalidateRect(hwnd, None, false);
                }
            } else if id == 6 {
                let Some((si, fi)) = INSPECTION_EDIT.with(|slot| {
                    slot.borrow().as_ref().and_then(inspection_selected)
                }) else {
                    message_box(
                        hwnd,
                        &HSTRING::from("请先在列表里选中一条异常项。"),
                        w!("提示"),
                        MB_OK | MB_ICONWARNING,
                    );
                    return LRESULT(0);
                };
                let Some(fi) = fi else {
                    message_box(
                        hwnd,
                        &HSTRING::from("请选中具体的异常项（系统标题行不能编辑）。"),
                        w!("提示"),
                        MB_OK | MB_ICONWARNING,
                    );
                    return LRESULT(0);
                };
                let (systems, current) = INSPECTION_EDIT.with(|slot| {
                    let borrow = slot.borrow();
                    let Some(ctx) = borrow.as_ref() else {
                        return (Vec::new(), None);
                    };
                    (
                        ctx.systems.iter().map(|s| s.name.clone()).collect(),
                        ctx.systems
                            .get(si)
                            .and_then(|s| s.findings.get(fi))
                            .map(|f| (f.system.clone(), f.desc.clone())),
                    )
                });
                if let Some(current) = current {
                    if let Some(items) = open_finding_dialog(hwnd, systems, Some(current.clone()), false) {
                        if let Some((system, desc)) = items.into_iter().next() {
                            INSPECTION_EDIT.with(|slot| {
                                if let Some(ctx) = slot.borrow_mut().as_mut() {
                                    // 系统可能被改到另一个系统下：先整体移除，再插到目标系统。
                                    let mut moved: Option<EditFinding> = None;
                                    if let Some(old_sys) = ctx.systems.get_mut(si) {
                                        if fi < old_sys.findings.len() {
                                            moved = Some(old_sys.findings.remove(fi));
                                        }
                                    }
                                    if let Some(mut item) = moved {
                                        item.system = system.clone();
                                        item.desc = desc;
                                        if let Some(new_sys) =
                                            ctx.systems.iter_mut().find(|s| s.name == system)
                                        {
                                            new_sys.findings.push(item);
                                        } else if let Some(old_sys) = ctx.systems.get_mut(si) {
                                            old_sys.findings.insert(fi.min(old_sys.findings.len()), item);
                                        }
                                    }
                                    inspection_edit_refresh(ctx);
                                }
                            });
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    }
                }
            } else if id == 7 {
                let Some((si, fi)) = INSPECTION_EDIT.with(|slot| {
                    slot.borrow().as_ref().and_then(inspection_selected)
                }) else {
                    return LRESULT(0);
                };
                let Some(fi) = fi else {
                    message_box(
                        hwnd,
                        &HSTRING::from("请选中具体的异常项（系统标题行不能删除）。"),
                        w!("提示"),
                        MB_OK | MB_ICONWARNING,
                    );
                    return LRESULT(0);
                };
                INSPECTION_EDIT.with(|slot| {
                    if let Some(ctx) = slot.borrow_mut().as_mut() {
                        if let Some(sys) = ctx.systems.get_mut(si) {
                            if fi < sys.findings.len() {
                                sys.findings[fi].deleted = true;
                            }
                        }
                        inspection_edit_refresh(ctx);
                    }
                });
                let _ = InvalidateRect(hwnd, None, false);
            } else if id == 8 {
                let current: Vec<String> = INSPECTION_EDIT.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|ctx| ctx.systems.iter().map(|s| s.name.clone()).filter(|n| n != "其他").collect())
                        .unwrap_or_default()
                });
                let initial = current.join("\n");
                if let Some(text) = open_input_dialog(
                    hwnd,
                    "管理系统",
                    "每行一个系统名称；同一行改名会把系统下的异常一起带过去；删除系统会一并删除它下面的异常项。「其他」固定保留，不用写。",
                    &initial,
                    true,
                ) {
                    let mut seen_names = std::collections::BTreeSet::new();
                    let names: Vec<String> = text
                        .lines()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty() && s != "其他" && seen_names.insert(s.clone()))
                        .collect();
                    let merge = INSPECTION_EDIT.with(|slot| {
                        slot.borrow().as_ref().map(|ctx| merge_system_names(&ctx.systems, &names))
                    });
                    if let Some(merge) = merge {
                        let mut lines = Vec::new();
                        for (old, new_name, n) in &merge.renames {
                            lines.push(format!("系统「{old}」改名为「{new_name}」，其下 {n} 条异常会一起改到新名称下。"));
                        }
                        for (name, n) in &merge.removed {
                            lines.push(format!("系统「{name}」被移除，其下 {n} 条异常会被一并删除。"));
                        }
                        let proceed = if lines.is_empty() {
                            true
                        } else {
                            // 有异常项受影响才提示；真正删除默认选「否」，避免误删。
                            let default_btn = if merge.removed.is_empty() { MB_DEFBUTTON1 } else { MB_DEFBUTTON2 };
                            let answer = message_box(
                                hwnd,
                                &HSTRING::from(format!("{}\n\n确定继续？", lines.join("\n"))),
                                w!("系统清单变更"),
                                MB_YESNO | MB_ICONWARNING | default_btn,
                            );
                            answer == IDYES
                        };
                        if proceed {
                            INSPECTION_EDIT.with(|slot| {
                                if let Some(ctx) = slot.borrow_mut().as_mut() {
                                    ctx.systems = merge.systems;
                                    inspection_edit_refresh(ctx);
                                }
                            });
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            INSPECTION_EDIT.with(|slot| {
                if let Some(ctx) = slot.borrow_mut().take() {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn new_tenant_visit_id() -> String {
    unique_id("v")
}

struct LibraryCtx {
    parent: HWND,
    index: Option<usize>,
    /// 打开时的短语原文；同步可能改变词库顺序，保存/删除时按它重新定位。
    original: String,
    phrase: HWND,
    advice: HWND,
    font: HFONT,
}

thread_local! {
    static LIBRARY_CTX: RefCell<Option<LibraryCtx>> = const { RefCell::new(None) };
}

unsafe fn open_library_phrase_dialog(parent: HWND, index: Option<usize>) {
    if LIBRARY_CTX.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let (phrase, advice) = index
        .map(|i| {
            APP.with(|slot| {
                slot.borrow()
                    .data
                    .problem_library
                    .get(i)
                    .cloned()
                    .unwrap_or_default()
            })
        })
        .unwrap_or_default();
    let original_phrase = phrase.clone();
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(parent, style, WS_EX_DLGMODALFRAME, 620.0, 460.0, base_scale, dpi);
    let title = if index.is_some() { "编辑短语" } else { "新增短语" };
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmLibraryDialog"),
        &HSTRING::from(title),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let l1 = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("问题短语"), WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200), sx(24.0), sx(16.0), sx(90.0), sx(28.0), dialog, None, instance, None);
    let phrase_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(118.0), sx(20.0), sx(470.0), sx(30.0),
        dialog, HMENU(101), instance, None,
    );
    let l2 = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("默认整改建议"), WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200), sx(24.0), sx(64.0), sx(560.0), sx(28.0), dialog, None, instance, None);
    let advice_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | WS_VSCROLL.0 | ES_MULTILINE as u32 | ES_WANTRETURN as u32 | ES_AUTOVSCROLL as u32),
        sx(24.0), sx(92.0), sx(564.0), sx(240.0),
        dialog, HMENU(102), instance, None,
    );
    let save = CreateWindowExW(WINDOW_EX_STYLE(0), w!("BUTTON"), w!("保存"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32),
        sx(368.0), sx(378.0), sx(100.0), sx(38.0), dialog, HMENU(1), instance, None);
    let cancel = CreateWindowExW(WINDOW_EX_STYLE(0), w!("BUTTON"), w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(476.0), sx(378.0), sx(100.0), sx(38.0), dialog, HMENU(2), instance, None);
    let delete = CreateWindowExW(WINDOW_EX_STYLE(0), w!("BUTTON"), w!("删除"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(24.0), sx(378.0), sx(100.0), sx(38.0), dialog, HMENU(3), instance, None);
    if index.is_none() {
        let _ = ShowWindow(delete, SW_HIDE);
    }
    for handle in [l1, l2, phrase_edit, advice_edit, save, cancel, delete] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    let _ = SetWindowTextW(phrase_edit, &HSTRING::from(phrase));
    let _ = SetWindowTextW(advice_edit, &HSTRING::from(advice));
    LIBRARY_CTX.with(|slot| {
        *slot.borrow_mut() = Some(LibraryCtx { parent, index, original: original_phrase, phrase: phrase_edit, advice: advice_edit, font });
    });
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(phrase_edit);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn library_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let Some((index, original, phrase, advice)) = LIBRARY_CTX.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| (ctx.index, ctx.original.clone(), read_text(ctx.phrase), read_text(ctx.advice)))
                }) else {
                    return LRESULT(0);
                };
                let phrase = phrase.trim().to_string();
                if phrase.is_empty() {
                    message_box(hwnd, &HSTRING::from("短语不能为空。"), w!("提示"), MB_OK | MB_ICONWARNING);
                    return LRESULT(0);
                }
                let result = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    let mut items = app.data.problem_library.clone();
                    // 同步可能改动词库顺序：按打开时的短语原文重新定位，而不是用旧下标，
                    // 否则会把另一条短语改掉。原文已不存在时按新增处理。
                    let pos = if index.is_some() {
                        items.iter().position(|(p, _)| p == &original)
                    } else {
                        None
                    };
                    match pos {
                        Some(i) => items[i] = (phrase, advice.trim().to_string()),
                        None => items.push((phrase, advice.trim().to_string())),
                    }
                    app.data.save_problem_library(items)
                });
                match result {
                    Ok(()) => {
                        APP.with(|slot| {
                            let mut app = slot.borrow_mut();
                            app.rows_cache = None;
                            app.status = Some(("规则库已保存".to_string(), true));
                        });
                        let _ = DestroyWindow(hwnd);
                    }
                    Err(e) => {
                        message_box(hwnd, &HSTRING::from(e), w!("保存失败"), MB_OK | MB_ICONERROR);
                    }
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            } else if id == 3 {
                let Some((index, original)) = LIBRARY_CTX.with(|slot| {
                    slot.borrow().as_ref().map(|c| (c.index, c.original.clone()))
                }) else {
                    return LRESULT(0);
                };
                let answer = message_box(hwnd, &HSTRING::from("确定删除这条短语？"), w!("确认删除"), MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2);
                if answer == IDYES {
                    let result = APP.with(|slot| {
                        let mut app = slot.borrow_mut();
                        let mut items = app.data.problem_library.clone();
                        let pos = if index.is_some() {
                            items.iter().position(|(p, _)| p == &original)
                        } else {
                            None
                        };
                        if let Some(i) = pos {
                            items.remove(i);
                        }
                        app.data.save_problem_library(items)
                    });
                    match result {
                        Ok(()) => {
                            APP.with(|slot| {
                                let mut app = slot.borrow_mut();
                                app.rows_cache = None;
                                app.status = Some(("短语已删除".to_string(), true));
                            });
                            let _ = DestroyWindow(hwnd);
                        }
                        Err(e) => {
                            message_box(hwnd, &HSTRING::from(e), w!("删除失败"), MB_OK | MB_ICONERROR);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => { let _ = DestroyWindow(hwnd); LRESULT(0) }
        WM_DESTROY => {
            LIBRARY_CTX.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct BuildingDialogCtx {
    parent: HWND,
    name_edit: HWND,
    systems_edit: HWND,
    editing: Option<String>,
    font: HFONT,
}

thread_local! {
    static BUILDING_DIALOG: RefCell<Option<BuildingDialogCtx>> = const { RefCell::new(None) };
}

/// 新增/编辑楼栋：名称 + 系统清单（每行一个）。删楼栋时历史记录保留。
unsafe fn open_building_dialog(parent: HWND, editing: Option<String>) {
    if BUILDING_DIALOG.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let initial_name = editing.clone().unwrap_or_default();
    let initial_systems = editing
        .as_ref()
        .map(|n| {
            APP.with(|slot| slot.borrow().data.systems_for_building(n))
                .join("\r\n")
        })
        .unwrap_or_default();
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        600.0,
        520.0,
        base_scale,
        dpi,
    );
    let title = if editing.is_some() { "编辑楼栋" } else { "新增楼栋" };
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmBuildingDialog"),
        &HSTRING::from(title),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let l1 = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("楼栋名称"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(24.0),
        sx(20.0),
        sx(80.0),
        sx(28.0),
        dialog,
        None,
        instance,
        None,
    );
    let name_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(112.0),
        sx(24.0),
        sx(450.0),
        sx(30.0),
        dialog,
        HMENU(81),
        instance,
        None,
    );
    let l2 = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("系统清单（每行一个，可留空）"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(24.0),
        sx(68.0),
        sx(538.0),
        sx(24.0),
        dialog,
        None,
        instance,
        None,
    );
    let systems_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0
                | WS_VISIBLE.0
                | WS_TABSTOP.0
                | WS_VSCROLL.0
                | ES_MULTILINE as u32
                | ES_WANTRETURN as u32
                | ES_AUTOVSCROLL as u32,
        ),
        sx(24.0),
        sx(96.0),
        sx(538.0),
        sx(280.0),
        dialog,
        HMENU(82),
        instance,
        None,
    );
    let hint = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("提示：系统清单只影响新建记录的默认值；历史月份保存的是当时的清单。"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(24.0),
        sx(384.0),
        sx(538.0),
        sx(44.0),
        dialog,
        None,
        instance,
        None,
    );
    let save = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("保存"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(348.0),
        sx(438.0),
        sx(100.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(456.0),
        sx(438.0),
        sx(100.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    let delete = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("删除楼栋"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(24.0),
        sx(438.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(3),
        instance,
        None,
    );
    if editing.is_none() {
        let _ = ShowWindow(delete, SW_HIDE);
    }
    for handle in [l1, l2, hint, name_edit, systems_edit, save, cancel, delete] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    let _ = SetWindowTextW(name_edit, &HSTRING::from(initial_name.clone()));
    let _ = SetWindowTextW(systems_edit, &HSTRING::from(initial_systems));
    BUILDING_DIALOG.with(|slot| {
        *slot.borrow_mut() = Some(BuildingDialogCtx {
            parent,
            name_edit,
            systems_edit,
            editing,
            font,
        });
    });
    style_dialog_controls(dialog);
    // 系统清单可能很长：放宽上限必须放在统一样式之后。
    let _ = SendMessageW(systems_edit, 0x00C5, WPARAM(20000), LPARAM(0));
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(name_edit);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn building_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let Some((name, systems_text, editing)) = BUILDING_DIALOG.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| {
                        (
                            read_text(ctx.name_edit),
                            read_text(ctx.systems_edit),
                            ctx.editing.clone(),
                        )
                    })
                }) else {
                    return LRESULT(0);
                };
                let systems: Vec<String> = systems_text
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
                let result = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    app.data
                        .save_building_edit(editing.as_deref(), &name, systems.clone())
                });
                match result {
                    Ok(()) => {
                        APP.with(|slot| {
                            let mut app = slot.borrow_mut();
                            app.rows_cache = None;
                            app.diag = None;
                            app.status = Some((
                                if editing.is_some() {
                                    "楼栋已更新".to_string()
                                } else {
                                    format!("已新增楼栋「{}」", read_text(unsafe { GetDlgItem(hwnd, 81) }))
                                },
                                true,
                            ));
                            let log_name = name.clone();
                            drop(app);
                            op_log(&format!("保存楼栋 {log_name}"));
                        });
                        let _ = DestroyWindow(hwnd);
                    }
                    Err(e) => {
                        message_box(hwnd, &HSTRING::from(e), w!("保存失败"), MB_OK | MB_ICONERROR);
                    }
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            } else if id == 3 {
                let Some(editing) = BUILDING_DIALOG.with(|slot| {
                    slot.borrow().as_ref().and_then(|ctx| ctx.editing.clone())
                }) else {
                    return LRESULT(0);
                };
                let answer = message_box(
                    hwnd,
                    &HSTRING::from(format!(
                        "确定从名册移除楼栋「{editing}」？\n\n历史巡检记录和照片会原样保留，只是以后新建记录不再选它。"
                    )),
                    w!("确认删除"),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                );
                if answer == IDYES {
                    let result = APP.with(|slot| {
                        let mut app = slot.borrow_mut();
                        app.data.delete_building(&editing)
                    });
                    match result {
                        Ok(()) => {
                            APP.with(|slot| {
                                let mut app = slot.borrow_mut();
                                app.rows_cache = None;
                                app.diag = None;
                                app.status = Some(("楼栋已移除".to_string(), true));
                            });
                            let _ = DestroyWindow(hwnd);
                        }
                        Err(e) => {
                            message_box(hwnd, &HSTRING::from(e), w!("删除失败"), MB_OK | MB_ICONERROR);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            BUILDING_DIALOG.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct TenantManageCtx {
    parent: HWND,
    list: HWND,
    font: HFONT,
    names: Vec<String>,
}

thread_local! {
    static TENANT_MANAGE: RefCell<Option<TenantManageCtx>> = const { RefCell::new(None) };
}

unsafe fn tenant_manage_refresh(ctx: &TenantManageCtx) {
    let _ = SendMessageW(ctx.list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    for (i, name) in ctx.names.iter().enumerate() {
        let line = format!("{}. {}", i + 1, name);
        let wide: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(ctx.list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    }
}

/// 承租单位管理：新增、改名、删除、上下移动排序。
unsafe fn open_tenant_manage_dialog(parent: HWND) {
    if TENANT_MANAGE.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let names = APP.with(|slot| slot.borrow().data.tenant_names.clone());
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        560.0,
        560.0,
        base_scale,
        dpi,
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmTenantManageDialog"),
        w!("承租单位管理"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32 | WS_VSCROLL.0,
        ),
        sx(20.0),
        sx(20.0),
        sx(512.0),
        sx(360.0),
        dialog,
        HMENU(91),
        instance,
        None,
    );
    let input = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(20.0),
        sx(392.0),
        sx(300.0),
        sx(30.0),
        dialog,
        HMENU(92),
        instance,
        None,
    );
    let add = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("新增"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(330.0),
        sx(392.0),
        sx(94.0),
        sx(30.0),
        dialog,
        HMENU(4),
        instance,
        None,
    );
    let rename = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("改名"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(432.0),
        sx(392.0),
        sx(100.0),
        sx(30.0),
        dialog,
        HMENU(5),
        instance,
        None,
    );
    let up = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("上移"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(20.0),
        sx(432.0),
        sx(100.0),
        sx(32.0),
        dialog,
        HMENU(6),
        instance,
        None,
    );
    let down = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("下移"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(128.0),
        sx(432.0),
        sx(100.0),
        sx(32.0),
        dialog,
        HMENU(7),
        instance,
        None,
    );
    let delete = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("删除"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(236.0),
        sx(432.0),
        sx(100.0),
        sx(32.0),
        dialog,
        HMENU(3),
        instance,
        None,
    );
    let close = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("关闭"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(400.0),
        sx(480.0),
        sx(132.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [list, input, add, rename, up, down, delete, close] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    set_edit_cue(input, "输入承租单位名称后点「新增」");
    TENANT_MANAGE.with(|slot| {
        *slot.borrow_mut() = Some(TenantManageCtx {
            parent,
            list,
            font,
            names,
        });
    });
    TENANT_MANAGE.with(|slot| {
        if let Some(ctx) = slot.borrow().as_ref() {
            tenant_manage_refresh(ctx);
        }
    });
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(input);
    // 名称输入框回车 = 点「新增」；这个对话框没有 ID 1 保存动作。
    let _enter_target = push_enter_target(input, 4);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn tenant_manage_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 4 {
                let text = TENANT_MANAGE.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|ctx| read_text(unsafe { GetDlgItem(hwnd, 92) }))
                });
                if let Some(text) = text {
                    let result = APP.with(|slot| slot.borrow_mut().data.save_tenant(&text));
                    match result {
                        Ok(()) => {
                            TENANT_MANAGE.with(|slot| {
                                if let Some(ctx) = slot.borrow_mut().as_mut() {
                                    ctx.names = APP.with(|a| a.borrow().data.tenant_names.clone());
                                    tenant_manage_refresh(ctx);
                                }
                            });
                            let _ = SetWindowTextW(GetDlgItem(hwnd, 92), w!(""));
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                        Err(e) => {
                            message_box(hwnd, &HSTRING::from(e), w!("新增失败"), MB_OK | MB_ICONERROR);
                        }
                    }
                }
            } else if id == 5 {
                let (sel, names) = TENANT_MANAGE.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|ctx| {
                            let sel = unsafe {
                                SendMessageW(ctx.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0
                            };
                            (sel, ctx.names.clone())
                        })
                        .unwrap_or((-1, Vec::new()))
                });
                if sel < 0 {
                    return LRESULT(0);
                }
                let old = names.get(sel as usize).cloned().unwrap_or_default();
                if let Some(new_name) = open_input_dialog(hwnd, "改名", "输入新的承租单位名称", &old, false) {
                    let new_name = new_name.trim().to_string();
                    if new_name.is_empty() || new_name == old {
                        return LRESULT(0);
                    }
                    let result = APP.with(|slot| {
                        let mut app = slot.borrow_mut();
                        app.data.rename_tenant(&old, &new_name)
                    });
                    match result {
                        Ok(()) => {
                            TENANT_MANAGE.with(|slot| {
                                if let Some(ctx) = slot.borrow_mut().as_mut() {
                                    ctx.names = APP.with(|a| a.borrow().data.tenant_names.clone());
                                    tenant_manage_refresh(ctx);
                                }
                            });
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                        Err(e) => {
                            message_box(hwnd, &HSTRING::from(e), w!("改名失败"), MB_OK | MB_ICONERROR);
                        }
                    }
                }
            } else if id == 6 || id == 7 {
                let (sel, mut names) = TENANT_MANAGE.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|ctx| {
                            let sel = unsafe {
                                SendMessageW(ctx.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0
                            };
                            (sel, ctx.names.clone())
                        })
                        .unwrap_or((-1, Vec::new()))
                });
                if sel < 0 {
                    return LRESULT(0);
                }
                let idx = sel as usize;
                let target = if id == 6 {
                    if idx == 0 { return LRESULT(0); }
                    idx - 1
                } else {
                    if idx + 1 >= names.len() { return LRESULT(0); }
                    idx + 1
                };
                names.swap(idx, target);
                let result = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    app.data.save_tenant_order(names.clone())
                });
                if let Err(e) = result {
                    message_box(hwnd, &HSTRING::from(e), w!("排序保存失败"), MB_OK | MB_ICONERROR);
                    return LRESULT(0);
                }
                TENANT_MANAGE.with(|slot| {
                    if let Some(ctx) = slot.borrow_mut().as_mut() {
                        ctx.names = names;
                        tenant_manage_refresh(ctx);
                        let _ = SendMessageW(ctx.list, LB_SETCURSEL, WPARAM(target), LPARAM(0));
                    }
                });
                let _ = InvalidateRect(hwnd, None, false);
            } else if id == 3 {
                let (sel, names) = TENANT_MANAGE.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|ctx| {
                            let sel = unsafe {
                                SendMessageW(ctx.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0
                            };
                            (sel, ctx.names.clone())
                        })
                        .unwrap_or((-1, Vec::new()))
                });
                if sel < 0 {
                    return LRESULT(0);
                }
                let name = names.get(sel as usize).cloned().unwrap_or_default();
                let answer = message_box(
                    hwnd,
                    &HSTRING::from(format!(
                        "确定从名册移除「{name}」？\n\n历史检查记录和照片会原样保留。"
                    )),
                    w!("确认删除"),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                );
                if answer == IDYES {
                    let result = APP.with(|slot| slot.borrow_mut().data.delete_tenant(&name));
                    match result {
                        Ok(()) => {
                            TENANT_MANAGE.with(|slot| {
                                if let Some(ctx) = slot.borrow_mut().as_mut() {
                                    ctx.names = APP.with(|a| a.borrow().data.tenant_names.clone());
                                    tenant_manage_refresh(ctx);
                                }
                            });
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                        Err(e) => {
                            message_box(hwnd, &HSTRING::from(e), w!("删除失败"), MB_OK | MB_ICONERROR);
                        }
                    }
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            TENANT_MANAGE.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn open_tenant_dialog(parent: HWND) {
    open_tenant_dialog_prefill(parent, None);
}

unsafe fn open_tenant_dialog_prefill(parent: HWND, prefill: Option<(String, String)>) {
    if TENANT.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        620.0,
        360.0,
        base_scale,
        dpi,
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmTenantDialog"),
        w!("新增承租单位走访"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let label = |text: PCWSTR, top: f32| {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            text,
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
            sx(24.0),
            sx(top - 4.0),
            sx(88.0),
            sx(28.0),
            dialog,
            None,
            instance,
            None,
        )
    };
    let (today_month, today_date) = today_strings();
    let l1 = label(w!("承租单位"), 28.0);
    let l2 = label(w!("月份"), 78.0);
    let l3 = label(w!("检查日期"), 128.0);
    let l4 = label(w!("状态"), 178.0);
    let tenant_combo = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("COMBOBOX"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | CBS_DROPDOWN as u32),
        sx(116.0),
        sx(24.0),
        sx(470.0),
        sx(260.0),
        dialog,
        HMENU(51),
        instance,
        None,
    );
    let month_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(116.0),
        sx(74.0),
        sx(470.0),
        sx(30.0),
        dialog,
        HMENU(52),
        instance,
        None,
    );
    let date_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(116.0),
        sx(124.0),
        sx(470.0),
        sx(30.0),
        dialog,
        HMENU(53),
        instance,
        None,
    );
    let status_combo = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("COMBOBOX"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | CBS_DROPDOWNLIST as u32),
        sx(116.0),
        sx(174.0),
        sx(200.0),
        sx(200.0),
        dialog,
        HMENU(54),
        instance,
        None,
    );
    for name in ["未检查", "正常", "异常"] {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(status_combo, CB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    }
    let _ = SendMessageW(status_combo, CB_SETCURSEL, WPARAM(0), LPARAM(0));
    let save = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("保存"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(370.0),
        sx(258.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(490.0),
        sx(258.0),
        sx(96.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [l1, l2, l3, l4, tenant_combo, month_edit, date_edit, status_combo, save, cancel] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    let names = APP.with(|slot| slot.borrow().data.tenant_names.clone());
    for name in &names {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(tenant_combo, CB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    }
    if let Some((tenant, month)) = &prefill {
        let _ = SetWindowTextW(tenant_combo, &HSTRING::from(tenant.clone()));
        let _ = SetWindowTextW(month_edit, &HSTRING::from(month.clone()));
    } else {
        if !names.is_empty() {
            let _ = SetWindowTextW(tenant_combo, &HSTRING::from(names[0].clone()));
        }
        let _ = SetWindowTextW(month_edit, &HSTRING::from(today_month));
    }
    let _ = SetWindowTextW(date_edit, &HSTRING::from(today_date));
    set_edit_cue(month_edit, "YYYY-MM");
    set_edit_cue(date_edit, "YYYY-MM-DD");
    TENANT.with(|slot| {
        *slot.borrow_mut() = Some(TenantCtx {
            parent,
            values: [String::new(), String::new(), String::new(), "未检查".to_string(), String::new()],
            font,
        });
    });
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(tenant_combo);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn tenant_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let tenant = read_text(GetDlgItem(hwnd, 51));
                let month = read_text(GetDlgItem(hwnd, 52));
                let date = read_text(GetDlgItem(hwnd, 53));
                let status_index =
                    SendMessageW(GetDlgItem(hwnd, 54), CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                let status = match status_index {
                    1 => "正常",
                    2 => "异常",
                    _ => "未检查",
                };
                let (project, project_id) =
                    APP.with(|slot| slot.borrow().data.project_for_tenant(&tenant));
                match save_tenant_visit_entry(
                    &project,
                    &project_id,
                    tenant,
                    month,
                    date,
                    status.to_string(),
                    String::new(),
                ) {
                    Ok(()) => {
                        let _ = DestroyWindow(hwnd);
                    }
                    Err(e) => {
                        message_box(
                            hwnd,
                            &HSTRING::from(e),
                            w!("新增失败"),
                            MB_OK | MB_ICONERROR,
                        );
                    }
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            TENANT.with(|slot| {
                if let Some(ctx) = slot.borrow_mut().take() {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn save_tenant_visit_entry(
    project: &str,
    project_id: &str,
    tenant: String,
    month: String,
    date: String,
    status: String,
    advice: String,
) -> Result<(), String> {
    let tenant = tenant.trim().to_string();
    let month = month.trim().to_string();
    let date = date.trim().to_string();
    let status = status.trim().to_string();
    let advice = advice.trim().to_string();
    if tenant.is_empty() {
        return Err("承租单位不能为空".to_string());
    }
    check_len("承租单位", &tenant, 100)?;
    if !valid_year_month(&month) {
        return Err("月份格式应为 YYYY-MM（如 2026-03）".to_string());
    }
    if !valid_date(&date) {
        return Err("日期格式应为 YYYY-MM-DD".to_string());
    }
    check_len("检查状态", &status, 50)?;
    check_len("整改建议", &advice, 500)?;
    let id = new_tenant_visit_id();
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        if app.data.visits.iter().any(|r| {
            r.tenant == tenant && r.month == month && r.date == date
        }) {
            return Err("该单位在这一天已有走访记录，请勿重复新增".to_string());
        }
        let tenant_id = app.data.ensure_tenant(&tenant)?;
        let Some(store) = app.data.store.as_mut() else {
            return Err(app
                .data
                .store_error
                .clone()
                .unwrap_or_else(|| "数据库未打开".to_string()));
        };
        store.add_tenant_visit_refs(
            &TenantVisitEntry {
                id: id.clone(),
                project: project.to_string(),
                tenant: tenant.clone(),
                month: month.clone(),
                date: date.clone(),
                status: status.clone(),
                advice: advice.clone(),
            },
            project_id,
            &tenant_id,
        )?;
        let active_project_key = app.data.project_key.clone();
        app.data.visits.push(TenantVisitRow {
            id,
            custom: true,
            tenant_id,
            tenant,
            project: project.to_string(),
            project_key: active_project_key,
            month,
            date,
            status,
            advice,
            advice_src: String::new(),
            issues: Vec::new(),
            photos: 0,
        });
        app.data.visits.sort_by_cached_key(|a| {
            (
                std::cmp::Reverse(sort_key(&a.date, &a.month)),
                crate::sort::natural(&a.tenant),
            )
        });
        if !app.data.visits.is_empty() {
            let mut names = std::collections::BTreeSet::new();
            for v in &app.data.visits {
                if !v.tenant.is_empty() && v.tenant != "未命名单位" {
                    names.insert(v.tenant.clone());
                }
            }
            app.data.stats.tenants = app.data.stats.tenants.max(names.len());
        }
        data::bump_rev();
        app.diag = None;
        app.status = Some(("走访记录已新增".to_string(), true));
        Ok(())
    })
}

fn save_tenant_visit_edit_full(
    visit_id: &str,
    date: String,
    status: String,
    advice: String,
    advice_src: String,
    issues: Vec<EditIssue>,
) -> Result<(), String> {
    let date = date.trim().to_string();
    let status = status.trim().to_string();
    let advice = advice.trim().to_string();
    if !date.is_empty() && !valid_date(&date) {
        return Err("日期格式应为 YYYY-MM-DD".to_string());
    }
    check_len("检查状态", &status, 50)?;
    check_len("整改建议", &advice, 1000)?;
    let mut saves: Vec<itm_store::IssueSave> = Vec::new();
    for issue in &issues {
        if issue.deleted {
            saves.push(itm_store::IssueSave {
                id: issue.id.clone(),
                desc: String::new(),
                deleted: true,
                overlay: issue.base,
            });
        } else if issue.base {
            if issue.desc != issue.original {
                saves.push(itm_store::IssueSave {
                    id: issue.id.clone(),
                    desc: issue.desc.clone(),
                    deleted: false,
                    overlay: true,
                });
            }
        } else {
            // 本机新增问题项：只在内容真改过时才写，避免覆盖同步期间对方的修改。
            if issue.desc != issue.original {
                saves.push(itm_store::IssueSave {
                    id: issue.id.clone(),
                    desc: issue.desc.clone(),
                    deleted: false,
                    overlay: false,
                });
            }
        }
    }
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        let Some(store) = app.data.store.as_mut() else {
            return Err(app
                .data
                .store_error
                .clone()
                .unwrap_or_else(|| "数据库未打开".to_string()));
        };
        store.save_tenant_visit_full(visit_id, &date, &status, &advice, &advice_src, &saves)?;
        if let Some(row) = app.data.visits.iter_mut().find(|r| r.id == visit_id) {
            row.date = date;
            row.status = status;
            row.advice = advice;
            row.advice_src = advice_src;
            row.issues = issues
                .iter()
                .filter(|i| !i.deleted)
                .map(|i| data::IssueItem { id: i.id.clone(), desc: i.desc.clone(), base: i.base })
                .collect();
        }
        app.data.rebuild_ledger();
        app.data.visits.sort_by_cached_key(|a| {
            (
                std::cmp::Reverse(sort_key(&a.date, &a.month)),
                crate::sort::natural(&a.tenant),
            )
        });
        app.rows_cache = None;
        app.diag = None;
        app.status = Some(("走访记录已保存".to_string(), true));
        drop(app);
        op_log(&format!("保存承租单位走访 {visit_id}"));
        Ok(())
    })
}

#[derive(Clone)]
struct EditIssue {
    id: String,
    desc: String,
    original: String,
    base: bool,
    deleted: bool,
}

struct TenantCtx {
    parent: HWND,
    values: [String; 5],
    font: HFONT,
}

thread_local! {
    static TENANT: RefCell<Option<TenantCtx>> = const { RefCell::new(None) };
}

struct GalleryCtx {
    dir: PathBuf,
    files: Vec<PathBuf>,
    /// 首屏缩略图（前 48 张），与 `files` 一一对应。
    thumbs: Vec<Option<gallery::Image>>,
    /// 点开大图时顺手解码的缩略图，带容量上限、最旧先淘汰。
    lazy_thumbs: Vec<(usize, gallery::Image)>,
    preview: Option<gallery::Image>,
    preview_index: Option<usize>,
    scroll: i32,
    wheel_remainder: i32,
    hover_index: Option<usize>,
    scale: f32,
    paste_btn: HWND,
    pick_btn: HWND,
    delete_btn: HWND,
    open_btn: HWND,
    back_btn: HWND,
    rotate_left_btn: HWND,
    rotate_right_btn: HWND,
    /// 只读查看（如消防安全场所码）：不能增删、旋转照片。
    read_only: bool,
    /// 标题行的提示（导入结果、处理中状态）；下一次刷新列表时清除。
    note: Option<String>,
}

thread_local! {
    static GALLERY_HOVER: RefCell<bool> = const { RefCell::new(false) };
}

/// 懒加载缩略图缓存的像素总量上限（约 6 MB），超出的最旧条目被淘汰，守住内存预算。
const G_LAZY_THUMB_BUDGET: usize = 6 * 1024 * 1024;

fn gallery_lazy_get(ctx: &GalleryCtx, idx: usize) -> Option<&gallery::Image> {
    ctx.lazy_thumbs
        .iter()
        .find(|(i, _)| *i == idx)
        .map(|(_, img)| img)
}

fn gallery_lazy_put(ctx: &mut GalleryCtx, idx: usize, img: gallery::Image) {
    ctx.lazy_thumbs.retain(|(i, _)| *i != idx);
    ctx.lazy_thumbs.push((idx, img));
    let mut total: usize = ctx
        .lazy_thumbs
        .iter()
        .map(|(_, img)| img.bgra.len())
        .sum();
    while total > G_LAZY_THUMB_BUDGET && ctx.lazy_thumbs.len() > 1 {
        let (_, dropped) = ctx.lazy_thumbs.remove(0);
        total -= dropped.bgra.len();
    }
}

/// 照片相对 photos 根目录的路径（统一用 `/` 分隔），用于按位置记录删除标记。
fn photo_rel_path(path: &std::path::Path) -> Option<String> {
    let root = APP.with(|slot| slot.borrow().data.photos_root.clone());
    let rel = path.strip_prefix(&root).ok()?;
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// 照片目录 `photos/<项目>/<月份>/<主体>` 对应的 (项目, 月份, 主体) 目录名。
fn gallery_dir_owner(dir: &std::path::Path) -> (String, String, String) {
    let name = |p: Option<&std::path::Path>| {
        p.and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string()
    };
    let month = dir.parent().map(|p| p.to_path_buf());
    let project = month.as_deref().and_then(|p| p.parent()).map(|p| p.to_path_buf());
    (
        name(project.as_deref()),
        name(month.as_deref()),
        name(Some(dir)),
    )
}

/// 新录入一张照片后同步界面计数（巡检 / 楼栋 / 承租走访列表里的张数）。
/// `hash_hex` 已在后台算好时直接传入，避免在界面线程再读一遍整个文件。
fn gallery_note_photo_added(
    dir: &std::path::Path,
    path: &std::path::Path,
    bytes: u64,
    hash_hex: Option<&str>,
) {
    // 重新录入同一位置上的同一张照片时撤销删除墓碑，让它重新参与同步。
    let hash_hex = hash_hex
        .map(str::to_string)
        .or_else(|| itm_sync::photosync::sha256_file(path).ok().map(|h| itm_sync::blob::hex(&h)));
    if let (Some(rel), Some(hash)) = (photo_rel_path(path), hash_hex) {
        let _ = APP.with(|slot| {
            slot.borrow_mut()
                .data
                .revive_photo_if_tombstoned_at(&rel, &hash)
        });
    }
    let (project, month, owner) = gallery_dir_owner(dir);
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        app.data.stats.photos += 1;
        app.data.stats.photo_bytes = app.data.stats.photo_bytes.saturating_add(bytes);
        for row in &mut app.data.inspections {
            if safe_name(&row.month) == month
                && safe_name(&row.building_id) == owner
                && safe_name(&row.project_key) == project
            {
                row.photos += 1;
            }
        }
        for row in &mut app.data.buildings {
            if safe_name(&row.id) == owner {
                row.photos += 1;
            }
        }
        for row in &mut app.data.visits {
            if safe_name(&row.month) == month
                && safe_name(&row.tenant_id) == owner
                && safe_name(&row.project_key) == project
            {
                row.photos += 1;
            }
        }
        data::bump_rev();
        app.rows_cache = None;
        app.diag = None;
    });
}

fn gallery_note_pasted_photo(dir: &std::path::Path, path: &std::path::Path) {
    let bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    gallery_note_photo_added(dir, path, bytes, None);
}

/// 相册当前目录与是否只读。
fn gallery_dir_state() -> Option<(PathBuf, bool)> {
    GALLERY.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|ctx| (ctx.dir.clone(), ctx.read_only))
    })
}

/// 相册后台任务结束后的收尾：清「忙」标志并通知窗口。
fn gallery_job_finish(hwnd_val: isize, msg: u32) {
    GALLERY_BUSY.store(false, Ordering::SeqCst);
    unsafe {
        if IsWindow(HWND(hwnd_val)).as_bool() {
            let _ = PostMessageW(HWND(hwnd_val), msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// 在后台线程录入一批照片（方向摆正、复制、哈希都在后台做），
/// 标题行实时显示「正在导入 N/M…」。
fn gallery_start_import(hwnd: HWND, dir: PathBuf, files: Vec<PathBuf>) {
    if files.is_empty()
        || GALLERY_BUSY
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
    {
        return;
    }
    if let Ok(mut slot) = GALLERY_IMPORT_RESULT.lock() {
        *slot = None;
    }
    let shown = files.len().min(gallery::MAX_IMPORT_FILES);
    GALLERY.with(|slot| {
        if let Some(ctx) = slot.borrow_mut().as_mut() {
            ctx.note = Some(format!("正在导入照片 0/{shown}…"));
        }
    });
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
    let hwnd_val = hwnd.0;
    std::thread::spawn(move || {
        gallery::init_com();
        let result: Result<gallery::ImportOutcome, ()> =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                gallery::import_images_with_progress(&dir, &files, &|done, total| unsafe {
                    if IsWindow(HWND(hwnd_val)).as_bool() {
                        let _ = PostMessageW(
                            HWND(hwnd_val),
                            WM_GALLERY_IMPORT_PROGRESS,
                            WPARAM(done),
                            LPARAM(total as isize),
                        );
                    }
                })
            }))
            .map_err(|_| ());
        if let Ok(mut slot) = GALLERY_IMPORT_RESULT.lock() {
            *slot = Some(result);
        }
        gallery_job_finish(hwnd_val, WM_GALLERY_IMPORT_DONE);
    });
}

/// 导入线程报告进度：更新标题行。
unsafe fn gallery_import_progress(hwnd: HWND, done: usize, total: usize) {
    GALLERY.with(|slot| {
        if let Some(ctx) = slot.borrow_mut().as_mut() {
            ctx.note = Some(format!("正在导入照片 {done}/{total}…"));
        }
    });
    let _ = InvalidateRect(hwnd, None, false);
}

/// 导入完成：更新计数、刷新列表、提示结果（含自动转正的张数）。
unsafe fn gallery_import_done(hwnd: HWND) {
    let result = GALLERY_IMPORT_RESULT
        .lock()
        .ok()
        .and_then(|mut slot| slot.take());
    let Some(result) = result else { return };
    let dir = GALLERY.with(|slot| slot.borrow().as_ref().map(|ctx| ctx.dir.clone()));
    let Some(dir) = dir else { return };
    let (note, last) = match result {
        Err(()) => (
            "导入照片时出错，未录入的照片请重新导入".to_string(),
            None,
        ),
        Ok(outcome) => {
            for photo in &outcome.added {
                gallery_note_photo_added(&dir, &photo.path, photo.bytes, Some(&photo.hash_hex));
            }
            let added = outcome.added.len();
            let rotated = outcome.added.iter().filter(|p| p.rotated).count();
            let mut text = format!("已导入 {added} 张");
            if rotated > 0 {
                text.push_str(&format!(
                    "，其中 {rotated} 张已按拍摄方向自动转正（方向不对可点开大图用「向左转 / 向右转」调整）"
                ));
            }
            if outcome.skipped > 0 {
                text.push_str(&format!("，{} 张无法读取已跳过", outcome.skipped));
            }
            (text, outcome.added.last().map(|p| p.path.clone()))
        }
    };
    gallery_reload(hwnd, &dir, last);
    GALLERY.with(|slot| {
        if let Some(ctx) = slot.borrow_mut().as_mut() {
            ctx.note = Some(note);
        }
    });
    let _ = InvalidateRect(hwnd, None, false);
}

thread_local! {
    static GALLERY_HWND: std::cell::Cell<HWND> = const { std::cell::Cell::new(HWND(0)) };
    /// 本次旋转的方向（右转为 true），完成消息处理时读取。
    static GALLERY_ROTATE_CW: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// 在后台线程把正在预览的照片原地旋转 90°（像素真正旋转，方向标记一并清掉）。
fn gallery_start_rotate(hwnd: HWND, clockwise: bool) {
    let Some((dir, path)) = GALLERY.with(|slot| {
        let borrow = slot.borrow();
        let ctx = borrow.as_ref()?;
        if ctx.read_only || ctx.preview_index.is_none() {
            return None;
        }
        Some((ctx.dir.clone(), ctx.files.get(ctx.preview_index?)?.clone()))
    }) else {
        return;
    };
    if GALLERY_BUSY
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    if let Ok(mut slot) = GALLERY_ROTATE_RESULT.lock() {
        *slot = None;
    }
    if let Ok(mut slot) = GALLERY_ROTATE_OLD_BYTES.lock() {
        *slot = std::fs::metadata(&path).ok().map(|m| m.len());
    }
    let old_hash = itm_sync::photosync::sha256_file(&path)
        .map(|h| itm_sync::blob::hex(&h))
        .unwrap_or_default();
    let hwnd_val = hwnd.0;
    let _ = dir;
    GALLERY_ROTATE_CW.with(|slot| slot.set(clockwise));
    std::thread::spawn(move || {
        gallery::init_com();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let bytes = gallery::rotate_photo(&path, clockwise)?;
            let new_hash = itm_sync::photosync::sha256_file(&path)
                .map(|h| itm_sync::blob::hex(&h))
                .map_err(|e| format!("读取旋转后的照片失败：{e}"))?;
            Ok((old_hash, new_hash, bytes))
        }))
        .unwrap_or_else(|_| Err("旋转照片时出错，原照片未被修改".to_string()));
        if let Ok(mut slot) = GALLERY_ROTATE_RESULT.lock() {
            *slot = Some(result);
        }
        gallery_job_finish(hwnd_val, WM_GALLERY_ROTATE_DONE);
    });
}

/// 旋转完成：同步侧把旧内容标记为已删除、新内容参与同步，然后刷新预览。
unsafe fn gallery_rotate_done(hwnd: HWND, clockwise: bool) {
    let result = GALLERY_ROTATE_RESULT
        .lock()
        .ok()
        .and_then(|mut slot| slot.take());
    let old_bytes = GALLERY_ROTATE_OLD_BYTES.lock().ok().and_then(|mut s| s.take());
    let Some(result) = result else { return };
    let (dir, path, idx) = GALLERY.with(|slot| {
        let borrow = slot.borrow();
        let ctx = borrow.as_ref()?;
        let idx = ctx.preview_index?;
        Some((ctx.dir.clone(), ctx.files.get(idx)?.clone(), idx))
    })
    .unwrap_or_default();
    match result {
        Ok((old_hash, new_hash, new_bytes)) => {
            if let Some(rel) = photo_rel_path(&path) {
                let _ = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    // 旧内容在「这个位置」记为已删除，对端会原地换成新内容；
                    // 新内容若以前被删过则撤销删除。
                    if !old_hash.is_empty() && old_hash != new_hash {
                        let _ = app.data.record_photo_tombstone_at(&rel, &old_hash);
                    }
                    let _ = app.data.revive_photo_if_tombstoned_at(&rel, &new_hash);
                    app.data.stats.photo_bytes = app
                        .data
                        .stats
                        .photo_bytes
                        .saturating_sub(old_bytes.unwrap_or(0))
                        .saturating_add(new_bytes);
                    data::bump_rev();
                    app.diag = None;
                });
            }
            itm_sync::photosync::purge_thumb_cache(&path);
            GALLERY.with(|slot| {
                if let Some(ctx) = slot.borrow_mut().as_mut() {
                    ctx.lazy_thumbs.retain(|(i, _)| *i != idx);
                    ctx.note = Some(
                        if clockwise { "已向右转 90°" } else { "已向左转 90°" }.to_string(),
                    );
                }
            });
            gallery_show_index(hwnd, idx);
        }
        Err(e) => {
            message_box(
                hwnd,
                &HSTRING::from(e),
                w!("旋转照片失败"),
                MB_OK | MB_ICONWARNING,
            );
            gallery_show_preview_buttons(true);
        }
    }
}

fn gallery_decode_thumbs(
    files: &[PathBuf],
    scale: f32,
    extra: Option<usize>,
) -> Vec<Option<gallery::Image>> {
    let tw = (176.0 * scale) as u32;
    let th = (132.0 * scale) as u32;
    files
        .iter()
        .enumerate()
        .map(|(index, path)| {
            if index < 48 || Some(index) == extra {
                gallery::decode_fit(path, tw, th).ok()
            } else {
                None
            }
        })
        .collect()
}

unsafe fn gallery_hit_index(hwnd: HWND, x: i32, y: i32) -> Option<usize> {
    let mut rect = RECT::default();
    let _ = GetClientRect(hwnd, &mut rect);
    let scale = GALLERY.with(|slot| slot.borrow().as_ref().map(|ctx| ctx.scale).unwrap_or(1.0));
    let cell_w = (G_CELL_W as f32 * scale) as i32;
    let cell_h = (G_CELL_H as f32 * scale) as i32;
    let pad = (G_PAD as f32 * scale) as i32;
    let header = (G_HEADER as f32 * scale) as i32;
    if y < header || x < pad || x >= rect.right - pad {
        return None;
    }
    GALLERY.with(|slot| {
        let borrow = slot.borrow();
        let ctx = borrow.as_ref()?;
        if ctx.preview.is_some() {
            return None;
        }
        let cols = gallery_cols(rect.right, scale);
        for idx in 0..ctx.files.len() {
            let col = (idx as i32) % cols;
            let row = (idx as i32) / cols;
            let cx = pad + col * cell_w;
            let cy = header + row * cell_h - ctx.scroll;
            if x >= cx + 4 && x < cx + cell_w - 4 && y >= cy + 4 && y < cy + cell_h - 4 {
                return Some(idx);
            }
        }
        None
    })
}

thread_local! {
    static GALLERY: RefCell<Option<GalleryCtx>> = const { RefCell::new(None) };
}

const G_CELL_W: i32 = 208;
const G_CELL_H: i32 = 188;
const G_PAD: i32 = 20;
const G_HEADER: i32 = 56;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn gallery_cols(cw: i32, scale: f32) -> i32 {
    let cell = (G_CELL_W as f32 * scale) as i32;
    let pad = (G_PAD as f32 * scale) as i32;
    ((cw - pad * 2) / cell).max(1)
}

fn gallery_scroll_max(cw: i32, ch: i32, n: usize, scale: f32) -> i32 {
    let cols = gallery_cols(cw, scale).max(1) as usize;
    let rows = (n + cols - 1) / cols;
    let cell_h = (G_CELL_H as f32 * scale) as i32;
    let header = (G_HEADER as f32 * scale) as i32;
    let pad = (G_PAD as f32 * scale) as i32;
    ((rows as i32) * cell_h + header + pad - ch).max(0)
}

unsafe fn gallery_draw_bgra(hdc: HDC, img: &gallery::Image, x: i32, y: i32, dw: i32, dh: i32) {
    if dw <= 0 || dh <= 0 {
        return;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: img.width as i32,
            biHeight: -(img.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let _ = StretchDIBits(
        hdc,
        x,
        y,
        dw,
        dh,
        0,
        0,
        img.width as i32,
        img.height as i32,
        Some(img.bgra.as_ptr() as *const std::ffi::c_void),
        &bmi,
        DIB_RGB_COLORS,
        SRCCOPY,
    );
}

unsafe fn gallery_paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    if hdc.0 == 0 {
        return;
    }
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let cw = rc.right;
    let ch = rc.bottom;
    let scale = GALLERY.with(|slot| slot.borrow().as_ref().map(|ctx| ctx.scale).unwrap_or(1.0));
    let cell_w = (G_CELL_W as f32 * scale) as i32;
    let cell_h = (G_CELL_H as f32 * scale) as i32;
    let pad = (G_PAD as f32 * scale) as i32;
    let header = (G_HEADER as f32 * scale) as i32;
    let sp = |v: f32| (v * scale) as i32;
    let theme = palette();
    let bg = CreateSolidBrush(COLORREF(rgb_to_colorref(theme.bg)));
    let _ = FillRect(hdc, &rc, bg);
    let _ = DeleteObject(bg);
    let _ = SetBkMode(hdc, TRANSPARENT);
    let font = CreateFontW(
        -(16.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let old_font = SelectObject(hdc, HGDIOBJ(font.0));
    let text_c = COLORREF(rgb_to_colorref(theme.text));
    let muted_c = COLORREF(rgb_to_colorref(theme.muted));
    let surface_c = COLORREF(rgb_to_colorref(theme.surface));
    let surface_alt_c = COLORREF(rgb_to_colorref(theme.surface_alt));
    let border_c = COLORREF(rgb_to_colorref(theme.border));
    let accent_c = COLORREF(rgb_to_colorref(theme.accent));

    let in_preview = GALLERY.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|ctx| ctx.preview.is_some())
    });
    if in_preview {
        GALLERY.with(|slot| {
            let borrow = slot.borrow();
            let Some(ctx) = borrow.as_ref() else {
                return;
            };
            let Some(img) = ctx.preview.as_ref() else {
                return;
            };
            let avail_w = cw - pad * 2;
            let avail_h = ch - header - sp(64.0);
            if avail_w <= 0 || avail_h <= 0 {
                return;
            }
            let fit = (avail_w as f32 / img.width as f32)
                .min(avail_h as f32 / img.height as f32)
                .min(1.0);
            let dw = ((img.width as f32 * fit) as i32).max(1);
            let dh = ((img.height as f32 * fit) as i32).max(1);
            let x = (cw - dw) / 2;
            let y = header + (avail_h - dh) / 2;
            gallery_draw_bgra(hdc, img, x, y, dw, dh);
            let name = ctx
                .preview_index
                .and_then(|i| ctx.files.get(i))
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let mut r = RECT {
                left: pad,
                top: ch - sp(40.0),
                right: (cw - pad).max(pad + sp(40.0)),
                bottom: ch - sp(12.0),
            };
            let _ = SetTextColor(hdc, muted_c);
            let rotate_hint = if ctx.read_only { "" } else { " · 点击按钮或按 R / L 旋转" };
            let mut s = wide(&format!(
                "{name} · {} × {} · 点击图片返回 · ←/→ 切换{rotate_hint}",
                img.width, img.height
            ));
            DrawTextW(
                hdc,
                &mut s,
                &mut r,
                DT_SINGLELINE | DT_LEFT | DT_VCENTER | DT_END_ELLIPSIS,
            );
        });
    } else {
        let (n, scroll) = GALLERY.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|ctx| (ctx.files.len(), ctx.scroll))
                .unwrap_or((0, 0))
        });
        let mut hr = RECT {
            left: pad,
            top: sp(14.0),
            right: cw - pad,
            bottom: sp(44.0),
        };
        // 标题行：有提示（导入进度 / 结果）时显示提示，否则显示张数。
        let title_text = GALLERY.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|ctx| {
                    ctx.note.clone().unwrap_or_else(|| {
                        let kind = if ctx.read_only { "图片" } else { "照片" };
                        format!("{kind} · 共 {n} 张 · 点击查看大图")
                    })
                })
                .unwrap_or_default()
        });
        let _ = SetTextColor(hdc, text_c);
        let mut title = wide(&title_text);
        DrawTextW(
            hdc,
            &mut title,
            &mut hr,
            DT_SINGLELINE | DT_LEFT | DT_VCENTER | DT_END_ELLIPSIS,
        );
        if n == 0 {
            let mut r = RECT {
                left: pad,
                top: ch / 2 - sp(20.0),
                right: cw - pad,
                bottom: ch / 2 + sp(20.0),
            };
            let _ = SetTextColor(hdc, muted_c);
            let mut s = wide("这个目录没有照片");
            DrawTextW(hdc, &mut s, &mut r, DT_SINGLELINE | DT_CENTER | DT_VCENTER);
        }
        let cols = gallery_cols(cw, scale);
        let saved = SaveDC(hdc);
        let _ = IntersectClipRect(hdc, 0, header, cw, ch);
        let card_bg = CreateSolidBrush(surface_c);
        let card_bg_hover = CreateSolidBrush(surface_alt_c);
        let card_border = CreateSolidBrush(border_c);
        let card_border_hover = CreateSolidBrush(accent_c);
        GALLERY.with(|slot| {
            let borrow = slot.borrow();
            let Some(ctx) = borrow.as_ref() else {
                return;
            };
            let inset = sp(4.0).max(1);
            let inner_w = (cell_w - sp(24.0)).max(sp(16.0));
            let inner_h = (cell_h - sp(52.0)).max(sp(16.0));
            for (idx, path) in ctx.files.iter().enumerate() {
                let col = (idx as i32) % cols;
                let row = (idx as i32) / cols;
                let x = pad + col * cell_w;
                let y = header + row * cell_h - scroll;
                if y + cell_h < header || y > ch {
                    continue;
                }
                let hovered = ctx.hover_index == Some(idx);
                let card = RECT {
                    left: x + inset,
                    top: y + inset,
                    right: x + cell_w - inset,
                    bottom: y + cell_h - inset,
                };
                let _ = FillRect(hdc, &card, if hovered { card_bg_hover } else { card_bg });
                let _ = FrameRect(hdc, &card, if hovered { card_border_hover } else { card_border });
                match ctx
                    .thumbs
                    .get(idx)
                    .and_then(|t| t.as_ref())
                    .or_else(|| gallery_lazy_get(ctx, idx))
                {
                    Some(img) => {
                        let fit = (inner_w as f32 / img.width as f32)
                            .min(inner_h as f32 / img.height as f32)
                            .min(1.0);
                        let dw = ((img.width as f32 * fit) as i32).max(1);
                        let dh = ((img.height as f32 * fit) as i32).max(1);
                        let dx = x + (cell_w - dw) / 2;
                        let dy = y + inset + (inner_h - dh) / 2;
                        gallery_draw_bgra(hdc, img, dx, dy, dw, dh);
                    }
                    None => {
                        let mut r = RECT {
                            left: x + sp(8.0),
                            top: y + sp(8.0),
                            right: x + cell_w - sp(8.0),
                            bottom: y + cell_h - sp(44.0),
                        };
                        let _ = SetTextColor(hdc, muted_c);
                        let mut s = wide("点击查看");
                        DrawTextW(hdc, &mut s, &mut r, DT_SINGLELINE | DT_CENTER | DT_VCENTER);
                    }
                }
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let mut nr = RECT {
                    left: x + sp(10.0),
                    top: y + cell_h - sp(42.0),
                    right: x + cell_w - sp(10.0),
                    bottom: y + cell_h - sp(14.0),
                };
                let _ = SetTextColor(hdc, muted_c);
                let mut ns = wide(&name);
                DrawTextW(
                    hdc,
                    &mut ns,
                    &mut nr,
                    DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_END_ELLIPSIS,
                );
            }
        });
        let _ = DeleteObject(card_bg);
        let _ = DeleteObject(card_bg_hover);
        let _ = DeleteObject(card_border);
        let _ = DeleteObject(card_border_hover);
        if saved != 0 {
            let _ = RestoreDC(hdc, saved);
        }
        let max = gallery_scroll_max(cw, ch, n, scale);
        if max > 0 {
            let track_x = (cw - sp(16.0)).max(pad);
            let track_top = header;
            let track_bottom = (ch - sp(8.0)).max(track_top + sp(24.0));
            let track = RECT {
                left: track_x,
                top: track_top,
                right: track_x + sp(6.0),
                bottom: track_bottom,
            };
            let tb = CreateSolidBrush(COLORREF(rgb_to_colorref(theme.border_soft)));
            let _ = FillRect(hdc, &track, tb);
            let _ = DeleteObject(tb);
            let total_h = {
                let c = gallery_cols(cw, scale).max(1) as usize;
                let rows = (n + c - 1) / c;
                ((rows as i32) * cell_h).max(1)
            };
            let view_h = (track_bottom - track_top).max(1);
            let thumb_h = ((view_h as f32 * view_h as f32 / total_h as f32) as i32)
                .clamp(sp(24.0).max(16), view_h);
            let progress = if max > 0 {
                (scroll as f32 / max as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let thumb_y = track_top + ((view_h - thumb_h) as f32 * progress) as i32;
            let thumb = RECT {
                left: track_x,
                top: thumb_y,
                right: track_x + sp(6.0),
                bottom: thumb_y + thumb_h,
            };
            let tb2 = CreateSolidBrush(COLORREF(rgb_to_colorref(theme.scrollbar)));
            let _ = FillRect(hdc, &thumb, tb2);
            let _ = DeleteObject(tb2);
        }
    }
    let _ = SelectObject(hdc, old_font);
    let _ = DeleteObject(font);
    let _ = EndPaint(hwnd, &ps);
}

fn gallery_show_preview_buttons(show: bool) {
    GALLERY.with(|slot| {
        if let Some(ctx) = slot.borrow().as_ref() {
            unsafe {
                let read_only = ctx.read_only;
                if show {
                    let _ = ShowWindow(ctx.open_btn, SW_SHOW);
                    let _ = ShowWindow(ctx.back_btn, SW_SHOW);
                    let _ = ShowWindow(ctx.paste_btn, SW_HIDE);
                    let _ = ShowWindow(ctx.pick_btn, SW_HIDE);
                    // 只读查看（如场所码）不能删除、旋转。
                    let _ = ShowWindow(ctx.delete_btn, if read_only { SW_HIDE } else { SW_SHOW });
                    for btn in [ctx.rotate_left_btn, ctx.rotate_right_btn] {
                        let _ = ShowWindow(btn, if read_only { SW_HIDE } else { SW_SHOW });
                    }
                } else {
                    let _ = ShowWindow(ctx.open_btn, SW_HIDE);
                    let _ = ShowWindow(ctx.back_btn, SW_HIDE);
                    let _ = ShowWindow(ctx.delete_btn, SW_HIDE);
                    let _ = ShowWindow(ctx.rotate_left_btn, SW_HIDE);
                    let _ = ShowWindow(ctx.rotate_right_btn, SW_HIDE);
                    let _ = ShowWindow(ctx.paste_btn, if read_only { SW_HIDE } else { SW_SHOW });
                    let _ = ShowWindow(ctx.pick_btn, if read_only { SW_HIDE } else { SW_SHOW });
                }
            }
        }
    });
}

fn gallery_exit_preview(hwnd: HWND) {
    let focus_on_preview_btn = GALLERY.with(|slot| {
        slot.borrow().as_ref().is_some_and(|ctx| {
            let focus = unsafe { GetFocus() };
            focus == ctx.open_btn
                || focus == ctx.back_btn
                || focus == ctx.paste_btn
                || focus == ctx.rotate_left_btn
                || focus == ctx.rotate_right_btn
        })
    });
    GALLERY.with(|slot| {
        if let Some(ctx) = slot.borrow_mut().as_mut() {
            ctx.preview = None;
            ctx.preview_index = None;
        }
    });
    gallery_show_preview_buttons(false);
    if focus_on_preview_btn {
        unsafe {
            let _ = SetFocus(hwnd);
        }
    }
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

unsafe fn gallery_show_index(hwnd: HWND, idx: usize) {
    let Some(path) = GALLERY.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|ctx| ctx.files.get(idx).cloned())
    }) else {
        return;
    };
    let mut rect = RECT::default();
    let _ = GetClientRect(hwnd, &mut rect);
    let scale = GALLERY.with(|slot| slot.borrow().as_ref().map(|ctx| ctx.scale).unwrap_or(1.0));
    let pad = (G_PAD as f32 * scale) as i32;
    let header = (G_HEADER as f32 * scale) as i32;
    let max_w = (rect.right - pad * 2).max(200) as u32;
    let max_h = (rect.bottom - header - (64.0 * scale) as i32).max(150) as u32;
    let need_thumb = GALLERY.with(|slot| {
        slot.borrow().as_ref().is_some_and(|ctx| {
            ctx.thumbs.get(idx).map(|t| t.is_none()).unwrap_or(false)
                && gallery_lazy_get(ctx, idx).is_none()
        })
    });
    let thumb = if need_thumb {
        gallery::decode_fit(&path, (176.0 * scale) as u32, (132.0 * scale) as u32).ok()
    } else {
        None
    };
    match gallery::decode_fit(&path, max_w, max_h) {
        Ok(img) => {
            GALLERY.with(|slot| {
                if let Some(ctx) = slot.borrow_mut().as_mut() {
                    ctx.preview = Some(img);
                    ctx.preview_index = Some(idx);
                    ctx.hover_index = None;
                    if let Some(t) = thumb {
                        // 顺手解码的缩略图进带容量上限的缓存，翻看再多照片内存也不会一直涨。
                        gallery_lazy_put(ctx, idx, t);
                    }
                }
            });
            gallery_show_preview_buttons(true);
            let _ = InvalidateRect(hwnd, None, false);
        }
        Err(e) => {
            let _ = message_box(
                hwnd,
                &HSTRING::from(e),
                w!("无法打开图片"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

unsafe fn gallery_click(hwnd: HWND, x: i32, y: i32) {
    let in_preview = GALLERY.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|ctx| ctx.preview.is_some())
    });
    if in_preview {
        gallery_exit_preview(hwnd);
        return;
    }
    if let Some(idx) = gallery_hit_index(hwnd, x, y) {
        gallery_show_index(hwnd, idx);
    }
}

unsafe fn gallery_open_original(hwnd: HWND) {
    let path = GALLERY.with(|slot| {
        let borrow = slot.borrow();
        let ctx = borrow.as_ref()?;
        let idx = ctx.preview_index?;
        ctx.files.get(idx).cloned()
    });
    if let Some(path) = path {
        let text = HSTRING::from(path.to_string_lossy().to_string());
        let r = ShellExecuteW(
            hwnd,
            w!("open"),
            &text,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if r.0 as isize <= 32 {
            let _ = message_box(
                hwnd,
                &HSTRING::from("用系统程序打开图片失败"),
                w!("错误"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

unsafe extern "system" fn gallery_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            gallery_paint(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_LBUTTONDOWN => {
            let x = (lparam.0 as u32 & 0xffff) as i16 as i32;
            let y = ((lparam.0 as u32 >> 16) & 0xffff) as i16 as i32;
            gallery_click(hwnd, x, y);
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            // 双击缩略图不再二次触发（第一次按下已进入预览）；仅预览态双击打开系统程序。
            let in_preview = GALLERY.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .is_some_and(|ctx| ctx.preview.is_some())
            });
            if in_preview {
                gallery_open_original(hwnd);
            }
            LRESULT(0)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_DROPFILES => {
            let drop = windows::Win32::UI::Shell::HDROP(wparam.0 as isize);
            let mut picked = Vec::new();
            let count = windows::Win32::UI::Shell::DragQueryFileW(drop, 0xFFFFFFFF, None);
            for i in 0..count {
                let mut buf = vec![0u16; 1024];
                let len = windows::Win32::UI::Shell::DragQueryFileW(drop, i, Some(&mut buf));
                if len > 0 {
                    picked.push(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])));
                }
            }
            let _ = windows::Win32::UI::Shell::DragFinish(drop);
            if let (Some((dir, false)), false) = (gallery_dir_state(), picked.is_empty()) {
                // 方向摆正、复制、哈希都在后台线程做，标题行显示进度，界面不卡。
                gallery_start_import(hwnd, dir, picked);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 as u32 & 0xffff) as i16 as i32;
            let y = ((lparam.0 as u32 >> 16) & 0xffff) as i16 as i32;
            let hover = gallery_hit_index(hwnd, x, y);
            let changed = GALLERY.with(|slot| {
                if let Some(ctx) = slot.borrow_mut().as_mut() {
                    let changed = ctx.hover_index != hover;
                    ctx.hover_index = hover;
                    changed
                } else {
                    false
                }
            });
            if changed {
                let _ = InvalidateRect(hwnd, None, false);
            }
            GALLERY_HOVER.with(|tracking| {
                if !*tracking.borrow() {
                    let mut ev = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut ev);
                    *tracking.borrow_mut() = true;
                }
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            GALLERY_HOVER.with(|tracking| *tracking.borrow_mut() = false);
            let changed = GALLERY.with(|slot| {
                if let Some(ctx) = slot.borrow_mut().as_mut() {
                    let changed = ctx.hover_index.is_some();
                    ctx.hover_index = None;
                    changed
                } else {
                    false
                }
            });
            if changed {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hit = (lparam.0 & 0xffff) as u32;
            if hit == HTCLIENT {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let _ = ScreenToClient(hwnd, &mut pt);
                let interactive = gallery_hit_index(hwnd, pt.x, pt.y).is_some();
                if let Ok(cursor) = LoadCursorW(None, if interactive { IDC_HAND } else { IDC_ARROW }) {
                    SetCursor(cursor);
                }
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                gallery_open_original(hwnd);
            } else if id == 2 {
                let in_preview = GALLERY.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .is_some_and(|ctx| ctx.preview.is_some())
                });
                if in_preview {
                    gallery_exit_preview(hwnd);
                } else if gallery_can_close(hwnd) {
                    let _ = DestroyWindow(hwnd);
                }
            } else if id == 5 {
                if let Some((dir, false)) = gallery_dir_state() {
                    let picked = open_image_picker(hwnd);
                    if !picked.is_empty() {
                        gallery_start_import(hwnd, dir, picked);
                    }
                }
            } else if id == 7 || id == 8 {
                gallery_start_rotate(hwnd, id == 8);
            } else if id == 6 {
                let (dir, path) = GALLERY.with(|slot| {
                    let borrow = slot.borrow();
                    let ctx = borrow.as_ref()?;
                    let idx = ctx.preview_index.or(ctx.hover_index)?;
                    Some((ctx.dir.clone(), ctx.files.get(idx)?.clone()))
                })
                .unwrap_or_default();
                if !path.as_os_str().is_empty() {
                    let answer = message_box(
                        hwnd,
                        &HSTRING::from(format!(
                            "确定删除照片「{}」？\n\n删除后无法恢复（如需保险请先备份）。",
                            path.file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default()
                        )),
                        w!("确认删除"),
                        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                    );
                    if answer == IDYES {
                        let hash = itm_sync::photosync::sha256_file(&path)
                            .map(|h| itm_sync::blob::hex(&h));
                        // 删除标记按「位置 + 内容」记录：只删这一处的这一张，
                        // 不会连带删除其他楼栋目录里内容相同的照片。
                        let rel = photo_rel_path(&path);
                        let recorded = match &hash {
                            Ok(hex) => APP.with(|slot| {
                                let mut app = slot.borrow_mut();
                                match &rel {
                                    Some(rel) => app.data.record_photo_tombstone_at(rel, hex),
                                    None => app.data.record_photo_tombstone(hex),
                                }
                            }),
                            Err(e) => Err(e.clone()),
                        };
                        if let Err(e) = recorded {
                            message_box(
                                hwnd,
                                &HSTRING::from(format!("删除未执行：{e}")),
                                w!("删除失败"),
                                MB_OK | MB_ICONERROR,
                            );
                        } else {
                            match gallery::delete_photo(&dir, &path) {
                                Ok(()) => {
                                    itm_sync::photosync::purge_thumb_cache(&path);
                                    gallery_note_photo_removed(&dir);
                                    gallery_reload(hwnd, &dir, None);
                                }
                                Err(e) => {
                                    // 文件没删掉就把刚写入的墓碑撤掉，避免状态不一致。
                                    if let Ok(hex) = &hash {
                                        let _ = APP.with(|slot| {
                                            let mut app = slot.borrow_mut();
                                            match &rel {
                                                Some(rel) => {
                                                    app.data.revive_photo_if_tombstoned_at(rel, hex)
                                                }
                                                None => app.data.revive_photo_if_tombstoned(hex),
                                            }
                                        });
                                    }
                                    message_box(hwnd, &HSTRING::from(e), w!("删除失败"), MB_OK | MB_ICONERROR);
                                }
                            }
                        }
                    }
                }
            } else if id == 3 {
                if let Some((dir, false)) = gallery_dir_state() {
                    if GALLERY_BUSY
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        if let Ok(mut slot) = GALLERY_PASTE_RESULT.lock() {
                            *slot = None;
                        }
                        let hwnd_val = hwnd.0;
                        std::thread::spawn(move || {
                            // 剪贴板读取、像素转换与 JPEG 编码都在后台线程，避免大图卡住界面。
                            let result = gallery::paste_clipboard_jpeg(&dir, 0);
                            if let Ok(mut slot) = GALLERY_PASTE_RESULT.lock() {
                                *slot = Some(result);
                            }
                            GALLERY_BUSY.store(false, Ordering::SeqCst);
                            unsafe {
                                if IsWindow(HWND(hwnd_val)).as_bool() {
                                    let _ = PostMessageW(
                                        HWND(hwnd_val),
                                        WM_GALLERY_PASTE_DONE,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                            }
                        });
                    }
                }
            }
            LRESULT(0)
        }
        WM_GALLERY_PASTE_DONE => {
            let result = GALLERY_PASTE_RESULT
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            match result {
                Some(Ok(new_path)) => {
                    let dir = GALLERY.with(|slot| slot.borrow().as_ref().map(|ctx| ctx.dir.clone()));
                    if let Some(dir) = dir {
                        gallery_after_paste(hwnd, &dir, new_path);
                    }
                }
                Some(Err(e)) => {
                    let _ = message_box(
                        hwnd,
                        &HSTRING::from(e),
                        w!("粘贴照片失败"),
                        MB_OK | MB_ICONWARNING,
                    );
                }
                None => {}
            }
            LRESULT(0)
        }
        WM_GALLERY_IMPORT_PROGRESS => {
            gallery_import_progress(hwnd, wparam.0, lparam.0 as usize);
            LRESULT(0)
        }
        WM_GALLERY_IMPORT_DONE => {
            gallery_import_done(hwnd);
            LRESULT(0)
        }
        WM_GALLERY_ROTATE_DONE => {
            let clockwise = GALLERY_ROTATE_CW.with(|slot| slot.replace(true));
            gallery_rotate_done(hwnd, clockwise);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            let in_preview = GALLERY.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .is_some_and(|ctx| ctx.preview.is_some())
            });
            if !in_preview {
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                GALLERY.with(|slot| {
                    if let Some(ctx) = slot.borrow_mut().as_mut() {
                        let max = gallery_scroll_max(rect.right, rect.bottom, ctx.files.len(), ctx.scale);
                        let step = ((96.0 * ctx.scale) as i32).max(1);
                        ctx.wheel_remainder += delta;
                        let ticks = ctx.wheel_remainder / 120;
                        if ticks != 0 {
                            ctx.scroll = (ctx.scroll - ticks * step).clamp(0, max);
                            ctx.wheel_remainder -= ticks * 120;
                        }
                    }
                });
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            GALLERY.with(|slot| {
                if let Some(ctx) = slot.borrow_mut().as_mut() {
                    let max = gallery_scroll_max(rect.right, rect.bottom, ctx.files.len(), ctx.scale);
                    ctx.scroll = ctx.scroll.clamp(0, max);
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let key = wparam.0 as u16;
            let in_preview = GALLERY.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .is_some_and(|ctx| ctx.preview.is_some())
            });
            match key {
                0x1B => {
                    if in_preview {
                        gallery_exit_preview(hwnd);
                    } else if gallery_can_close(hwnd) {
                        let _ = DestroyWindow(hwnd);
                    }
                    LRESULT(0)
                }
                // 预览里按 R / L 旋转照片（只读查看时无效）。
                0x52 | 0x4C if in_preview => {
                    gallery_start_rotate(hwnd, key == 0x52);
                    LRESULT(0)
                }
                0x25 | 0x27 if in_preview => {
                    let delta: i32 = if key == 0x27 { 1 } else { -1 };
                    let (len, current) = GALLERY.with(|slot| {
                        slot.borrow()
                            .as_ref()
                            .map(|ctx| (ctx.files.len(), ctx.preview_index.unwrap_or(0)))
                            .unwrap_or((0, 0))
                    });
                    let next = current as i32 + delta;
                    if len > 0 && next >= 0 && (next as usize) < len {
                        gallery_show_index(hwnd, next as usize);
                    }
                    LRESULT(0)
                }
                0x21 | 0x22 | 0x24 | 0x23 | 0x26 | 0x28 if !in_preview => {
                    let mut rect = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rect);
                    GALLERY.with(|slot| {
                        if let Some(ctx) = slot.borrow_mut().as_mut() {
                            let scale = ctx.scale;
                            let max = gallery_scroll_max(rect.right, rect.bottom, ctx.files.len(), scale);
                            let cell_h = (G_CELL_H as f32 * scale) as i32;
                            let header = (G_HEADER as f32 * scale) as i32;
                            let page = (rect.bottom - header).max(cell_h);
                            match key {
                                0x21 => ctx.scroll -= page,
                                0x22 => ctx.scroll += page,
                                0x24 => ctx.scroll = 0,
                                0x23 => ctx.scroll = max,
                                0x26 => ctx.scroll -= cell_h,
                                _ => ctx.scroll += cell_h,
                            }
                            ctx.scroll = ctx.scroll.clamp(0, max);
                        }
                    });
                    let _ = InvalidateRect(hwnd, None, false);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
        WM_CLOSE => {
            if gallery_can_close(hwnd) {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            GALLERY.with(|slot| *slot.borrow_mut() = None);
            GALLERY_HWND.with(|slot| slot.set(HWND(0)));
            if let Ok(mut slot) = GALLERY_PASTE_RESULT.lock() {
                *slot = None;
            }
            if let Ok(mut slot) = GALLERY_IMPORT_RESULT.lock() {
                *slot = None;
            }
            if let Ok(mut slot) = GALLERY_ROTATE_RESULT.lock() {
                *slot = None;
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 相册有后台任务（导入 / 粘贴 / 旋转）在进行时不能关窗，避免处理到一半的结果丢失。
unsafe fn gallery_can_close(hwnd: HWND) -> bool {
    if GALLERY_BUSY.load(Ordering::SeqCst) {
        message_box(
            hwnd,
            &HSTRING::from("正在处理照片，请等处理完成后再关闭。"),
            w!("请稍候"),
            MB_OK | MB_ICONINFORMATION,
        );
        return false;
    }
    true
}

/// 粘贴照片成功后的界面刷新（在后台线程完成后由 WM_GALLERY_PASTE_DONE 调用）。
unsafe fn gallery_after_paste(hwnd: HWND, dir: &std::path::Path, new_path: PathBuf) {
    gallery_note_pasted_photo(dir, &new_path);
    let scale = GALLERY.with(|slot| slot.borrow().as_ref().map(|ctx| ctx.scale).unwrap_or(1.0));
    let files = gallery::list_images(dir);
    let new_index = files.iter().position(|p| p == &new_path);
    let thumbs = gallery_decode_thumbs(&files, scale, new_index);
    let mut rect = RECT::default();
    let _ = GetClientRect(hwnd, &mut rect);
    GALLERY.with(|slot| {
        if let Some(ctx) = slot.borrow_mut().as_mut() {
            ctx.files = files;
            ctx.thumbs = thumbs;
            ctx.lazy_thumbs.clear();
            ctx.note = None;
            ctx.preview = None;
            ctx.preview_index = None;
            ctx.wheel_remainder = 0;
            let max = gallery_scroll_max(rect.right, rect.bottom, ctx.files.len(), ctx.scale);
            if let Some(idx) = new_index {
                let cols = gallery_cols(rect.right, ctx.scale).max(1) as usize;
                let row = (idx / cols) as i32;
                let cell_h = (G_CELL_H as f32 * ctx.scale) as i32;
                let header = (G_HEADER as f32 * ctx.scale) as i32;
                let target = row * cell_h - (rect.bottom - header) / 2;
                ctx.scroll = target.clamp(0, max);
            } else {
                ctx.scroll = max;
            }
        }
    });
    gallery_show_preview_buttons(false);
    let _ = InvalidateRect(hwnd, None, false);
}

/// 重新扫描目录并刷新缩略图；`select` 为需要定位到的文件。
unsafe fn gallery_reload(hwnd: HWND, dir: &std::path::Path, select: Option<PathBuf>) {
    let scale = GALLERY.with(|slot| slot.borrow().as_ref().map(|ctx| ctx.scale).unwrap_or(1.0));
    let files = gallery::list_images(dir);
    let new_index = select.and_then(|p| files.iter().position(|f| f == &p));
    let thumbs = gallery_decode_thumbs(&files, scale, new_index);
    let mut rect = RECT::default();
    let _ = GetClientRect(hwnd, &mut rect);
    GALLERY.with(|slot| {
        if let Some(ctx) = slot.borrow_mut().as_mut() {
            ctx.files = files;
            ctx.thumbs = thumbs;
            ctx.lazy_thumbs.clear();
            ctx.note = None;
            ctx.preview = None;
            ctx.preview_index = None;
            ctx.wheel_remainder = 0;
            let max = gallery_scroll_max(rect.right, rect.bottom, ctx.files.len(), ctx.scale);
            if let Some(idx) = new_index {
                let cols = gallery_cols(rect.right, ctx.scale).max(1) as usize;
                let row = (idx / cols) as i32;
                let cell_h = (G_CELL_H as f32 * ctx.scale) as i32;
                let header = (G_HEADER as f32 * ctx.scale) as i32;
                let target = row * cell_h - (rect.bottom - header) / 2;
                ctx.scroll = target.clamp(0, max);
            } else {
                ctx.scroll = 0;
            }
        }
    });
    gallery_show_preview_buttons(false);
    let _ = InvalidateRect(hwnd, None, false);
}

/// 照片被删除后同步界面计数（巡检/承租列表里的张数）。
fn gallery_note_photo_removed(dir: &std::path::Path) {
    let owner = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let month = dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let project = dir
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("");
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        app.data.stats.photos = app.data.stats.photos.saturating_sub(1);
        for row in &mut app.data.inspections {
            if safe_name(&row.month) == month
                && safe_name(&row.building_id) == owner
                && safe_name(&row.project_key) == project
            {
                row.photos = row.photos.saturating_sub(1);
            }
        }
        for row in &mut app.data.buildings {
            if safe_name(&row.id) == owner {
                row.photos = row.photos.saturating_sub(1);
            }
        }
        for row in &mut app.data.visits {
            if safe_name(&row.month) == month
                && safe_name(&row.tenant_id) == owner
                && safe_name(&row.project_key) == project
            {
                row.photos = row.photos.saturating_sub(1);
            }
        }
        data::bump_rev();
        app.rows_cache = None;
        app.diag = None;
    });
}

unsafe fn open_image_picker(parent: HWND) -> Vec<PathBuf> {
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST,
        OFN_HIDEREADONLY, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut out = Vec::new();
    let mut buffer = vec![0u16; 64 * 1024];
    let filter: Vec<u16> = "图片 (*.jpg;*.jpeg;*.png;*.bmp)\0*.jpg;*.jpeg;*.png;*.bmp\0所有文件 (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title: Vec<u16> = "选择现场照片\0".encode_utf16().collect();
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: parent,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buffer.as_mut_ptr()),
        nMaxFile: buffer.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_ALLOWMULTISELECT | OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_HIDEREADONLY,
        ..Default::default()
    };
    if !GetOpenFileNameW(&mut ofn).as_bool() {
        return out;
    }
    // 多选时返回 "目录\0文件1\0文件2\0\0"
    let mut parts: Vec<String> = Vec::new();
    let mut start_idx = 0usize;
    for i in 0..buffer.len() {
        if buffer[i] == 0 {
            if i == start_idx {
                break;
            }
            parts.push(String::from_utf16_lossy(&buffer[start_idx..i]));
            start_idx = i + 1;
        }
    }
    if parts.len() == 1 {
        out.push(PathBuf::from(&parts[0]));
    } else if parts.len() > 1 {
        let dir = PathBuf::from(&parts[0]);
        for name in &parts[1..] {
            out.push(dir.join(name));
        }
    }
    out
}

/// 打开相册窗口。`read_only` 为 true 时只用于查看（如消防安全场所码）：
/// 没有粘贴 / 选择 / 删除 / 旋转，也不接受拖入文件。
unsafe fn open_gallery(parent: HWND, dir: PathBuf, read_only: bool) {
    if GALLERY.with(|slot| slot.borrow().is_some()) {
        return;
    }
    gallery::init_com();
    let files = gallery::list_images(&dir);
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    // 旧照片目录迁移撞名时数据层只写警告，状态栏/诊断页之外看不到；相册标题也提示一句。
    let photo_warning = APP.with(|slot| {
        slot.borrow()
            .data
            .warnings
            .iter()
            .any(|w| w.contains("照片") || w.contains("目录迁移"))
    });
    let base_title = if read_only { "查看图片" } else { "照片" };
    let title_text = if photo_warning {
        format!("{base_title} · 部分旧照片目录未归类，详见 设置→诊断")
    } else {
        base_title.to_string()
    };
    let title = HSTRING::from(title_text);
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        960.0,
        660.0,
        base_scale,
        dpi,
    );
    // 首屏最多解码 48 张缩略图，其余点击时按需解码，避免一次吃光内存。
    let thumbs = gallery_decode_thumbs(&files, scale, None);
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmPhotoGallery"),
        &title,
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    GALLERY_HWND.with(|slot| slot.set(dialog));
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let paste_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("粘贴照片"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_PUSHBUTTON as u32),
        sx(200.0),
        sx(570.0),
        sx(124.0),
        sx(34.0),
        dialog,
        HMENU(3),
        instance,
        None,
    );
    let pick_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("选择照片"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_PUSHBUTTON as u32),
        sx(332.0),
        sx(570.0),
        sx(124.0),
        sx(34.0),
        dialog,
        HMENU(5),
        instance,
        None,
    );
    let delete_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("删除选中"),
        WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | BS_PUSHBUTTON as u32),
        sx(464.0),
        sx(570.0),
        sx(124.0),
        sx(34.0),
        dialog,
        HMENU(6),
        instance,
        None,
    );
    let open_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("用系统程序打开"),
        WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | BS_PUSHBUTTON as u32),
        sx(596.0),
        sx(570.0),
        sx(150.0),
        sx(34.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let back_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("返回列表"),
        WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | BS_PUSHBUTTON as u32),
        sx(754.0),
        sx(570.0),
        sx(96.0),
        sx(34.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    // 预览时显示：方向自动识别错了，可以手动转正（原地改像素，不裁剪）。
    let rotate_left_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("向左转"),
        WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | BS_PUSHBUTTON as u32),
        sx(200.0),
        sx(570.0),
        sx(124.0),
        sx(34.0),
        dialog,
        HMENU(7),
        instance,
        None,
    );
    let rotate_right_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("向右转"),
        WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | BS_PUSHBUTTON as u32),
        sx(332.0),
        sx(570.0),
        sx(124.0),
        sx(34.0),
        dialog,
        HMENU(8),
        instance,
        None,
    );
    for handle in [
        paste_btn,
        pick_btn,
        delete_btn,
        open_btn,
        back_btn,
        rotate_left_btn,
        rotate_right_btn,
    ] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    // 允许把图片文件直接拖进照片窗口（只读查看时不接受）。
    let _ = windows::Win32::UI::Shell::DragAcceptFiles(dialog, !read_only);
    GALLERY.with(|slot| {
        *slot.borrow_mut() = Some(GalleryCtx {
            dir: dir.clone(),
            files,
            thumbs,
            lazy_thumbs: Vec::new(),
            preview: None,
            preview_index: None,
            scroll: 0,
            wheel_remainder: 0,
            hover_index: None,
            scale,
            paste_btn,
            pick_btn,
            delete_btn,
            open_btn,
            back_btn,
            rotate_left_btn,
            rotate_right_btn,
            read_only,
            note: None,
        });
    });
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    // 离屏（自动化测试）时不激活窗口、不抢焦点。
    let show = if OFFSCREEN.load(Ordering::Relaxed) {
        SW_SHOWNOACTIVATE
    } else {
        SW_SHOW
    };
    let _ = ShowWindow(dialog, show);
    if !OFFSCREEN.load(Ordering::Relaxed) {
        let _ = SetFocus(dialog);
    }
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        if !IsDialogMessageW(dialog, &mut msg).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
    let _ = DeleteObject(HGDIOBJ(font.0));
}

/// 首次配对提示节流：同一设备 60 秒内只提示一次，避免对方反复连接时反复弹模态框抢焦点。
static PAIR_PROMPT_AT: Mutex<Option<([u8; 16], Instant)>> = Mutex::new(None);
const PAIR_PROMPT_GAP: Duration = Duration::from_secs(60);

fn pair_prompt_due(
    last: Option<([u8; 16], Instant)>,
    device: [u8; 16],
    now: Instant,
    gap: Duration,
) -> bool {
    match last {
        Some((id, at)) if id == device && now.duration_since(at) < gap => false,
        _ => true,
    }
}

fn pair_prompt_allowed(device: [u8; 16]) -> bool {
    let now = Instant::now();
    if let Ok(mut slot) = PAIR_PROMPT_AT.lock() {
        if !pair_prompt_due(*slot, device, now, PAIR_PROMPT_GAP) {
            return false;
        }
        *slot = Some((device, now));
    }
    true
}

/// accept 连续失败的退避时间：200ms 起指数增长、上限 5 秒，避免空转占满一个核。
fn accept_backoff(failures: u32) -> Duration {
    Duration::from_millis((200u64 << failures.min(5)).min(5_000))
}

/// 同步完成提示：只有首次配对才提示核对码，已配对设备没有码可对。
fn sync_done_message(
    pulled: usize,
    pushed: usize,
    photo_note: &str,
    first_pair: bool,
    code: &str,
) -> String {
    let pair_note = if first_pair {
        format!("；对端校验码 {code}（应与对方屏幕一致）")
    } else {
        String::new()
    };
    format!("同步完成：拉取 {pulled} 条、推送 {pushed} 条{photo_note}{pair_note}")
}

/// 首次与新设备配对时，在握手完成后、传输任何数据之前要求用户核对 SAS。
fn confirm_pairing(hwnd_val: isize, code: &str) -> Result<(), String> {
    let (tx, rx) = mpsc::channel::<bool>();
    if let Ok(mut slot) = SYNC_PROMPT_CODE.lock() {
        *slot = Some(code.to_string());
    }
    if let Ok(mut slot) = SYNC_PROMPT_TX.lock() {
        *slot = Some(tx);
    }
    let posted = unsafe {
        IsWindow(HWND(hwnd_val)).as_bool()
            && PostMessageW(HWND(hwnd_val), WM_SYNC_PROMPT, WPARAM(0), LPARAM(0)).is_ok()
    };
    let approved = if posted {
        rx.recv_timeout(Duration::from_secs(180)).unwrap_or(false)
    } else {
        false
    };
    if let Ok(mut slot) = SYNC_PROMPT_CODE.lock() {
        *slot = None;
    }
    if let Ok(mut slot) = SYNC_PROMPT_TX.lock() {
        *slot = None;
    }
    if !posted {
        return Err("主窗口不可用，同步已取消".to_string());
    }
    if approved {
        Ok(())
    } else {
        Err("已取消同步：未确认对端校验码".to_string())
    }
}

fn parse_hex16(text: &str) -> Option<[u8; 16]> {
    let text = text.trim();
    // 多字节字符的字节长度可能是 32，但按字节切片会落在字符中间而崩溃。
    if text.len() != 32 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn set_server_status(text: String) {
    note_fmt!("sync server: {text}");
    op_log(&format!("同步服务：{text}"));
    if let Ok(mut slot) = SERVER_STATUS.lock() {
        *slot = text;
    }
}

/// 启动同步监听（唯一监听端口：7837，先 Noise 握手再解析业务）与 UDP 局域网发现响应。
fn start_sync_server(hwnd: HWND, data_dir: PathBuf) {
    let root = data_dir.parent().unwrap_or(&data_dir).to_path_buf();
    let sync_dir = root.join("sync");
    let identity = match DeviceIdentity::load_or_create(&sync_dir) {
        Ok(id) => id,
        Err(e) => {
            set_server_status(format!("本机同步服务未启动：加载设备身份失败（{e}）"));
            return;
        }
    };
    let listener = match TcpListener::bind(("0.0.0.0", SYNC_PORT)) {
        Ok(l) => l,
        Err(e) => {
            set_server_status(format!(
                "本机同步服务未监听：端口 {SYNC_PORT} 被占用或不可用（{e}）"
            ));
            return;
        }
    };
    let discovery_note = match itm_sync::discover::bind_responder(itm_sync::discover::DISCOVERY_PORT) {
        Ok(socket) => {
            let self_id = identity.device_id();
            let hostname = itm_sync::discover::local_hostname();
            std::thread::spawn(move || {
                itm_sync::discover::respond_loop(socket, self_id, SYNC_PORT, hostname);
            });
            format!("局域网发现端口 {}", itm_sync::discover::DISCOVERY_PORT)
        }
        Err(e) => format!("局域网发现不可用（{e}）"),
    };
    let blobs = match BlobStore::new(&root.join("blobs")) {
        Ok(blobs) => blobs,
        Err(e) => {
            set_server_status(format!("本机同步服务未启动：初始化照片对象库失败（{e}）"));
            return;
        }
    };
    set_server_status(format!(
        "本机同步服务已监听 0.0.0.0:{SYNC_PORT} · {discovery_note}"
    ));
    let keys = identity.keys.clone();
    let self_device = identity.device_id();
    let hwnd_val = hwnd.0;
    std::thread::spawn(move || {
        let mut failures = 0u32;
        loop {
            let mut conn = match Connection::accept(&listener, &keys, None) {
                Ok(conn) => {
                    failures = 0;
                    conn
                }
                Err(e) => {
                    failures = failures.saturating_add(1);
                    let wait = accept_backoff(failures);
                    op_log(&format!(
                        "同步服务 accept 失败（连续 {failures} 次，{} 毫秒后重试）：{e}",
                        wait.as_millis()
                    ));
                    note_fmt!("server accept: {e}");
                    std::thread::sleep(wait);
                    continue;
                }
            };
            if conn.peer.device_id == self_device {
                continue;
            }
            let lease = match acquire_sync_lease(Duration::from_secs(30)) {
                Ok(lease) => lease,
                Err(e) => {
                    note_fmt!("server sync rejected: {e}");
                    op_log(&format!("同步服务拒绝连接：{e}"));
                    let _ = conn.send(&itm_sync::protocol::Message::Error { code: 4, text: e });
                    continue;
                }
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || -> Result<(usize, usize), String> {
                    let mut store = Store::open(&root.join("itm.db"))?;
                    store.enable_sync(Box::new(keys.clone()))?;
                    store.ensure_initial_ops()?;
                    let device = conn.peer.device_id;
                    if let Some(existing) = store.peer_by_id(&device)? {
                        if existing.ed25519_pub != conn.peer.ed25519_public {
                            return Err(
                                "对端身份密钥发生变化，已拒绝同步；请核对对方设备，确认无误后重新配对"
                                    .into(),
                            );
                        }
                    } else {
                        if !pair_prompt_allowed(device) {
                            return Err(
                                "对方电脑 60 秒内已提示过核对该设备的校验码，请等对方确认或稍后再试"
                                    .into(),
                            );
                        }
                        conn.set_read_timeout(Some(Duration::from_secs(240)));
                        confirm_pairing(hwnd_val, &conn.pairing_code)?;
                        conn.set_read_timeout(Some(Duration::from_secs(90)));
                    }
                    let stats = serve_once(&mut store, Some(&blobs), &mut conn)?;
                    // 首次配对只有整次同步真正成功后才记入已配对列表；
                    // 中途取消/失败不落库，下次仍会要求核对校验码。
                    store.save_peer(
                        &device,
                        &conn.peer.ed25519_public,
                        &conn.peer.x25519_public,
                        &conn.remote_addr,
                    )?;
                    Ok((stats.pulled + stats.pushed, stats.photos_pulled))
                },
            ))
            .unwrap_or_else(|_| Err("同步服务处理连接时异常退出".to_string()));
            drop(lease);
            match result {
                Ok((ops, photos)) => {
                    note_fmt!("server sync ok: {ops} ops, {photos} photos");
                    op_log(&format!("同步服务完成：{ops} 条操作，{photos} 张照片"));
                    unsafe {
                        if IsWindow(HWND(hwnd_val)).as_bool() {
                            let _ = PostMessageW(
                                HWND(hwnd_val),
                                WM_SYNC_INCOMING,
                                WPARAM(ops),
                                LPARAM(0),
                            );
                        }
                    }
                }
                Err(e) => {
                    let msg = format!("服务端同步处理失败：{e}");
                    op_log(&msg);
                    note_fmt!("server sync failed: {e}");
                    if let Ok(mut slot) = SERVER_FAILURE.lock() {
                        *slot = Some(msg);
                    }
                    unsafe {
                        if IsWindow(HWND(hwnd_val)).as_bool() {
                            let _ = PostMessageW(
                                HWND(hwnd_val),
                                WM_SERVER_SYNC_FAILED,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                }
            }
        }
    });
}

fn start_sync(hwnd: HWND, data_dir: PathBuf, addr: String) -> bool {
    if TASK_RUNNING.lock().map(|running| *running).unwrap_or(false) {
        return false;
    }
    if let Ok(mut running) = SYNC_RUNNING.lock() {
        if *running {
            return false;
        }
        *running = true;
    }
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        app.busy = Some("正在同步…");
    });
    let _ = unsafe { InvalidateRect(hwnd, None, false) };
    let hwnd_val = hwnd.0;
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<String, String> {
            let _lease = acquire_sync_lease(Duration::from_secs(30))?;
            let root = data_dir.parent().unwrap_or(&data_dir).to_path_buf();
            let sync_dir = root.join("sync");
            let identity = DeviceIdentity::load_or_create(&sync_dir)?;
            let db_path = root.join("itm.db");
            let photos_root = root.join("photos");
            let blobs = BlobStore::new(&root.join("blobs"))?;
            let mut store = Store::open(&db_path)?;
            store.enable_sync(Box::new(identity.keys.clone()))?;
            store.ensure_initial_ops()?;
            let mut conn = Connection::connect(&addr, &identity.keys, None)?;
            let device = conn.peer.device_id;
            let mut first_pair = false;
            if let Some(existing) = store.peer_by_id(&device)? {
                if existing.ed25519_pub != conn.peer.ed25519_public {
                    return Err(
                        "对端身份密钥发生变化，已拒绝同步；请核对对方设备，确认无误后重新配对"
                            .into(),
                    );
                }
            } else {
                first_pair = true;
                // 首次配对：校验码核对通过后才继续读取/写入任何数据。
                // 确认等待最多 180 秒，期间放宽读超时，避免对端晚点确认时先确认方提前断开。
                conn.set_read_timeout(Some(Duration::from_secs(240)));
                confirm_pairing(hwnd_val, &conn.pairing_code)?;
                conn.set_read_timeout(Some(Duration::from_secs(90)));
            }
            let stats =
                client_sync_with_photos(&mut store, &mut conn, Some(&data_dir), &photos_root, &blobs)?;
            store.save_peer(
                &device,
                &conn.peer.ed25519_public,
                &conn.peer.x25519_public,
                &addr,
            )?;
            let _ = fs::write(sync_dir.join("peer-addr.txt"), &addr);
            let mut photo_note = if stats.photos_pulled > 0 {
                format!("，接收照片 {} 张", stats.photos_pulled)
            } else {
                String::new()
            };
            // 单张照片读不了时同步不整体失败，结束时把跳过张数告诉用户。
            if let Some(notice) = &stats.photos_notice {
                photo_note.push_str(notice);
            }
            if stats.photos_skipped > 0 {
                photo_note.push_str(&format!("，{} 张照片未能读取已跳过", stats.photos_skipped));
            }
            op_log(&format!(
                "同步完成：拉取 {} 条、推送 {} 条{}",
                stats.pulled, stats.pushed, photo_note
            ));
            Ok(sync_done_message(
                stats.pulled,
                stats.pushed,
                &photo_note,
                first_pair,
                &conn.pairing_code,
            ))
        }),
        )
        .unwrap_or_else(|_| Err("同步线程异常退出，请重试".to_string()));
        if let Ok(mut slot) = SYNC_RESULT.lock() {
            *slot = Some(result);
        }
        if let Ok(mut running) = SYNC_RUNNING.lock() {
            *running = false;
        }
        unsafe {
            if IsWindow(HWND(hwnd_val)).as_bool() {
                let _ = PostMessageW(HWND(hwnd_val), WM_SYNC_DONE, WPARAM(0), LPARAM(0));
            }
        }
    });
    true
}

unsafe fn sync_discovered_refresh(dialog: HWND) {
    let list = GetDlgItem(dialog, 805);
    let _ = SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    let peers = DISCOVERED
        .lock()
        .map(|slot| slot.clone())
        .unwrap_or_default();
    let hint = GetDlgItem(dialog, 806);
    let running = DISCOVERY_RUNNING.lock().map(|r| *r).unwrap_or(false);
    if running {
        let _ = SetWindowTextW(
            hint,
            &HSTRING::from("正在搜索局域网设备…（约 2 秒）"),
        );
        return;
    }
    if peers.is_empty() {
        let wide = wide_str("（没有发现局域网设备，请确认对方已打开本程序并在同一网络）");
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
        let _ = SetWindowTextW(
            hint,
            &HSTRING::from("点击「搜索局域网」发现同网设备，选中后填入地址（需核对 6 位校验码）"),
        );
    } else {
        for peer in &peers {
            let id_text: String = peer
                .device_id
                .iter()
                .take(4)
                .map(|b| format!("{b:02X}"))
                .collect();
            let item = format!("{}  ·  {}  ·  {}", peer.addr, peer.name, id_text);
            let wide = wide_str(&item);
            let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
        }
        let _ = SetWindowTextW(
            hint,
            &HSTRING::from(format!(
                "发现 {} 台设备：选中一行可填入上方地址（首次连接仍需双方核对 6 位校验码）",
                peers.len()
            )),
        );
    }
}

unsafe fn sync_fill_from_discovered(dialog: HWND) {
    let list = GetDlgItem(dialog, 805);
    let sel = SendMessageW(list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
    if sel < 0 {
        return;
    }
    let peers = DISCOVERED
        .lock()
        .map(|slot| slot.clone())
        .unwrap_or_default();
    let Some(peer) = peers.get(sel as usize) else {
        return;
    };
    let edit = GetDlgItem(dialog, 801);
    let _ = SetWindowTextW(edit, &HSTRING::from(peer.addr.clone()));
    let _ = SetFocus(edit);
}

unsafe fn sync_start_discovery(dialog: HWND) {
    if let Ok(mut running) = DISCOVERY_RUNNING.lock() {
        if *running {
            return;
        }
        *running = true;
    }
    let self_id = APP.with(|slot| parse_hex16(&slot.borrow().device_id).unwrap_or([0u8; 16]));
    let dialog_val = dialog.0;
    let hint = GetDlgItem(dialog, 806);
    let _ = SetWindowTextW(hint, &HSTRING::from("正在搜索局域网设备…（约 2 秒）"));
    let list = GetDlgItem(dialog, 805);
    let _ = SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    std::thread::spawn(move || {
        let found = itm_sync::discover::discover(
            self_id,
            Duration::from_millis(1800),
            &[],
        )
        .unwrap_or_default();
        if let Ok(mut slot) = DISCOVERED.lock() {
            *slot = found;
        }
        if let Ok(mut running) = DISCOVERY_RUNNING.lock() {
            *running = false;
        }
        unsafe {
            if IsWindow(HWND(dialog_val)).as_bool() {
                let _ = PostMessageW(HWND(dialog_val), WM_DISCOVERY_DONE, WPARAM(0), LPARAM(0));
            }
        }
    });
}

unsafe fn open_sync_dialog(parent: HWND) {
    if SYNC_DIALOG.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        620.0,
        560.0,
        base_scale,
        dpi,
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmSyncDialog"),
        w!("同步到另一台电脑"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let static_text = |text: &HSTRING, top: f32, width: f32, height: f32, id: usize| {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            text,
            WS_CHILD | WS_VISIBLE,
            sx(24.0),
            sx(top),
            sx(width),
            sx(height),
            dialog,
            HMENU(id as isize),
            instance,
            None,
        )
    };
    let addr_label = static_text(&HSTRING::from("对方地址"), 28.0, 88.0, 24.0, 0);
    let edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(116.0),
        sx(22.0),
        sx(480.0),
        sx(32.0),
        dialog,
        HMENU(801),
        instance,
        None,
    );
    let device = APP.with(|slot| slot.borrow().device_id.clone());
    let info = static_text(
        &HSTRING::from(format!("本机设备 ID：{device}")),
        64.0,
        572.0,
        22.0,
        0,
    );
    let server_status = SERVER_STATUS
        .lock()
        .map(|slot| slot.clone())
        .unwrap_or_default();
    let server_status = if server_status.is_empty() {
        "本机同步服务状态未知（可能尚未启动）".to_string()
    } else {
        server_status
    };
    let server_label = static_text(&HSTRING::from(server_status), 88.0, 572.0, 22.0, 807);
    let hint = static_text(
        &HSTRING::from("首次连接新电脑会弹出 6 位校验码，双方核对一致后才开始传输；已配对设备直接校验公钥。已同步设备可通过对等中继转发，无需服务器。"),
        112.0,
        572.0,
        40.0,
        0,
    );
    let search_lan = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("搜索局域网"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_PUSHBUTTON as u32,
        ),
        sx(24.0),
        sx(166.0),
        sx(130.0),
        sx(38.0),
        dialog,
        HMENU(4),
        instance,
        None,
    );
    let start = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("开始同步"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(360.0),
        sx(166.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_PUSHBUTTON as u32,
        ),
        sx(486.0),
        sx(166.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    let peers_label = static_text(
        &HSTRING::from("已配对设备（解绑后再次同步需要重新核对 6 位校验码）"),
        218.0,
        572.0,
        24.0,
        0,
    );
    let peers_list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_VSCROLL.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32,
        ),
        sx(24.0),
        sx(244.0),
        sx(572.0),
        sx(110.0),
        dialog,
        HMENU(802),
        instance,
        None,
    );
    let unbind = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("解绑所选"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_PUSHBUTTON as u32,
        ),
        sx(486.0),
        sx(362.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(3),
        instance,
        None,
    );
    let discovered_label = static_text(
        &HSTRING::from("点击「搜索局域网」发现同网设备，选中后填入地址（需核对 6 位校验码）"),
        412.0,
        572.0,
        24.0,
        806,
    );
    let discovered_list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_VSCROLL.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32,
        ),
        sx(24.0),
        sx(440.0),
        sx(572.0),
        sx(96.0),
        dialog,
        HMENU(805),
        instance,
        None,
    );
    for handle in [
        addr_label,
        edit,
        info,
        server_label,
        hint,
        search_lan,
        start,
        cancel,
        peers_label,
        peers_list,
        unbind,
        discovered_label,
        discovered_list,
    ] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    let root = APP.with(|slot| slot.borrow().data.dir.clone());
    let root = root.parent().unwrap_or(&root).to_path_buf();
    let saved = fs::read_to_string(root.join("sync").join("peer-addr.txt")).unwrap_or_default();
    let addr = if saved.trim().is_empty() {
        "127.0.0.1:7837".to_string()
    } else {
        saved.trim().to_string()
    };
    let _ = SetWindowTextW(edit, &HSTRING::from(addr));
    SYNC_DIALOG.with(|slot| *slot.borrow_mut() = Some(dialog));
    style_dialog_controls(dialog);
    sync_peers_refresh(dialog);
    sync_discovered_refresh(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(edit);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
    let _ = DeleteObject(HGDIOBJ(font.0));
}

fn relative_time(ms: Option<i64>) -> String {
    let Some(ms) = ms else {
        return "尚未记录".to_string();
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let diff = (now - ms).max(0) / 1000;
    if diff < 60 {
        "刚刚".to_string()
    } else if diff < 3600 {
        format!("{} 分钟前", diff / 60)
    } else if diff < 86400 {
        format!("{} 小时前", diff / 3600)
    } else {
        format!("{} 天前", diff / 86400)
    }
}

fn peer_device_short(device: &[u8; 16]) -> String {
    device
        .iter()
        .take(4)
        .map(|b| format!("{b:02X}"))
        .collect::<String>()
}

fn sync_peers_snapshot() -> Result<Vec<itm_store::PeerRow>, String> {
    APP.with(|slot| {
        let app = slot.borrow();
        match app.data.store.as_ref() {
            Some(store) => store.peers(),
            None => Err(app
                .data
                .store_error
                .clone()
                .unwrap_or_else(|| "数据库未打开".to_string())),
        }
    })
}

unsafe fn sync_peers_refresh(dialog: HWND) {
    let list = GetDlgItem(dialog, 802);
    let _ = SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    let peers = match sync_peers_snapshot() {
        Ok(peers) => peers,
        Err(_) => Vec::new(),
    };
    if peers.is_empty() {
        let wide = wide_str("（暂无已配对设备，首次同步成功后会自动记录）");
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    } else {
        for peer in &peers {
            let name = if peer.name.trim().is_empty() { "未命名地址" } else { peer.name.as_str() };
            let item = format!(
                "{name}  ·  设备 {}  ·  最近同步：{}",
                peer_device_short(&peer.device),
                relative_time(peer.last_seen_at)
            );
            let wide = wide_str(&item);
            let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
        }
    }
}

unsafe fn sync_peer_unbind(dialog: HWND) {
    let list = GetDlgItem(dialog, 802);
    let sel = SendMessageW(list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
    if sel < 0 {
        return;
    }
    let peers = match sync_peers_snapshot() {
        Ok(peers) => peers,
        Err(e) => {
            let text = HSTRING::from(e);
            let _ = message_box(dialog, &text, w!("读取对端失败"), MB_OK | MB_ICONERROR);
            return;
        }
    };
    let Some(peer) = peers.get(sel as usize) else {
        return;
    };
    let name = if peer.name.trim().is_empty() { "未命名地址".to_string() } else { peer.name.clone() };
    let answer = message_box(
        dialog,
        &HSTRING::from(format!(
            "确定解绑设备 {}（{}）？\n\n解绑后与这台设备再次同步需要重新核对 6 位校验码。",
            name,
            peer_device_short(&peer.device)
        )),
        w!("确认解绑"),
        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
    );
    if answer != IDYES {
        return;
    }
    let device = peer.device;
    let result = APP.with(|slot| {
        let mut app = slot.borrow_mut();
        let Some(store) = app.data.store.as_mut() else {
            return Err(app
                .data
                .store_error
                .clone()
                .unwrap_or_else(|| "数据库未打开".to_string()));
        };
        store.remove_peer(&device)?;
        app.status = Some((format!("已解绑设备 {name}，再次同步需重新核对校验码"), true));
        Ok(())
    });
    if let Err(e) = result {
        let text = HSTRING::from(e);
        let _ = message_box(dialog, &text, w!("解绑失败"), MB_OK | MB_ICONERROR);
    }
    sync_peers_refresh(dialog);
}

unsafe extern "system" fn sync_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let edit = GetDlgItem(hwnd, 801);
                let addr = read_text(edit).trim().to_string();
                if !valid_sync_addr(&addr) {
                    let _ = message_box(
                        hwnd,
                        &HSTRING::from("请填写对方地址，例如 192.168.1.20:7837"),
                        w!("地址不完整"),
                        MB_OK | MB_ICONWARNING,
                    );
                    return LRESULT(0);
                }
                let parent = GetParent(hwnd);
                let data_dir = APP.with(|slot| slot.borrow().data.dir.clone());
                if start_sync(parent, data_dir, addr) {
                    let _ = DestroyWindow(hwnd);
                } else {
                    let _ = message_box(
                        hwnd,
                        &HSTRING::from("已有同步或后台任务正在进行，请稍后再试"),
                        w!("正在处理"),
                        MB_OK | MB_ICONWARNING,
                    );
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            } else if id == 3 {
                sync_peer_unbind(hwnd);
            } else if id == 4 {
                sync_start_discovery(hwnd);
            } else if id == 805 && ((wparam.0 >> 16) & 0xffff) as u16 == LBN_SELCHANGE as u16 {
                sync_fill_from_discovered(hwnd);
            }
            LRESULT(0)
        }
        WM_DISCOVERY_DONE => {
            sync_discovered_refresh(hwnd);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            SYNC_DIALOG.with(|slot| *slot.borrow_mut() = None);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 默认更新源：GitHub Release 的 latest 目录（永远指向最新版本，不用写死版本号）。
/// 每次发版只需把 manifest.txt / manifest.sig / exe / ico 四个文件上传到该 Release，
/// 用户点「在线检查更新」即可验签下载，自动检查也用这个地址。
const DEFAULT_UPDATE_URL: &str =
    "https://github.com/realiven/itm-workben/releases/latest/download/";

fn update_config_paths() -> (PathBuf, PathBuf) {
    let dir = exe_dir().join("updates");
    (dir.join("source.txt"), dir.join("auto.txt"))
}

fn read_update_config() -> (String, bool) {
    let (source, auto) = update_config_paths();
    let saved = fs::read_to_string(source).unwrap_or_default().trim().to_string();
    // 用户没配过更新地址时用内置的默认源；用户配成空串则视为关闭在线更新。
    let url = if saved.is_empty() {
        DEFAULT_UPDATE_URL.to_string()
    } else {
        saved
    };
    let auto_on = fs::read_to_string(auto)
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    (url, auto_on)
}

fn write_update_config(url: &str, auto_on: bool) -> Result<(), String> {
    let (source, auto) = update_config_paths();
    if let Some(dir) = source.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("创建 updates 目录失败：{e}"))?;
    }
    write_atomic(&source, format!("{}\n", url.trim()).as_bytes())?;
    write_atomic(&auto, if auto_on { b"1\n" } else { b"0\n" })?;
    Ok(())
}

unsafe fn open_online_update_dialog(parent: HWND) {
    if ONLINE_DIALOG.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        620.0,
        330.0,
        base_scale,
        dpi,
    );
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmOnlineUpdateDialog"),
        w!("在线检查更新"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let label = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("更新地址（目录 URL，目录内包含 manifest.txt 与 manifest.sig）"),
        WS_CHILD | WS_VISIBLE,
        sx(24.0),
        sx(24.0),
        sx(572.0),
        sx(24.0),
        dialog,
        HMENU(1100),
        instance,
        None,
    );
    let edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(24.0),
        sx(54.0),
        sx(572.0),
        sx(30.0),
        dialog,
        HMENU(1101),
        instance,
        None,
    );
    let auto_check = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("启动时自动检查并下载更新（只下载、不自动安装）"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32,
        ),
        sx(24.0),
        sx(98.0),
        sx(572.0),
        sx(26.0),
        dialog,
        HMENU(1102),
        instance,
        None,
    );
    let (saved_url, saved_auto) = read_update_config();
    let (_, today) = today_strings();
    let note_text = format!(
        "当前版本 v{}（{}）。只下载通过内置发布公钥验签的更新包，下载完成后由你确认安装；自动检查只在启动时执行一次。",
        env!("CARGO_PKG_VERSION"),
        today
    );
    let note = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        &HSTRING::from(note_text),
        WS_CHILD | WS_VISIBLE,
        sx(24.0),
        sx(136.0),
        sx(572.0),
        sx(74.0),
        dialog,
        HMENU(1103),
        instance,
        None,
    );
    let check = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("检查并下载"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32,
        ),
        sx(360.0),
        sx(268.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let close = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("关闭"),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_PUSHBUTTON as u32,
        ),
        sx(486.0),
        sx(268.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [label, edit, auto_check, note, check, close] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    let _ = SetWindowTextW(edit, &HSTRING::from(saved_url));
    set_edit_cue(edit, DEFAULT_UPDATE_URL);
    if saved_auto {
        let _ = SendMessageW(auto_check, 0x00F1, WPARAM(1), LPARAM(0)); // BM_SETCHECK
    }
    ONLINE_DIALOG.with(|slot| *slot.borrow_mut() = Some(dialog));
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(edit);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
    let _ = DeleteObject(HGDIOBJ(font.0));
}

unsafe extern "system" fn online_update_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let url = read_text(GetDlgItem(hwnd, 1101)).trim().to_string();
                if let Err(e) = itm_sync::update::validate_update_url(&url) {
                    let text = HSTRING::from(e);
                    let _ = message_box(hwnd, &text, w!("地址无效"), MB_OK | MB_ICONWARNING);
                    return LRESULT(0);
                }
                let auto_on = SendMessageW(GetDlgItem(hwnd, 1102), 0x00F0, WPARAM(0), LPARAM(0)).0 == 1;
                if let Err(e) = write_update_config(&url, auto_on) {
                    let text = HSTRING::from(e);
                    let _ = message_box(hwnd, &text, w!("保存设置失败"), MB_OK | MB_ICONERROR);
                    return LRESULT(0);
                }
                let root = exe_dir();
                let current = env!("CARGO_PKG_VERSION").to_string();
                let main = GetParent(hwnd);
                if spawn_job(
                    main,
                    BgJob::OnlineUpdate { root, url, current },
                    "正在检查并下载更新…",
                ) {
                    let _ = DestroyWindow(hwnd);
                } else {
                    let _ = message_box(
                        hwnd,
                        &HSTRING::from("已有后台任务在进行，请稍后再试"),
                        w!("正在处理"),
                        MB_OK | MB_ICONWARNING,
                    );
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            ONLINE_DIALOG.with(|slot| *slot.borrow_mut() = None);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn maybe_start_auto_update(hwnd: HWND) {
    let (url, auto_on) = read_update_config();
    if !auto_on || itm_sync::update::validate_update_url(&url).is_err() {
        return;
    }
    let root = exe_dir();
    let current = env!("CARGO_PKG_VERSION").to_string();
    let hwnd_val = hwnd.0;
    std::thread::spawn(move || {
        let result = itm_sync::update::download_update(
            &root,
            &url,
            &itm_sync::update::RELEASE_PUBLIC_KEY,
            &current,
        );
        match result {
            Ok(Some(found)) => {
                if let Ok(mut slot) = AUTO_UPDATE_MSG.lock() {
                    *slot = Some((
                        format!(
                            "发现新版本 v{}，已自动下载；可在设置页点「安装更新包」安装",
                            found.version
                        ),
                        true,
                    ));
                }
                unsafe {
                    if IsWindow(HWND(hwnd_val)).as_bool() {
                        let _ = PostMessageW(HWND(hwnd_val), WM_AUTO_UPDATE, WPARAM(0), LPARAM(0));
                    }
                }
            }
            Ok(None) => note_fmt!("auto update: already up to date"),
            Err(e) => {
                let msg = format!("自动更新检查失败：{e}");
                op_log(&msg);
                note_fmt!("auto update failed: {e}");
                if let Ok(mut slot) = AUTO_UPDATE_MSG.lock() {
                    *slot = Some((msg, false));
                }
                unsafe {
                    if IsWindow(HWND(hwnd_val)).as_bool() {
                        let _ = PostMessageW(HWND(hwnd_val), WM_AUTO_UPDATE, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
    });
}

/// 承租单位整改建议自动生成：先查高频词库精确匹配，再按关键词分组补建议。
fn tenant_advice_for(problems: &[String], library: &[(String, String)]) -> String {
    let mut out: Vec<String> = Vec::new();
    let had_problem_text = problems.iter().any(|p| !clean_problem_text_legacy(p).is_empty());
    for p in problems {
        let text = clean_problem_text_legacy(p);
        if text.is_empty() {
            continue;
        }
        // 与前端 tenantAdviceFor 完全一致：整条命中高频隐患库时，先采用词库的默认建议。
        if let Some(exact) = exact_advice(&text, library) {
            if !out.iter().any(|x| x == exact) {
                out.push(exact.to_string());
            }
            continue;
        }
        let clauses = split_issue_clauses(&text);
        let mut last_hit: Option<usize> = None;
        for (ci, clause) in clauses.iter().enumerate() {
            let mut hits: Vec<&CompiledAdviceRule> = Vec::new();
            let mut max_priority: std::collections::HashMap<&str, u8> =
                std::collections::HashMap::new();
            for rule in compiled_advice_rules() {
                if !rule.regex.is_match(clause) {
                    continue;
                }
                hits.push(rule);
                let entry = max_priority.entry(rule.group).or_insert(0);
                if rule.priority > *entry {
                    *entry = rule.priority;
                }
            }
            // 与前端一致：后半句单独看没有主语时，回并到最近命中的句子再匹配一次。
            if hits.is_empty() {
                if let Some(start) = last_hit {
                    if ci > start {
                        let merged = clauses[start..=ci].join("，");
                        for rule in compiled_advice_rules() {
                            if !rule.regex.is_match(&merged) {
                                continue;
                            }
                            hits.push(rule);
                            let entry = max_priority.entry(rule.group).or_insert(0);
                            if rule.priority > *entry {
                                *entry = rule.priority;
                            }
                        }
                    }
                }
            }
            if hits.is_empty() {
                continue;
            }
            last_hit = Some(ci);
            // 这一句有具体规则时，不再补同类泛建议；同一分组只保留最高优先级规则。
            let has_specific = hits.iter().any(|r| r.priority >= 3);
            for rule in hits {
                if has_specific && rule.priority < 3 {
                    continue;
                }
                if max_priority.get(rule.group).copied().unwrap_or(0) != rule.priority {
                    continue;
                }
                if !out.iter().any(|x| x == rule.advice) {
                    out.push(rule.advice.to_string());
                }
            }
        }
    }
    if out.is_empty() {
        if !had_problem_text {
            return String::new();
        }
        // 有问题项但确实一条规则都没命中时，才给通用兜底。
        out.push(ADVICE_FALLBACK.to_string());
    }
    out.iter()
        .enumerate()
        .map(|(i, a)| format!("{}. {a}", i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}


/// 自动生成的建议被手动改过就按手填处理：导出时不再按当前词库重算。
/// `generated` 是打开对话框时载入的自动文字或最近一次「重新生成」的结果。
fn advice_src_on_save(src: &str, current: &str, generated: Option<&str>) -> String {
    if src == "auto" && generated.map(|g| g.trim() != current.trim()).unwrap_or(true) {
        String::new()
    } else {
        src.to_string()
    }
}

/// 承租报告导出时的整改建议：自动来源按当前词库重算；手填内容优先；
/// 自动结果为空或没有发现问题时回落到旧版模板的「默认整改建议」。
fn tenant_report_advice(
    row: &TenantVisitRow,
    library: &[(String, String)],
    default_advice: &str,
) -> String {
    let problems: Vec<String> = row.issues.iter().map(|i| i.desc.clone()).collect();
    let mut advice = row.advice.clone();
    if row.advice_src == "auto" {
        advice = tenant_advice_for(&problems, library);
    }
    if advice.trim().is_empty() && (problems.is_empty() || row.advice_src == "auto") {
        return default_advice.trim().to_string();
    }
    advice
}

/// 与前端 TENANT_ADVICE_RULES 完全一致：pattern / advice / group / priority。
const ADVICE_FALLBACK: &str =
    "建议限期整改，整改完成后由监督管理部门复查，并留存整改前后照片。";

struct AdviceRule {
    pattern: &'static str,
    advice: &'static str,
    group: &'static str,
    priority: u8,
}

const ADVICE_RULES: &[AdviceRule] = &[
    AdviceRule {
        pattern: r#"安全出口灯具|出口灯.*(故障|损坏|脱落|不亮)|缺少安全出口灯"#,
        advice: "维修、更换或补装安全出口灯具，确保断电后正常点亮。",
        group: "exit-light",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"疏散指示|指示灯具|应急照明|应急灯"#,
        advice: "维修或更换疏散指示、应急照明灯具，并测试应急点亮功能。",
        group: "emergency-light",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"手报|消报|手动报警|消火栓按钮|声光报警|消防广播"#,
        advice: "维修或更换手报、消报、声光报警等报警设备，测试报警信号和联动功能。",
        group: "alarm",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"防火卷帘"#,
        advice: "维修防火卷帘并测试手动、自动和联动降落功能。",
        group: "rollup",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"防火封堵|未封堵|孔洞|空洞"#,
        advice: "对强电间、管道井等孔洞进行防火封堵，恢复防火分隔完整性。",
        group: "firestop",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"线缆杂乱|线路杂乱|私拉乱接|未穿管"#,
        advice: "整理电气线路，拆除私拉乱接，规范穿管敷设。",
        group: "electrical",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"缺少水带|水带.*(丢失|缺失|损坏)|水带连接头"#,
        advice: "补齐消防水带及连接头，规范盘放并定期检查接口。",
        group: "hydrant-hose",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"水枪头|缺少水枪|卷盘水枪"#,
        advice: "补齐消火栓水枪头，检查接口和箱内附件完好。",
        group: "hydrant-nozzle",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"消火栓.*(堵塞|遮挡|柜门|箱门|堆放|存放|违规存放)"#,
        advice: "清理消火栓箱门及箱内违规存放物品，确保箱门可正常开启、器材可取用。",
        group: "hydrant-obstruction",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"消火栓.*(无水|压力不足)"#,
        advice: "检查管网阀门、水泵和供水，恢复正常压力并试水验证。",
        group: "hydrant-water",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"灭火器.*(过期|失压|压力不足|失效|收走|未配置)"#,
        advice: "立即更换、充装或补配灭火器，确保压力指针在绿区，并建立月度检查记录。",
        group: "extinguisher",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"已通知|负责人.*更换"#,
        advice: "跟踪灭火器更换或充装结果，完成后留存照片和检查记录。",
        group: "followup",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"状态卡.*(缺失|缺少|没有)|缺少.*状态卡"#,
        advice: "补齐消火栓检查状态卡，如实记录检查日期和检查结果。",
        group: "record-card",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"状态卡.*(日期|超出|提前)|检查卡.*日期"#,
        advice: "核对并更新检查状态卡，日期应与当月实际检查日期一致，严禁提前填写。",
        group: "record-card",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"未整改"#,
        advice: "对上次检查发现的问题限期完成整改，整改完成后由监督管理部门复查并留存记录。",
        group: "rectification",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"疏散通道.*(杂物|堆放|堵塞|占用)|楼梯.*(杂物|堆放)|疏散楼梯口"#,
        advice: "立即清理疏散通道和楼梯间，保持畅通并纳入日常巡查。",
        group: "evacuation",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"安全出口.*(锁闭|封堵)|锁闭.*安全出口"#,
        advice: "立即解除锁闭和封堵，确保营业期间安全出口畅通。",
        group: "evacuation",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"防火门|闭门器|顺序器|常闭防火门"#,
        advice: "维修闭门器、顺序器并保持常闭防火门关闭。",
        group: "fire-door",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"火灾探测器|探测器.*(故障|遮挡|拆除|误报)"#,
        advice: "维修或更换火灾探测器，清除遮挡并测试报警联动。",
        group: "detector",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"不会使用|培训|演练|员工|疏散路线"#,
        advice: "组织消防培训和实操演练，确保员工会报警、会灭火、会疏散。",
        group: "training",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"消防器材"#,
        advice: "追回并归位消防器材，落实责任人和检查记录。",
        group: "equipment",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"消防设施.*故障|故障.*消防设施|报修"#,
        advice: "登记故障并联系维保单位限期修复，修复前加强巡查。",
        group: "facility-fault",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"灭火器"#,
        advice: "立即检查灭火器配置、压力和有效期，缺失或失效的及时补足、充装或更换。",
        group: "extinguisher",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"疏散通道|安全出口|疏散楼梯|疏散走道|疏散门|疏散条件"#,
        advice: "立即清理、开启或修复疏散设施，保持通道和安全出口畅通。",
        group: "evacuation",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"应急照明|疏散指示"#,
        advice: "更换损坏灯具并测试应急点亮时间，确保断电后有效。",
        group: "emergency-light",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"消火栓"#,
        advice: "检查消火栓箱、水带、水枪和供水压力，确保随时可用。",
        group: "hydrant",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"防火门|闭门器|顺序器"#,
        advice: "维修闭门器、顺序器并保持常闭防火门关闭。",
        group: "fire-door",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"防火卷帘"#,
        advice: "清理卷帘下方障碍物并测试手动、自动和联动降落功能。",
        group: "rollup",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"探测器|报警按钮|消防广播|声光报警"#,
        advice: "维修或更换报警设备，清除遮挡并测试报警联动。",
        group: "alarm",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"电气|电线|插座|配电箱|大功率|线路"#,
        advice: "规范电气线路敷设，更换老化线路，核定用电负荷。",
        group: "electrical",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"电动自行车|锂电池|电池"#,
        advice: "禁止室内停放充电，设置符合要求的集中充电区域。",
        group: "ebike",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"燃气"#,
        advice: "检查燃气软管、阀门和灶具，发现泄漏立即关阀通风并报修。",
        group: "gas",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"油烟|厨房"#,
        advice: "清洗油烟管道和净化器，配齐厨房灭火器材。",
        group: "kitchen",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"违规住人|夹层住人"#,
        advice: "立即搬离住宿人员，恢复经营或仓储用途。",
        group: "residence",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"易燃易爆|危险品"#,
        advice: "清理违规存放物品，设置专用库房并控制存量。",
        group: "flammable",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"装修材料|阻燃|保温材料"#,
        advice: "更换符合阻燃要求的材料并留存检测证明。",
        group: "material",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"动火"#,
        advice: "停止违规动火，办理审批并落实监护和灭火措施。",
        group: "hot-work",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"消防设施.*停用|擅自停用"#,
        advice: "立即恢复消防设施，落实停用审批和替代防范措施。",
        group: "facility-stop",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"维保|台账|记录|制度|责任人|巡查"#,
        advice: "完善消防管理制度和记录，明确责任人并闭环整改。",
        group: "records",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"消防车通道|消防通道"#,
        advice: "清理占用车辆和物品，施划标线并设置禁停标识。",
        group: "fire-lane",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"防盗窗|广告牌|逃生窗"#,
        advice: "开设或恢复逃生口，移除遮挡物。",
        group: "escape-window",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"仓库|冷库|堆垛"#,
        advice: "控制堆垛高度和间距，完善防火分隔和电气防火措施。",
        group: "warehouse",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"水泵|水箱|水池|稳压|接合器|消防电源"#,
        advice: "检查消防水源、水泵、稳压设施和主备电源，恢复正常运行。",
        group: "water-supply",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"标志|标识"#,
        advice: "补齐或更换消防标识，确保清晰可见。",
        group: "signs",
        priority: 1,
    },
];

/// 编译后的规则：只在首次使用时编译一次，导出/预览沿用同一套正则。
struct CompiledAdviceRule {
    regex: regex::Regex,
    advice: &'static str,
    group: &'static str,
    priority: u8,
}

fn compiled_advice_rules() -> &'static [CompiledAdviceRule] {
    static RULES: std::sync::OnceLock<Vec<CompiledAdviceRule>> = std::sync::OnceLock::new();
    RULES.get_or_init(|| {
        ADVICE_RULES
            .iter()
            .map(|r| CompiledAdviceRule {
                regex: regex::Regex::new(r.pattern).expect("内置整改建议规则正则必须有效"),
                advice: r.advice,
                group: r.group,
                priority: r.priority,
            })
            .collect()
    })
}

fn exact_advice<'a>(text: &str, library: &'a [(String, String)]) -> Option<&'a str> {
    library
        .iter()
        .find(|(name, _)| name == text)
        .map(|(_, advice)| advice.as_str())
}

/// 与前端 splitIssueClauses 保持一致：按句内分隔符逐句匹配，避免长句整段命中造成建议串味。
fn split_issue_clauses(text: &str) -> Vec<&str> {
    text.split(['、', '，', '。', '；', ';', ','])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect()
}

fn clean_problem_text_legacy(s: &str) -> String {
    let is_sep = |c: char| matches!(c, '、' | '，' | ',' | '；' | ';' | '。' | '.');
    let mut out = String::new();
    let mut run = 0usize;
    for c in s.trim().chars() {
        if is_sep(c) {
            if run == 0 {
                out.push(c);
            } else if run == 1 {
                out.pop();
                out.push('；');
            }
            run += 1;
        } else {
            run = 0;
            out.push(c);
        }
    }
    out.trim_end_matches(is_sep).trim().to_string()
}

struct TenantEditCtx {
    parent: HWND,
    visit_id: String,
    tenant: String,
    month: String,
    project: String,
    custom: bool,
    date_edit: HWND,
    status_combo: HWND,
    advice_edit: HWND,
    problem_edit: HWND,
    problem_list: HWND,
    photos_btn: HWND,
    l_problem: HWND,
    add_problem: HWND,
    suggest_btn: HWND,
    remove_problem: HWND,
    regen: HWND,
    l_advice: HWND,
    issues: Vec<EditIssue>,
    advice_src: String,
    /// 打开时的记录快照，保存时用来发现同步/恢复期间的并发改动。
    snapshot: VisitSnapshot,
    /// 最近一次自动生成（或打开时载入的自动）文字，用来判断用户是否手改过。
    auto_advice: Option<String>,
    font: HFONT,
}

thread_local! {
    static TENANT_EDIT: RefCell<Option<TenantEditCtx>> = const { RefCell::new(None) };
}

unsafe fn tenant_edit_refresh(ctx: &TenantEditCtx) {
    let _ = SendMessageW(ctx.problem_list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    for issue in ctx.issues.iter().filter(|i| !i.deleted) {
        let line = format!("· {}", issue.desc);
        let wide: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(
            ctx.problem_list,
            LB_ADDSTRING,
            WPARAM(0),
            LPARAM(wide.as_ptr() as isize),
        );
    }
    let abnormal = SendMessageW(ctx.status_combo, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0 == 2;
    for handle in [
        ctx.l_problem,
        ctx.problem_edit,
        ctx.add_problem,
        ctx.suggest_btn,
        ctx.problem_list,
        ctx.remove_problem,
        ctx.regen,
        ctx.l_advice,
        ctx.advice_edit,
    ] {
        let _ = ShowWindow(handle, if abnormal { SW_SHOW } else { SW_HIDE });
    }
}

unsafe fn open_tenant_edit_dialog(parent: HWND, visit_id: String) {
    if TENANT_EDIT.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let snapshot = APP.with(|slot| {
        let app = slot.borrow();
        app.data.visits.iter().find(|r| r.id == visit_id).map(|r| {
            (
                r.tenant.clone(),
                r.month.clone(),
                r.project.clone(),
                r.custom,
                r.date.clone(),
                r.status.clone(),
                r.advice.clone(),
                r.advice_src.clone(),
                r.issues.clone(),
            )
        })
    });
    let Some((tenant, month, project, custom, date, status, advice, advice_src, issues)) = snapshot
    else {
        return;
    };
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let library = APP.with(|slot| slot.borrow().data.problem_library.clone());
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(
        parent,
        style,
        WS_EX_DLGMODALFRAME,
        700.0,
        640.0,
        base_scale,
        dpi,
    );
    let title = format!("承租单位走访 · {tenant} · {month}");
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmTenantEditDialog"),
        &HSTRING::from(title),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateFontW(
        (-15.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let sx = |v: f32| (v * scale) as i32;
    let label = |text: PCWSTR, left: f32, top: f32, width: f32| {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            text,
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
            sx(left),
            sx(top - 4.0),
            sx(width),
            sx(28.0),
            dialog,
            None,
            instance,
            None,
        )
    };
    let edit = |id: usize, left: f32, top: f32, width: f32, multiline: bool| {
        let style = if multiline {
            WINDOW_STYLE(
                WS_CHILD.0
                    | WS_VISIBLE.0
                    | WS_TABSTOP.0
                    | WS_VSCROLL.0
                    | ES_MULTILINE as u32
                    | ES_WANTRETURN as u32
                    | ES_AUTOVSCROLL as u32,
            )
        } else {
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32)
        };
        CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("EDIT"),
            w!(""),
            style,
            sx(left),
            sx(top),
            sx(width),
            sx(if multiline { 110.0 } else { 30.0 }),
            dialog,
            HMENU(id as isize),
            instance,
            None,
        )
    };
    let button = |text: PCWSTR, left: f32, top: f32, width: f32, id: isize, extra: u32| {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            text,
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | extra | BS_OWNERDRAW as u32),
            sx(left),
            sx(top),
            sx(width),
            sx(36.0),
            dialog,
            HMENU(id),
            instance,
            None,
        )
    };
    let l_date = label(w!("检查日期"), 24.0, 24.0, 80.0);
    let date_edit = edit(41, 108.0, 20.0, 180.0, false);
    let l_status = label(w!("状态"), 320.0, 24.0, 50.0);
    let status_combo = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("COMBOBOX"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0,
        ),
        sx(374.0),
        sx(20.0),
        sx(140.0),
        sx(240.0),
        dialog,
        HMENU(42),
        instance,
        None,
    );
    let statuses = ["未检查", "正常", "异常"];
    for name in statuses {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(status_combo, CB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    }
    let status_index = match status.as_str() {
        "正常" => 1,
        "异常" => 2,
        _ => 0,
    };
    let _ = SendMessageW(status_combo, CB_SETCURSEL, WPARAM(status_index), LPARAM(0));
    let l_problem = label(w!("问题项（可整段粘贴）"), 24.0, 70.0, 200.0);
    let problem_edit = edit(43, 24.0, 96.0, 500.0, false);
    let add_problem = button(w!("添加"), 532.0, 96.0, 60.0, 4, BS_PUSHBUTTON as u32);
    let suggest_btn = button(w!("常用词"), 596.0, 96.0, 70.0, 5, BS_PUSHBUTTON as u32);
    let problem_list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32 | WS_VSCROLL.0),
        sx(24.0),
        sx(136.0),
        sx(646.0),
        sx(110.0),
        dialog,
        HMENU(44),
        instance,
        None,
    );
    let remove_problem = button(w!("移除选中"), 24.0, 252.0, 90.0, 6, BS_PUSHBUTTON as u32);
    let regen = button(w!("↻ 重新生成建议"), 122.0, 252.0, 120.0, 7, BS_PUSHBUTTON as u32);
    let l_advice = label(w!("整改建议（自动预填，可修改）"), 24.0, 296.0, 300.0);
    let advice_edit = edit(45, 24.0, 320.0, 646.0, true);
    let photos_btn = button(w!("查看照片"), 24.0, 442.0, 100.0, 8, BS_PUSHBUTTON as u32);
    let save = button(w!("保存"), 460.0, 580.0, 100.0, 1, BS_DEFPUSHBUTTON as u32);
    let cancel = button(w!("取消"), 570.0, 580.0, 100.0, 2, BS_PUSHBUTTON as u32);
    let delete = button(w!("删除"), 24.0, 580.0, 90.0, 3, BS_PUSHBUTTON as u32);
    if !custom {
        let _ = ShowWindow(delete, SW_HIDE);
    }
    for handle in [
        l_date, date_edit, l_status, status_combo, l_problem, problem_edit, add_problem,
        suggest_btn, problem_list, remove_problem, regen, l_advice, advice_edit, photos_btn,
        save, cancel, delete,
    ] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    let _ = SetWindowTextW(date_edit, &HSTRING::from(date.clone()));
    let _ = SetWindowTextW(advice_edit, &HSTRING::from(advice.clone()));
    set_edit_cue(date_edit, "YYYY-MM-DD");
    let edit_issues: Vec<EditIssue> = issues
        .iter()
        .map(|i| EditIssue {
            id: i.id.clone(),
            desc: i.desc.clone(),
            original: i.desc.clone(),
            base: i.base,
            deleted: false,
        })
        .collect();
    let auto_advice = if advice_src == "auto" { Some(advice.clone()) } else { None };
    let snapshot = visit_snapshot_from(&date, &status, &advice, &advice_src, &issues);
    TENANT_EDIT.with(|slot| {
        *slot.borrow_mut() = Some(TenantEditCtx {
            parent,
            visit_id,
            tenant,
            month,
            project,
            custom,
            date_edit,
            status_combo,
            advice_edit,
            problem_edit,
            problem_list,
            photos_btn,
            l_problem,
            add_problem,
            suggest_btn,
            remove_problem,
            regen,
            l_advice,
            issues: edit_issues,
            advice_src,
            snapshot,
            auto_advice,
            font,
        });
    });
    TENANT_EDIT.with(|slot| {
        if let Some(ctx) = slot.borrow().as_ref() {
            tenant_edit_refresh(ctx);
        }
    });
    let _ = library;
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(ctx_focus_first(dialog));
    // 问题项输入框回车 = 点「添加」，不能保存关窗。
    let _enter_target = push_enter_target(problem_edit, 4);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

/// 打开对话框后把焦点放到日期输入框。
unsafe fn ctx_focus_first(dialog: HWND) -> HWND {
    let handle = GetDlgItem(dialog, 41);
    if handle.0 == 0 { dialog } else { handle }
}

unsafe extern "system" fn tenant_edit_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            let notify = ((wparam.0 >> 16) & 0xffff) as u16;
            if id == 42 && notify == 1 {
                TENANT_EDIT.with(|slot| {
                    if let Some(ctx) = slot.borrow().as_ref() {
                        tenant_edit_refresh(ctx);
                    }
                });
                return LRESULT(0);
            }
            if id == 4 {
                let text = TENANT_EDIT.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| read_text(ctx.problem_edit))
                });
                if let Some(text) = text {
                    let items = split_tenant_problem_text(&text);
                    if items.is_empty() {
                        return LRESULT(0);
                    }
                    TENANT_EDIT.with(|slot| {
                        if let Some(ctx) = slot.borrow_mut().as_mut() {
                            for desc in items {
                                if ctx.issues.iter().any(|i| !i.deleted && i.desc == desc) {
                                    continue;
                                }
                                ctx.issues.push(EditIssue {
                                    id: unique_id("ti"),
                                    desc: desc.clone(),
                                    original: String::new(),
                                    base: false,
                                    deleted: false,
                                });
                            }
                            let _ = SetWindowTextW(ctx.problem_edit, &HSTRING::from(""));
                            tenant_edit_refresh(ctx);
                        }
                    });
                }
                return LRESULT(0);
            }
            if id == 5 {
                let (library, existing) = TENANT_EDIT.with(|slot| {
                    let borrow = slot.borrow();
                    let Some(ctx) = borrow.as_ref() else {
                        return (Vec::new(), Vec::new());
                    };
                    let lib = APP.with(|slot| slot.borrow().data.problem_library.clone());
                    (lib, ctx.issues.clone())
                });
                let pool: Vec<String> = library
                    .into_iter()
                    .map(|(p, _)| p)
                    .filter(|p| !existing.iter().any(|i| !i.deleted && &i.desc == p))
                    .collect();
                if let Some(choice) = choose_from_list(hwnd, "常用问题项", &pool) {
                    TENANT_EDIT.with(|slot| {
                        if let Some(ctx) = slot.borrow_mut().as_mut() {
                            ctx.issues.push(EditIssue {
                                id: unique_id("ti"),
                                desc: choice.clone(),
                                original: String::new(),
                                base: false,
                                deleted: false,
                            });
                            tenant_edit_refresh(ctx);
                        }
                    });
                }
                return LRESULT(0);
            }
            if id == 6 {
                let sel = TENANT_EDIT.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|ctx| SendMessageW(ctx.problem_list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0)
                        .unwrap_or(-1)
                });
                if sel >= 0 {
                    TENANT_EDIT.with(|slot| {
                        if let Some(ctx) = slot.borrow_mut().as_mut() {
                            let live: Vec<usize> = ctx
                                .issues
                                .iter()
                                .enumerate()
                                .filter(|(_, i)| !i.deleted)
                                .map(|(idx, _)| idx)
                                .collect();
                            if let Some(&idx) = live.get(sel as usize) {
                                ctx.issues[idx].deleted = true;
                            }
                            tenant_edit_refresh(ctx);
                        }
                    });
                }
                return LRESULT(0);
            }
            if id == 7 {
                let (problems, library) = TENANT_EDIT.with(|slot| {
                    let borrow = slot.borrow();
                    (
                        borrow
                            .as_ref()
                            .map(|ctx| {
                                ctx.issues
                                    .iter()
                                    .filter(|i| !i.deleted)
                                    .map(|i| i.desc.clone())
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default(),
                        APP.with(|slot| slot.borrow().data.problem_library.clone()),
                    )
                });
                let advice = tenant_advice_for(&problems, &library);
                TENANT_EDIT.with(|slot| {
                    if let Some(ctx) = slot.borrow_mut().as_mut() {
                        let _ = SetWindowTextW(ctx.advice_edit, &HSTRING::from(advice.clone()));
                        ctx.advice_src = "auto".to_string();
                        ctx.auto_advice = Some(advice);
                    }
                });
                return LRESULT(0);
            }
            if id == 8 {
                let visit_id = TENANT_EDIT.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|ctx| ctx.visit_id.clone())
                        .unwrap_or_default()
                });
                let dir = APP.with(|slot| {
                    let app = slot.borrow();
                    app.data
                        .visits
                        .iter()
                        .find(|r| r.id == visit_id)
                        .map(|row| app.data.tenant_photo_dir(row))
                });
                let Some(dir) = dir else {
                    return LRESULT(0);
                };
                // 目录不存在时相册显示空即可；真正导入照片时 gallery 自会建目录。
                open_gallery(hwnd, dir, false);
                return LRESULT(0);
            }
            if id == 1 {
                // 打开期间若同步/恢复改写了这条走访，先确认再保存。
                let stale = TENANT_EDIT.with(|slot| {
                    let borrow = slot.borrow();
                    let Some(ctx) = borrow.as_ref() else { return false };
                    APP.with(|app_slot| {
                        let app = app_slot.borrow();
                        visit_snapshot_now(&app, &ctx.visit_id)
                            .map(|now| now != ctx.snapshot)
                            .unwrap_or(false)
                    })
                });
                if stale {
                    let answer = message_box(
                        hwnd,
                        &HSTRING::from("这条记录在打开期间被更新过（可能是同步或恢复备份带来的）。继续保存会用你现在的内容覆盖对方对这条记录的修改。确定保存吗？"),
                        w!("记录已变化"),
                        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                    );
                    if answer != IDYES {
                        return LRESULT(0);
                    }
                }
                let Some((visit_id, date, status_index, advice, advice_src, auto_advice, issues)) = TENANT_EDIT.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| {
                        (
                            ctx.visit_id.clone(),
                            read_text(ctx.date_edit),
                            SendMessageW(ctx.status_combo, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0,
                            read_text(ctx.advice_edit),
                            ctx.advice_src.clone(),
                            ctx.auto_advice.clone(),
                            ctx.issues.clone(),
                        )
                    })
                }) else {
                    return LRESULT(0);
                };
                // 自动生成后被手改过：按手填保存，导出不再重算。
                let advice_src = advice_src_on_save(&advice_src, &advice, auto_advice.as_deref());
                let status = match status_index {
                    1 => "正常".to_string(),
                    2 => "异常".to_string(),
                    _ => "未检查".to_string(),
                };
                let mut issues = issues;
                let live_issues = issues.iter().filter(|i| !i.deleted).count();
                if status != "异常" && live_issues > 0 {
                    let answer = message_box(
                        hwnd,
                        &HSTRING::from(format!(
                            "状态改为「{status}」会移除这 {live_issues} 个问题项，台账里对应行也会一并删除。\n\n确定保存吗？"
                        )),
                        w!("确认修改状态"),
                        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                    );
                    if answer != IDYES {
                        return LRESULT(0);
                    }
                    for issue in &mut issues {
                        issue.deleted = true;
                    }
                }
                match save_tenant_visit_edit_full(
                    &visit_id,
                    date,
                    status,
                    advice,
                    advice_src,
                    issues,
                ) {
                    Ok(()) => {
                        let _ = DestroyWindow(hwnd);
                    }
                    Err(e) => {
                        message_box(
                            hwnd,
                            &HSTRING::from(format!("保存失败：{e}")),
                            w!("保存失败"),
                            MB_OK | MB_ICONERROR,
                        );
                    }
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            } else if id == 3 {
                let Some(key) = TENANT_EDIT.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| ctx.visit_id.clone())
                }) else {
                    return LRESULT(0);
                };
                let answer = message_box(
                    hwnd,
                    &HSTRING::from("确定删除这条新增走访？删除后无法恢复。"),
                    w!("确认删除"),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                );
                if answer == IDYES {
                    let result = APP.with(|slot| {
                        let mut app = slot.borrow_mut();
                        let r = app.data.delete_tenant_visit(&key);
                        if r.is_ok() {
                            app.data.rebuild_ledger();
                            app.rows_cache = None;
                            app.status = Some(("走访记录已删除".to_string(), true));
                        }
                        r
                    });
                    match result {
                        Ok(()) => {
                            let _ = DestroyWindow(hwnd);
                        }
                        Err(e) => {
                            message_box(
                                hwnd,
                                &HSTRING::from(e),
                                w!("删除失败"),
                                MB_OK | MB_ICONERROR,
                            );
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            TENANT_EDIT.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn trim_working_set() {
    unsafe {
        if let Ok(heap) = GetProcessHeap() {
            let _ = HeapSetInformation(heap, HeapOptimizeResources, None, 0);
        }
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

fn release_render() {
    // 连 D2D/DWrite 工厂与文本格式一起丢掉：真正把显存与字体缓存还给系统。
    LAYOUT_CACHE.with(|cache| cache.borrow_mut().clear());
    UI.with(|slot| {
        *slot.borrow_mut() = None;
    });
    trim_working_set();
}

fn arg_value(flag: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == flag {
            return args.next();
        }
    }
    None
}

/// 数据导入目录：所有数据默认都在程序目录下，不再依赖程序目录以外的位置。
fn data_dir() -> PathBuf {
    if let Some(v) = arg_value("--data") {
        return PathBuf::from(v);
    }
    exe_dir().join("data").join("import")
}

/// 运行日志目录：程序目录 / data / logs。
fn logs_dir() -> PathBuf {
    exe_dir().join("data").join("logs")
}

/// 启动时准备好程序目录下的运行目录（全部在程序目录内）。
fn ensure_runtime_dirs() {
    let base = exe_dir();
    for sub in [
        "data",
        "data/import",
        "data/photos",
        "data/logs",
        "data/sync",
        "data/blobs",
        "outputs",
        "backups",
        "downloads",
        "tmp",
        "updates",
    ] {
        let _ = fs::create_dir_all(base.join(sub));
    }
}

fn crash_log(info: &str) {
    let dir = logs_dir();
    let _ = fs::create_dir_all(&dir);
    let now: SYSTEMTIME = unsafe { GetLocalTime() };
    let date = format!("{:04}-{:02}-{:02}", now.wYear, now.wMonth, now.wDay);
    let time = format!("{:02}:{:02}:{:02}", now.wHour, now.wMinute, now.wSecond);
    let path = dir.join(format!("crash-{date}.log"));
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        use std::io::Write;
        // 崩溃日志同样是日志：走统一脱敏（设备 ID / 配对校验码），并一次写完避免断行。
        let line = format!("[{date} {time}] {}\n", security::redact_log(info));
        let _guard = LOG_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = file.write_all(line.as_bytes());
    }
}

/// 启动失败：发布版原本只走 note_fmt（空实现）而静默退出，这里写崩溃日志并弹一次系统提示。
/// 离屏/托盘模式不弹窗：窗口类注册发生在 OFFSCREEN 赋值之前，只能直接看启动参数。
fn report_startup_failure(stage: &str) {
    let err = windows::core::Error::from_win32();
    let msg = format!("联齐消防工作台启动失败（{stage}）：{err}。详情见 data/logs 里的崩溃日志。");
    crash_log(&msg);
    if std::env::args().any(|arg| arg == "--offscreen" || arg == "--tray") {
        return;
    }
    unsafe {
        let _ = MessageBoxW(HWND(0), &HSTRING::from(msg), w!("启动失败"), MB_OK | MB_ICONERROR);
    }
}

fn spawn_update_watch() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let root = exe_dir();
    let pid = std::process::id().to_string();
    let root_text = root.to_string_lossy().to_string();
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["--update-watch", &pid, &root_text]);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    if let Err(e) = cmd.spawn() {
        note_fmt!("update watcher spawn failed: {e}");
    }
}

/// 看门狗：等新版本进程退出；如果它到退出都没确认更新，就把旧文件回滚回来。
fn watch_update_process(pid: u32, root: &Path) -> Result<(), String> {
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
        .map_err(|e| format!("打开新版本进程失败：{e}"))?;
    unsafe {
        WaitForSingleObject(handle, INFINITE);
        let _ = CloseHandle(handle);
    }
    std::thread::sleep(Duration::from_millis(300));
    if itm_sync::update::pending_version(root).is_some() {
        let _ = itm_sync::update::rollback_pending(root);
    }
    Ok(())
}

fn main() -> windows::core::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--update-watch") {
        if let (Some(pid), Some(root)) = (
            args.get(pos + 1).and_then(|p| p.parse::<u32>().ok()),
            args.get(pos + 2),
        ) {
            let _ = watch_update_process(pid, Path::new(root));
        }
        return Ok(());
    }
    std::panic::set_hook(Box::new(|info| {
        crash_log(&format!("PANIC: {info}"));
        note_fmt!("PANIC: {info}");
    }));
    ensure_runtime_dirs();
    unsafe {
        // 单实例互斥必须早于数据加载/迁移/设备身份初始化，避免第二个进程并发写库。
        let early_offscreen = std::env::args().any(|arg| arg == "--offscreen" || arg == "--tray");
        let _single = if early_offscreen {
            None
        } else {
            let guard = CreateMutexW(None, false, w!("Local\\ItmWorkbench.SingleInstance"));
            if guard.is_ok() && GetLastError() == ERROR_ALREADY_EXISTS {
                let existing = FindWindowW(w!("ItmWorkbenchWindow"), w!("联齐消防工作台"));
                if existing.0 != 0 {
                    show_window_from_tray(existing);
                    let _ = SetForegroundWindow(existing);
                }
                return Ok(());
            }
            guard.ok()
        };
        let startup_notice = match itm_sync::update::pending_info(&exe_dir()) {
            Some((pending_ver, _)) if pending_ver == env!("CARGO_PKG_VERSION") => {
                // 新版本启动：先起看门狗等待本进程退出；在窗口真正显示前不确认更新，
                // 中途崩溃时由看门狗把旧文件还原回去。
                spawn_update_watch();
                None
            }
            _ => match itm_sync::update::startup_check(&exe_dir(), env!("CARGO_PKG_VERSION")) {
                Ok(Some(msg)) => Some((msg.clone(), !msg.contains("回滚"))),
                Ok(None) => None,
                Err(e) => Some((format!("更新启动检查失败：{e}"), false)),
            },
        };
        if let Some((msg, _)) = &startup_notice {
            note_fmt!("update startup: {msg}");
        }
        // 清理上次中断留下的临时文件（照片分块、更新下载残留），避免磁盘只增不减。
        // 放在启动早期、同步服务之前；只清程序目录内已知模式的残留，不碰可用数据。
        {
            let blobs_root = exe_dir().join("data").join("blobs");
            if let Ok(blobs) = itm_sync::blob::BlobStore::new(&blobs_root) {
                let removed = blobs.cleanup_temp();
                if removed > 0 {
                    note_fmt!("清理照片分块残留 {removed} 个");
                }
            }
            match itm_sync::update::cleanup_updates(&exe_dir()) {
                Ok(removed) if removed > 0 => note_fmt!("清理更新残留 {removed} 个"),
                Ok(_) => {}
                Err(e) => note_fmt!("清理更新残留失败：{e}"),
            }
        }
        let tray_only_early = std::env::args().any(|arg| arg == "--tray");
        let (device_id, dataset) = if tray_only_early {
            (String::new(), Dataset::empty(PathBuf::new(), ""))
        } else {
            // 恢复上次选中的项目（ui-state.json 的 project 字段）
            if let Ok(text) = fs::read_to_string(state_path()) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(key) = v.get("project").and_then(|x| x.as_str()) {
                        if !key.is_empty() {
                            data::set_active_project(Some(key.to_string()));
                        }
                    }
                    if let Some(zoom) = v.get("zoom").and_then(|x| x.as_u64()) {
                        ZOOM_PCT.store((zoom as u32).clamp(70, 150), Ordering::Relaxed);
                    }
                }
            }
            let dir = data_dir();
            let sync_root = dir.parent().unwrap_or(&dir).to_path_buf();
            let device_id = DeviceIdentity::load_or_create(&sync_root.join("sync"))
                .map(|id| id.device_id_hex())
                .unwrap_or_else(|e| format!("不可用（{e}）"));
            let dataset = Dataset::load(dir);
            (device_id, dataset)
        };
        note_fmt!(
            "data: error={:?} projects={} buildings={} inspections={} ledger={}",
            dataset.error,
            dataset.stats.projects,
            dataset.stats.buildings,
            dataset.stats.inspections,
            dataset.stats.ledger
        );
        APP.with(|slot| {
            let mut app = slot.borrow_mut();
            app.device_id = device_id;
            app.data = dataset;
            if let Some((msg, ok)) = startup_notice {
                app.status = Some((msg, ok));
            }
            if !app.data.warnings.is_empty() {
                app.status = Some((app.data.warnings.join("；"), false));
            }
            if let Some(page) = arg_value("--page") {
                app.page = page_from_tag(&page);
            } else if let Some((_, _, _, _, page)) = load_state() {
                app.page = page;
            }
        });

        let mode = arg_value("--theme")
            .map(|tag| theme_from_tag(&tag))
            .unwrap_or_else(load_theme_mode);
        APP.with(|slot| slot.borrow_mut().theme_mode = mode);
        set_palette(mode);

        let dpi_ok = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_ok();
        note_fmt!("dpi aware: {dpi_ok}");

        let instance = GetModuleHandleW(None)?;
        let cursor = LoadCursorW(None, IDC_ARROW)?;
        let class_name = w!("ItmWorkbenchWindow");
        let icon = app_icon();
        let wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class_name,
        };
        if RegisterClassW(&wc) == 0 {
            note_fmt!("register class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let edit_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(edit_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmEditDialog"),
        };
        if RegisterClassW(&edit_wc) == 0 {
            note_fmt!("register edit class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let manual_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(manual_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmManualDialog"),
        };
        if RegisterClassW(&manual_wc) == 0 {
            note_fmt!("register manual class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let inspection_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(inspection_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmInspectionDialog"),
        };
        if RegisterClassW(&inspection_wc) == 0 {
            note_fmt!("register inspection class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let inspection_edit_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(inspection_edit_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmInspectionEditDialog"),
        };
        if RegisterClassW(&inspection_edit_wc) == 0 {
            note_fmt!("register inspection edit class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        for (name, proc_) in [
            (w!("ItmRecycleDialog"), recycle_wndproc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT),
            (w!("ItmPhotoPackDialog"), photo_pack_wndproc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT),
            (w!("ItmLogDialog"), log_wndproc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT),
        ] {
            let wc = WNDCLASSW {
                style: Default::default(),
                lpfnWndProc: Some(proc_),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance.into(),
                hIcon: icon,
                hCursor: cursor,
                hbrBackground: HBRUSH::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: name,
            };
            if RegisterClassW(&wc) == 0 {
                note_fmt!("register tools class failed: {:?}", windows::core::Error::from_win32());
                report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
            }
        }
        for (name, proc_) in [
            (w!("ItmNewProjectDialog"), new_project_wndproc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT),
            (w!("ItmProjectInfoDialog"), project_info_wndproc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT),
        ] {
            let wc = WNDCLASSW {
                style: Default::default(),
                lpfnWndProc: Some(proc_),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance.into(),
                hIcon: icon,
                hCursor: cursor,
                hbrBackground: HBRUSH::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: name,
            };
            if RegisterClassW(&wc) == 0 {
                note_fmt!("register project dialog class failed: {:?}", windows::core::Error::from_win32());
                report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
            }
        }
        let library_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(library_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmLibraryDialog"),
        };
        if RegisterClassW(&library_wc) == 0 {
            note_fmt!("register library class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let building_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(building_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmBuildingDialog"),
        };
        if RegisterClassW(&building_wc) == 0 {
            note_fmt!("register building class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let tenant_manage_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(tenant_manage_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmTenantManageDialog"),
        };
        if RegisterClassW(&tenant_manage_wc) == 0 {
            note_fmt!("register tenant manage class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let ignore_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(ignore_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmIgnoreDialog"),
        };
        if RegisterClassW(&ignore_wc) == 0 {
            note_fmt!("register ignore class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let finding_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(finding_dialog_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmFindingDialog"),
        };
        if RegisterClassW(&finding_wc) == 0 {
            note_fmt!("register finding class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let input_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(input_dialog_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmInputDialog"),
        };
        if RegisterClassW(&input_wc) == 0 {
            note_fmt!("register input class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let list_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(list_dialog_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmListDialog"),
        };
        if RegisterClassW(&list_wc) == 0 {
            note_fmt!("register list class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let tenant_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(tenant_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmTenantDialog"),
        };
        if RegisterClassW(&tenant_wc) == 0 {
            note_fmt!("register tenant class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let tenant_edit_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(tenant_edit_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmTenantEditDialog"),
        };
        if RegisterClassW(&tenant_edit_wc) == 0 {
            note_fmt!("register tenant edit class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }

        let sync_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(sync_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmSyncDialog"),
        };
        if RegisterClassW(&sync_wc) == 0 {
            note_fmt!("register sync class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }

        let text_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(text_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmTextDialog"),
        };
        if RegisterClassW(&text_wc) == 0 {
            note_fmt!("register text class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }

        let quarantine_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(quarantine_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmQuarantineDialog"),
        };
        if RegisterClassW(&quarantine_wc) == 0 {
            note_fmt!("register quarantine class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }

        let conflict_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(conflict_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmConflictDialog"),
        };
        if RegisterClassW(&conflict_wc) == 0 {
            note_fmt!("register conflict class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }

        let online_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(online_update_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmOnlineUpdateDialog"),
        };
        if RegisterClassW(&online_wc) == 0 {
            note_fmt!("register online class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }

        let gallery_wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(gallery_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmPhotoGallery"),
        };
        if RegisterClassW(&gallery_wc) == 0 {
            note_fmt!("register gallery class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }

        let progress_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(progress_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmProgressDialog"),
        };
        if RegisterClassW(&progress_wc) == 0 {
            note_fmt!("register progress class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let export_result_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(export_result_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmExportResultDialog"),
        };
        if RegisterClassW(&export_result_wc) == 0 {
            note_fmt!("register export result class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let search_list_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(search_list_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmSearchListDialog"),
        };
        if RegisterClassW(&search_list_wc) == 0 {
            note_fmt!("register search list class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let note_library_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(note_library_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmNoteLibraryDialog"),
        };
        if RegisterClassW(&note_library_wc) == 0 {
            note_fmt!("register note library class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let batch_close_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(batch_close_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmBatchCloseDialog"),
        };
        if RegisterClassW(&batch_close_wc) == 0 {
            note_fmt!("register batch close class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }
        let ledger_view_wc = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(ledger_view_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("ItmLedgerViewDialog"),
        };
        if RegisterClassW(&ledger_view_wc) == 0 {
            note_fmt!("register ledger view class failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }

        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);
        let tray_only = std::env::args().any(|arg| arg == "--tray");
        let offscreen = std::env::args().any(|arg| arg == "--offscreen");
        OFFSCREEN.store(offscreen, Ordering::Relaxed);
        TRAY_ONLY.store(tray_only, Ordering::Relaxed);
        let title = HSTRING::from("联齐消防工作台");
        let hwnd = if tray_only {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class_name,
                &HSTRING::from(""),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                None,
                instance,
                None,
            )
        } else {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class_name,
                &title,
                WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 | WS_CLIPCHILDREN.0 | if offscreen { 0 } else { WS_VISIBLE.0 }),
                if offscreen { -6000 } else { CW_USEDEFAULT },
                if offscreen { -6000 } else { CW_USEDEFAULT },
                1320,
                860,
                None,
                None,
                instance,
                None,
            )
        };
        if hwnd.0 == 0 {
            note_fmt!("create window failed: {:?}", windows::core::Error::from_win32());
            report_startup_failure("窗口注册或创建");
            return Err(windows::core::Error::from_win32());
        }

        if !tray_only {
            apply_frame_style(hwnd);
            SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(icon.0));
            SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(icon.0));
        }

        if tray_only {
            add_tray(hwnd);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            return Ok(());
        }

        if offscreen {
            let dpi = GetDpiForWindow(hwnd) as f32;
            let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
            let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
                hwnd,
                None,
                -6000,
                -6000,
                (1320.0 * scale) as i32,
                (860.0 * scale) as i32,
                windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                    | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
            );
        } else if let Some((sx, sy, sw, sh, _)) = load_state() {
            let dpi = GetDpiForWindow(hwnd) as f32;
            let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
            let wa = work_area_for_point(sx, sy);
            let wa_w = (wa.right - wa.left).max(200);
            let wa_h = (wa.bottom - wa.top).max(200);
            let min_w = (1000.0 * scale) as i32;
            let min_h = (640.0 * scale) as i32;
            let w = sw.min(wa_w).max(min_w.min(wa_w));
            let h = sh.min(wa_h).max(min_h.min(wa_h));
            let (x, y) = clamp_window_position(sx, sy, w, h, wa);
            let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER);
        } else {
            let dpi = GetDpiForWindow(hwnd) as f32;
            let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
            let wa = work_area_for(hwnd);
            let avail_w = (wa.right - wa.left).max(200) as f32;
            let avail_h = (wa.bottom - wa.top).max(200) as f32;
            let want_w = (1320.0 * scale)
                .min(avail_w * 0.94)
                .max((1000.0 * scale).min(avail_w));
            let want_h = (860.0 * scale)
                .min(avail_h * 0.90)
                .max((640.0 * scale).min(avail_h));
            let x = wa.left + ((wa.right - wa.left) - want_w as i32) / 2;
            let y = wa.top + ((wa.bottom - wa.top) - want_h as i32) / 2;
            let _ = SetWindowPos(hwnd, None, x, y, want_w as i32, want_h as i32, SWP_NOZORDER);
        }

        if offscreen {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = UpdateWindow(hwnd);
        match itm_sync::update::confirm_update(&exe_dir(), env!("CARGO_PKG_VERSION")) {
            Ok(Some(msg)) => {
                note_fmt!("update confirm: {msg}");
                APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    if app.status.is_none() {
                        app.status = Some((msg, true));
                    }
                });
            }
            Ok(None) => {}
            Err(e) => note_fmt!("update confirm failed: {e}"),
        }
        if !offscreen {
            add_tray(hwnd);
        }
        let search = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
            0,
            0,
            10,
            10,
            hwnd,
            HMENU(501),
            instance,
            None,
        );
        let _ = SendMessageW(search, 0x00C5, WPARAM(128), LPARAM(0)); // EM_SETLIMITTEXT
        let _ = SetWindowSubclass(search, Some(search_subclass), 1, 0);
        let _ = ShowWindow(search, SW_HIDE);
        SEARCH.with(|slot| *slot.borrow_mut() = Some(search));

        refresh_search_font(hwnd);
        layout_search(hwnd);
        if !tray_only && !offscreen {
            // 离屏测试实例不能监听同步端口/UDP 发现，否则会占用 7837 并被局域网其它电脑连上。
            let server_dir = APP.with(|slot| slot.borrow().data.dir.clone());
            if !server_dir.as_os_str().is_empty() {
                start_sync_server(hwnd, server_dir);
            }
            maybe_start_auto_update(hwnd);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

thread_local! {
    static HOVER_TRACKING: RefCell<bool> = const { RefCell::new(false) };
}

const DASH_TABLE_Y: f32 = 366.0;

fn table_body_top(page: Page) -> f32 {
    if page == Page::Dashboard {
        DASH_TABLE_Y + 88.0
    } else {
        TABLE_BODY_TOP
    }
}

fn focus_targets(app: &App, cw: f32, ch: f32) -> Vec<Hit> {
    let page = app.page;
    let mut targets = Vec::new();
    for i in 0..=NAV.len() {
        targets.push(Hit::Nav(i));
    }
    if show_project_qr(&app.data) && qr_button_rect(ch).is_some() {
        targets.push(Hit::Button(67));
    }
    let primary = primary_metrics(page).map(|p| p.2);
    match page {
        Page::Dashboard => {
            targets.push(Hit::Button(66));
            if let Some(code) = primary {
                targets.push(Hit::Button(code));
            }
        }
        Page::Buildings => {
            targets.push(Hit::Button(68));
            targets.push(Hit::Button(63));
            if let Some(code) = primary {
                targets.push(Hit::Button(code));
            }
        }
        Page::Inspections | Page::Tenants => {
            if ignore_button_rect(cw, page).is_some() {
                targets.push(Hit::Button(62));
            }
            if month_combo_rect(cw, page).is_some() {
                targets.push(Hit::Button(61));
            }
            if search_rect(cw, page).is_some() {
                targets.push(Hit::Search);
            }
            if let Some(code) = primary {
                targets.push(Hit::Button(code));
            }
        }
        Page::Ledger => {
            if month_combo_rect(cw, page).is_some() {
                targets.push(Hit::Button(61));
            }
            if search_rect(cw, page).is_some() {
                targets.push(Hit::Search);
            }
            if !app.data.quarantine_rows.is_empty() {
                targets.push(Hit::Button(60));
            }
            if let Some(code) = primary {
                targets.push(Hit::Button(code));
            }
            targets.push(Hit::Button(65));
            targets.push(Hit::Button(64));
        }
        Page::Library => {
            for i in 0..3u8 {
                targets.push(Hit::Button(80 + i));
            }
            if let Some(code) = primary {
                targets.push(Hit::Button(code));
            }
        }
        Page::Reports => {
            for i in 0..3u8 {
                targets.push(Hit::Button(23 + i));
            }
            for i in 0..8u8 {
                targets.push(Hit::Button(10 + i));
            }
            targets.push(Hit::Button(21));
            targets.push(Hit::Button(20));
            targets.push(Hit::Button(22));
        }
        Page::Settings => {
            targets.push(Hit::Button(50));
            for i in 0..3u8 {
                targets.push(Hit::Button(40 + i));
            }
            for i in 0..3u8 {
                targets.push(Hit::Button(30 + i));
            }
            targets.push(Hit::Button(72));
            targets.push(Hit::Button(70));
            targets.push(Hit::Button(75));
            targets.push(Hit::Button(74));
            targets.push(Hit::Button(73));
        }
    }
    if matches!(
        page,
        Page::Inspections
            | Page::Tenants
            | Page::Ledger
            | Page::Dashboard
            | Page::Buildings
            | Page::Library
    ) {
        let len = visible_row_len(app, page);
        if len > 0 {
            targets.push(Hit::Row(app.focus_row.min(len - 1)));
        }
    }
    targets
}

/// 与 hit_test 的禁用条件保持一致：busy 时这些按钮不可点，空选时批量按钮不可点。
fn hit_disabled(app: &App, hit: Hit) -> bool {
    if matches!(hit, Hit::Button(64 | 65)) && app.ledger_selected.is_empty() {
        return true;
    }
    if app.busy.is_none() {
        return false;
    }
    !matches!(
        hit,
        // 打开数据/输出/备份目录（30..=32）在后台任务/恢复期间必须禁用：
        // 换目录那一步可能被资源管理器占用而失败。
        Hit::Nav(_) | Hit::Search | Hit::Button(50 | 40..=42 | 61 | 62 | 75)
    )
}

const CONTENT_VIEW_TOP: f32 = 96.0;

/// 随页面滚动而移动的按钮（固定页头的工具按钮、主按钮不算）。
fn scrolls_with_page(page: Page, hit: Hit) -> bool {
    match hit {
        Hit::Button(code) => match page {
            Page::Reports => matches!(code, 10..=17 | 20..=22),
            Page::Settings => matches!(code, 30..=32 | 40..=42 | 70 | 72..=75),
            _ => false,
        },
        _ => false,
    }
}

fn hit_visible(app: &App, cw: f32, ch: f32, hit: Hit) -> bool {
    let Some((x, y, w, h)) = hit_rect(app, cw, ch, hit) else {
        return false;
    };
    if x + w <= 0.0 || x >= cw || y + h <= 0.0 || y > ch {
        return false;
    }
    if scrolls_with_page(app.page, hit) {
        y >= CONTENT_VIEW_TOP - 0.5 && y + h <= ch + 0.5
    } else {
        y + h > 0.0 && y < ch
    }
}

/// Tab 顺序只包含当前真的看得见的目标，避免焦点环落在页头下方或视口外。
fn visible_focus_targets(app: &App, cw: f32, ch: f32) -> Vec<Hit> {
    focus_targets(app, cw, ch)
        .into_iter()
        .filter(|hit| hit_visible(app, cw, ch, *hit))
        .collect()
}

/// 滚动页的键盘焦点目标不在视口内时，把页面滚到刚好完整显示它。
fn ensure_hit_visible(app: &mut App, cw: f32, ch: f32, hit: Hit) {
    if !scrolls_with_page(app.page, hit) {
        return;
    }
    let Some((_, y, _, h)) = hit_rect(app, cw, ch, hit) else {
        return;
    };
    let content_y = y + app.scroll as f32;
    let lo = (content_y + h - ch).ceil() as i32;
    let hi = (content_y - CONTENT_VIEW_TOP).floor() as i32;
    let max = page_scroll_max(app.page, ch);
    let cur = app.scroll;
    let want = if lo > hi {
        lo
    } else if cur < lo {
        lo
    } else if cur > hi {
        hi
    } else {
        cur
    };
    app.scroll = want.clamp(0, max);
}

fn focus_index_for(app: &App, cw: f32, ch: f32, hit: Hit) -> Option<usize> {
    visible_focus_targets(app, cw, ch).iter().position(|t| *t == hit)
}

fn hit_rect(app: &App, cw: f32, ch: f32, hit: Hit) -> Option<(f32, f32, f32, f32)> {
    let page = app.page;
    let x0 = SIDEBAR_W + PAD;
    let content_w = (cw - x0 - PAD).max(40.0);
    let scroll = app.scroll as f32;
    let scrollable = matches!(page, Page::Reports | Page::Settings);
    let adj = |r: (f32, f32, f32, f32)| {
        if scrollable {
            (r.0, r.1 - scroll, r.2, r.3)
        } else {
            r
        }
    };
    match hit {
        Hit::Nav(i) => Some(if i < NAV.len() { nav_rect(i) } else { settings_rect() }),
        Hit::Search => search_rect(cw, page),
        Hit::Row(i) => {
            if !matches!(
                page,
                Page::Inspections
                    | Page::Tenants
                    | Page::Ledger
                    | Page::Dashboard
                    | Page::Buildings
                    | Page::Library
            ) {
                return None;
            }
            let body_top = table_body_top(page);
            let y = body_top + i as f32 * ROW_H - scroll;
            if y < body_top || y + ROW_H > ch - 46.0 {
                return None;
            }
            Some((x0 + 20.0, y, (content_w - 40.0).max(40.0), ROW_H))
        }
        Hit::Button(code) => {
            if let Some((pw, _, c)) = primary_metrics(page) {
                if c == code {
                    return primary_button_rect(page, cw).or(Some((cw - PAD - pw, 34.0, pw, 40.0)));
                }
            }
            match code {
                60 if page == Page::Ledger => Some(quarantine_button_rect(cw)),
                61 if matches!(page, Page::Ledger | Page::Inspections | Page::Tenants) => {
                    month_combo_rect(cw, page)
                }
                62 if matches!(page, Page::Inspections | Page::Tenants) => {
                    ignore_button_rect(cw, page)
                }
                63 if page == Page::Buildings => tenant_manage_rect(cw),
                64 if page == Page::Ledger => Some(ledger_batch_rect(cw)),
                65 if page == Page::Ledger => Some(ledger_close_rect(cw)),
                10..=17 if page == Page::Reports => {
                    Some(adj(report_button_rect((code - 10) as usize, x0, content_w)))
                }
                21 if page == Page::Reports => Some(adj(backup_button_rect(0, x0, content_w))),
                20 if page == Page::Reports => Some(adj(backup_button_rect(1, x0, content_w))),
                22 if page == Page::Reports => Some(adj(outputs_button_rect(x0, content_w))),
                50 if page == Page::Settings => Some(sync_button_rect(x0, content_w)),
                40..=42 if page == Page::Settings => {
                    Some(adj(theme_button_rect((code - 40) as usize, x0, content_w)))
                }
                30..=32 if page == Page::Settings => {
                    Some(adj(settings_button_rect((code - 30) as usize, x0, content_w)))
                }
                70 if page == Page::Settings => Some(adj(update_button_rect(x0, content_w))),
                72 if page == Page::Settings => Some(adj(online_update_button_rect(x0, content_w))),
                73..=75 if page == Page::Settings => {
                    Some(adj(extra_button_rect((code - 73) as usize, x0, content_w)))
                }
                23..=25 if page == Page::Reports => {
                    Some(tools_button_rect((code - 23) as usize, x0, content_w))
                }
                80..=82 if page == Page::Library => {
                    Some(library_tool_rect((code - 80) as usize, cw))
                }
                66 if page == Page::Dashboard => project_chip_rect(cw),
                67 => {
                    if show_project_qr(&app.data) {
                        qr_button_rect(ch)
                    } else {
                        None
                    }
                }
                68 if page == Page::Buildings => project_info_rect(cw),
                _ => None,
            }
        }
        _ => None,
    }
}

fn focus_meta(app: &App, hit: Hit) -> (String, i32, String, String) {
    let page = app.page;
    match hit {
        Hit::Nav(i) => {
            if i < NAV.len() {
                (
                    NAV[i].0.to_string(),
                    a11y::ROLE_LINK,
                    "切换页面".to_string(),
                    format!("页面导航，快捷键 Ctrl+{}", i + 1),
                )
            } else {
                (
                    "设置".to_string(),
                    a11y::ROLE_LINK,
                    "切换页面".to_string(),
                    "设置页面（也可点击左侧栏「设置」）".to_string(),
                )
            }
        }
        Hit::Search => (
            format!("搜索（{}）", search_hint(page)),
            a11y::ROLE_TEXT,
            "输入筛选".to_string(),
            "输入关键词筛选当前列表，回车打开第一行，Esc 清空".to_string(),
        ),
        Hit::Button(code) => {
            let (name, action) = match code {
                1 => ("刷新数据", "刷新"),
                2 => ("新增台账", "新增"),
                3 => ("新增巡检", "新增"),
                4 => ("新增走访", "新增"),
                10 => ("导出隐患台账 Excel", "导出"),
                11 => ("导出巡检记录 Word", "导出"),
                12 => ("导出承租单位走访报告 Word", "导出"),
                13 => ("导出承租隐患台账 Word", "导出"),
                14 => ("导出承租隐患台账 Excel", "导出"),
                15 => ("导出隐患台账 CSV", "导出"),
                16 => ("导出巡检记录 CSV", "导出"),
                17 => ("导出 Word 台账", "导出"),
                20 => ("立即备份", "备份"),
                21 => ("从备份恢复", "恢复"),
                22 => ("打开输出目录", "打开"),
                23 => ("回收站", "打开"),
                24 => ("照片包", "打开"),
                25 => ("运行日志", "打开"),
                30 => ("打开数据目录", "打开"),
                31 => ("打开输出目录", "打开"),
                32 => ("打开备份目录", "打开"),
                40 => ("跟随系统主题", "切换"),
                41 => ("浅色主题", "切换"),
                42 => ("深色主题", "切换"),
                5 => ("新增楼栋", "新增"),
                6 => ("新增短语", "新增"),
                50 => ("同步到另一台电脑", "打开"),
                60 => ("隔离待确认台账", "打开"),
                61 => ("月份筛选", "筛选"),
                62 => ("忽略设置", "打开"),
                63 => ("管理承租单位", "打开"),
                64 => ("批量删除", "删除"),
                65 => ("批量销号", "批量操作"),
                66 => ("切换项目", "打开"),
                67 => ("消防安全场所码", "打开"),
                70 => ("安装更新包", "安装"),
                72 => ("在线检查更新", "打开"),
                73 => ("检查测试残留", "检查"),
                74 => ("备份另存为", "备份"),
                75 => ("冲突收件箱", "打开"),
                80 => ("恢复内置短语库", "恢复"),
                81 => ("备注常用语", "打开"),
                82 => ("匹配规则", "查看"),
                _ => ("按钮", "执行"),
            };
            (
                name.to_string(),
                a11y::ROLE_BUTTON,
                action.to_string(),
                if code == 1 { "快捷键 F5".to_string() } else { String::new() },
            )
        }
        Hit::Row(i) => {
            let name = app
                .rows_cache
                .as_ref()
                .and_then(|cache| cache.rows.get(i))
                .map(|row| {
                    row.iter()
                        .map(|c| c.text.as_str())
                        .filter(|t| !t.is_empty() && *t != "—")
                        .collect::<Vec<_>>()
                        .join("  ")
                })
                .unwrap_or_else(|| format!("第 {} 行", i + 1));
            let hint = match page {
                Page::Dashboard => "回车查看该月巡检",
                Page::Ledger => "回车查看详情",
                _ => "回车打开编辑",
            };
            (
                name,
                a11y::ROLE_LISTITEM,
                "打开".to_string(),
                format!("第 {} 行，{hint}", i + 1),
            )
        }
        _ => ("界面元素".to_string(), a11y::ROLE_PANE, "".to_string(), String::new()),
    }
}

fn ensure_row_visible(app: &mut App, row: usize, ch: f32) {
    let body_top = table_body_top(app.page);
    let view_h = (ch - 46.0 - body_top).max(ROW_H);
    let row_top = row as f32 * ROW_H;
    let row_bottom = row_top + ROW_H;
    if row_top < app.scroll as f32 {
        app.scroll = row_top as i32;
    } else if row_bottom > app.scroll as f32 + view_h {
        app.scroll = (row_bottom - view_h).ceil() as i32;
    }
    app.scroll = app.scroll.max(0);
}

fn refresh_a11y_snapshot(hwnd: HWND) {
    let (cw, ch) = client_size(hwnd);
    APP.with(|slot| {
        let app = slot.borrow();
        sync_a11y_snapshot(hwnd, &app, cw, ch);
    });
}

fn sync_a11y_snapshot(hwnd: HWND, app: &App, cw: f32, ch: f32) {
    let (title, subtitle) = page_titles(app.page, &app.data);
    let targets = visible_focus_targets(app, cw, ch);
    let scale = unsafe {
        let dpi = GetDpiForWindow(hwnd) as f32;
        (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor()
    };
    let mut items = Vec::new();
    let mut focus_child = None;
    for hit in &targets {
        let Some(rect) = hit_rect(app, cw, ch, *hit) else {
            continue;
        };
        let (name, role, action, desc) = focus_meta(app, *hit);
        let focused = app.focus == Some(*hit);
        if focused {
            focus_child = Some(items.len());
        }
        let mut state = a11y::STATE_FOCUSABLE;
        if role == a11y::ROLE_BUTTON || role == a11y::ROLE_LINK {
            state |= a11y::STATE_SELECTABLE;
        }
        if focused {
            state |= a11y::STATE_FOCUSED | a11y::STATE_SELECTED;
        }
        if hit_disabled(app, *hit) {
            state |= a11y::STATE_UNAVAILABLE;
        }
        if role == a11y::ROLE_TEXT && !matches!(hit, Hit::Search) {
            state |= a11y::STATE_READONLY;
        }
        items.push(a11y::A11yItem {
            name,
            desc,
            role,
            state,
            default_action: action,
            rect_logical: rect,
            rect_screen: a11y::logical_to_screen(hwnd, rect, scale),
        });
    }
    let status = app
        .status
        .as_ref()
        .map(|(msg, _)| format!("；提示：{msg}"))
        .unwrap_or_default();
    a11y::update_snapshot(a11y::A11ySnapshot {
        hwnd: hwnd.0,
        window_name: format!("联齐消防工作台 · {}", title),
        window_desc: format!("{}。{}{}", title, subtitle, status),
        window_rect: a11y::window_screen_rect(hwnd),
        items,
        focus_child,
    });
}

fn move_focus(hwnd: HWND, delta: i32, _from_search: bool) {
    let (cw, ch) = client_size(hwnd);
    let result = APP.with(|slot| {
        let mut app = slot.borrow_mut();
        let all = focus_targets(&app, cw, ch);
        if all.is_empty() {
            app.focus = None;
            return None;
        }
        let current = app.focus.and_then(|f| all.iter().position(|t| *t == f));
        let next = match current {
            Some(i) => (i as i32 + delta).rem_euclid(all.len() as i32) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    all.len() - 1
                }
            }
        };
        let target = all[next];
        app.focus = Some(target);
        if let Hit::Row(i) = target {
            app.focus_row = i;
            ensure_row_visible(&mut app, i, ch);
        } else {
            ensure_hit_visible(&mut app, cw, ch, target);
        }
        let index = focus_index_for(&app, cw, ch, target);
        Some((target, index))
    });
    if let Some((target, index)) = result {
        unsafe {
            if target == Hit::Search {
                APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    app.search_focused = true;
                });
                SEARCH.with(|slot| {
                    if let Some(search) = *slot.borrow() {
                        let _ = SetFocus(search);
                        let _ = SendMessageW(search, EM_SETSEL, WPARAM(0), LPARAM(-1));
                    }
                });
            } else {
                APP.with(|slot| slot.borrow_mut().search_focused = false);
                let _ = SetFocus(hwnd);
            }
            let _ = InvalidateRect(hwnd, None, false);
        }
        refresh_a11y_snapshot(hwnd);
        if let Some(index) = index {
            a11y::notify_focus(Some(index));
        }
    }
}

fn activate_focus(hwnd: HWND) -> bool {
    let (cw, ch) = client_size(hwnd);
    let target = APP.with(|slot| slot.borrow().focus);
    let Some(hit) = target else {
        return false;
    };
    // 后台任务进行中/按钮禁用时键盘激活同样要尊重禁用状态，不能绕过 busy 打开对话框/触发写操作。
    if APP.with(|slot| hit_disabled(&slot.borrow(), hit)) {
        return true;
    }
    if hit == Hit::Search {
        APP.with(|slot| {
            let mut app = slot.borrow_mut();
            app.search_focused = true;
            app.focus = Some(Hit::Search);
        });
        SEARCH.with(|slot| {
            if let Some(search) = *slot.borrow() {
                unsafe {
                    let _ = SetFocus(search);
                    let _ = SendMessageW(search, EM_SETSEL, WPARAM(0), LPARAM(-1));
                }
            }
        });
        refresh_a11y_snapshot(hwnd);
        let idx = APP.with(|slot| focus_index_for(&slot.borrow(), cw, ch, Hit::Search));
        a11y::notify_focus(idx);
        return true;
    }
    let rect = APP.with(|slot| {
        let app = slot.borrow();
        if !visible_focus_targets(&app, cw, ch).contains(&hit) {
            return None;
        }
        hit_rect(&app, cw, ch, hit)
    });
    let Some((x, y, w, h)) = rect else {
        return false;
    };
    unsafe {
        on_click(hwnd, x + w / 2.0, y + h / 2.0);
    }
    let _ = std::hint::black_box(&cw);
    true
}

unsafe fn draw_focus_overlay(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    app: &App,
    cw: f32,
    ch: f32,
) {
    let Some(hit) = app.focus else {
        return;
    };
    if !hit_visible(app, cw, ch, hit) {
        return;
    }
    let Some((x, y, w, h)) = hit_rect(app, cw, ch, hit) else {
        return;
    };
    let pad = if matches!(hit, Hit::Row(_)) { 2.0 } else { 3.0 };
    let radius = if matches!(hit, Hit::Row(_)) { RADIUS_SM } else { RADIUS_MD };
    stroke_round(
        target,
        brush,
        x - pad,
        y - pad,
        w + pad * 2.0,
        h + pad * 2.0,
        radius,
        palette().accent,
        2.0,
    );
}

fn toast_rect(
    ch: f32,
    x0: f32,
    content_w: f32,
    msg: &str,
    lifted: bool,
) -> (f32, f32, f32, f32) {
    let max_w = content_w.min(560.0).max(160.0);
    let tw = (text_width_estimate(msg, 11.5) + 58.0).clamp(140.0, max_w);
    let tx = x0 + content_w - tw;
    let ty = ch - 62.0 - if lifted { 46.0 } else { 0.0 };
    (tx, ty, tw, 36.0)
}

struct EmptyState {
    title: String,
    desc: String,
}

fn empty_state(data: &Dataset, query: &str, total: usize, what: &str, cta: &str) -> EmptyState {
    if let Some(err) = &data.error {
        return EmptyState {
            title: "无法读取数据".to_string(),
            desc: err.clone(),
        };
    }
    if !query.trim().is_empty() && total > 0 {
        let q = query.trim();
        return EmptyState {
            title: format!("没有匹配「{q}」的记录"),
            desc: "换个关键词，或清空搜索框查看全部".to_string(),
        };
    }
    EmptyState {
        title: format!("还没有{what}"),
        desc: cta.to_string(),
    }
}

/// 当前光标位置命中的可交互目标（用于 hover、手型光标、按下/抬起语义）。
fn month_rect_hit(app: &App, cw: f32, x: f32, y: f32) -> bool {
    if !matches!(app.page, Page::Ledger | Page::Inspections | Page::Tenants) {
        return false;
    }
    month_combo_rect(cw, app.page).is_some_and(|r| in_rect(x, y, r))
}

fn hit_test(hwnd: HWND, x: f32, y: f32) -> Hit {
    let (cw, ch) = client_size(hwnd);
    APP.with(|slot| {
        let app = slot.borrow();
        let page = app.page;
        let x0 = SIDEBAR_W + PAD;
        let content_w = cw - x0 - PAD;
        if x < SIDEBAR_W {
            if app.busy.is_none() && show_project_qr(&app.data) {
                if let Some(rect) = qr_button_rect(ch) {
                    if in_rect(x, y, rect) {
                        return Hit::Button(67);
                    }
                }
            }
            for index in 0..NAV.len() {
                if in_rect(x, y, nav_rect(index)) {
                    return Hit::Nav(index);
                }
            }
            if in_rect(x, y, settings_rect()) {
                return Hit::Nav(NAV.len());
            }
            return Hit::None;
        }
        if app.busy.is_none() {
            if let Some((msg, _)) = &app.status {
                if in_rect(x, y, toast_rect(ch, x0, content_w, msg, false)) {
                    return Hit::Toast;
                }
            }
        }
        if search_rect(cw, page).is_some_and(|r| in_rect(x, y, r)) {
            return Hit::Search;
        }
        if month_rect_hit(&app, cw, x, y) {
            return Hit::Button(61);
        }
        if matches!(page, Page::Inspections | Page::Tenants) {
            if let Some(rect) = ignore_button_rect(cw, page) {
                if in_rect(x, y, rect) {
                    return Hit::Button(62);
                }
            }
        }
        let sy = if matches!(page, Page::Reports | Page::Settings) {
            y + app.scroll as f32
        } else {
            y
        };
        if app.busy.is_none() {
            if let Some((pw, _, code)) = primary_metrics(page) {
                if primary_button_rect(page, cw).is_some_and(|r| in_rect(x, y, r)) {
                    return Hit::Button(code);
                }
            }
            if page == Page::Reports {
                let x0r = SIDEBAR_W + PAD;
                let content_wr = cw - x0r - PAD;
                for i in 0..3usize {
                    if in_rect(x, y, tools_button_rect(i, x0r, content_wr)) {
                        return Hit::Button(23 + i as u8);
                    }
                }
            }
            if page == Page::Dashboard {
                if let Some(rect) = project_chip_rect(cw) {
                    if in_rect(x, y, rect) {
                        return Hit::Button(66);
                    }
                }
            }
            if page == Page::Library {
                for i in 0..3usize {
                    if in_rect(x, y, library_tool_rect(i, cw)) {
                        return Hit::Button(80 + i as u8);
                    }
                }
            }
            if page == Page::Buildings {
                if let Some(rect) = project_info_rect(cw) {
                    if in_rect(x, y, rect) {
                        return Hit::Button(68);
                    }
                }
                if let Some(rect) = tenant_manage_rect(cw) {
                    if in_rect(x, y, rect) {
                        return Hit::Button(63);
                    }
                }
            }
            if page == Page::Ledger {
                if in_rect(x, y, ledger_close_rect(cw)) {
                    return Hit::Button(65);
                }
                if in_rect(x, y, ledger_batch_rect(cw)) {
                    return Hit::Button(64);
                }
            }
            if page == Page::Ledger
                && !app.data.quarantine_rows.is_empty()
                && in_rect(x, y, quarantine_button_rect(cw))
            {
                return Hit::Button(60);
            }
        }
        if scrollbar_click_scroll(page, x, y, cw, ch, app.scroll_max).is_some() {
            return Hit::Scrollbar;
        }
        if app.busy.is_none()
            && matches!(
                page,
                Page::Inspections
                    | Page::Tenants
                    | Page::Ledger
                    | Page::Dashboard
                    | Page::Buildings
                    | Page::Library
            )
        {
            let body_top = table_body_top(page);
            if y >= body_top && y < ch - 46.0 && table_row_hit_x(x, cw) {
                let len = match page {
                    Page::Buildings => app.data.buildings.len(),
                    Page::Library => app.data.problem_library.len(),
                    _ => visible_row_len(&app, page),
                };
                let index = ((y - body_top + app.scroll as f32) / ROW_H) as usize;
                if index < len {
                    return Hit::Row(index);
                }
            }
        }
        if page == Page::Reports {
            if app.busy.is_none() && y >= 96.0 {
                for index in 0..8 {
                    if in_rect(x, sy, report_button_rect(index, x0, content_w)) {
                        return Hit::Button(10 + index as u8);
                    }
                }
                if in_rect(x, sy, backup_button_rect(0, x0, content_w)) {
                    return Hit::Button(21);
                }
                if in_rect(x, sy, backup_button_rect(1, x0, content_w)) {
                    return Hit::Button(20);
                }
                if in_rect(x, sy, outputs_button_rect(x0, content_w)) {
                    return Hit::Button(22);
                }
            }
        } else if page == Page::Settings {
            if in_rect(x, y, sync_button_rect(x0, content_w)) {
                return Hit::Button(50);
            }
            if y >= 96.0 {
                for index in 0..3 {
                    if in_rect(x, sy, theme_button_rect(index, x0, content_w)) {
                        return Hit::Button(40 + index as u8);
                    }
                    if in_rect(x, sy, settings_button_rect(index, x0, content_w)) {
                        return Hit::Button(30 + index as u8);
                    }
                }
            }
            if y >= 96.0 {
                if app.busy.is_none() && in_rect(x, sy, update_button_rect(x0, content_w)) {
                    return Hit::Button(70);
                }
                if app.busy.is_none() && in_rect(x, sy, online_update_button_rect(x0, content_w)) {
                    return Hit::Button(72);
                }
                if app.busy.is_none() && in_rect(x, sy, extra_button_rect(0, x0, content_w)) {
                    return Hit::Button(73);
                }
                if app.busy.is_none() && in_rect(x, sy, extra_button_rect(1, x0, content_w)) {
                    return Hit::Button(74);
                }
                if in_rect(x, sy, extra_button_rect(2, x0, content_w)) {
                    return Hit::Button(75);
                }
            }
        }
        Hit::None
    })
}

fn table_row_rect_px(hwnd: HWND, page: Page, row: usize, scroll: i32) -> Option<RECT> {
    if !matches!(
        page,
        Page::Inspections | Page::Tenants | Page::Ledger | Page::Dashboard
    ) {
        return None;
    }
    let (cw, ch) = client_size(hwnd);
    let x0 = SIDEBAR_W + PAD;
    let content_w = cw - x0 - PAD;
    let row_x = x0 + 20.0;
    let row_w = (content_w - 40.0).max(40.0);
    let body_top = table_body_top(page);
    let ry = body_top + row as f32 * ROW_H - scroll as f32;
    let top = ry.max(body_top);
    let bottom = (ry + ROW_H).min(ch - 46.0);
    if bottom <= top {
        return None;
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) } as f32;
    let s = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    Some(RECT {
        left: (row_x * s).floor() as i32,
        top: (top * s).floor() as i32,
        right: ((row_x + row_w) * s).ceil() as i32,
        bottom: (bottom * s).ceil() as i32,
    })
}

fn update_hover(hwnd: HWND, x: f32, y: f32) {
    let hit = hit_test(hwnd, x, y);
    let (changed, old_row, new_row, full, page, scroll) = APP.with(|slot| {
        let mut app = slot.borrow_mut();
        let nav = if let Hit::Nav(i) = hit { Some(i) } else { None };
        let row = if let Hit::Row(i) = hit { Some(i) } else { None };
        let btn = if let Hit::Button(c) = hit { Some(c) } else { None };
        let search_hover = hit == Hit::Search;
        let scrollbar_hover = hit == Hit::Scrollbar;
        let pressed_btn = if app.press_hit.is_some() {
            match app.press_hit {
                Some(pressed) if pressed == hit => match hit {
                    Hit::Button(code) => Some(code),
                    _ => None,
                },
                _ => None,
            }
        } else {
            app.pressed_btn
        };
        let old_row = app.hover_row;
        let full = app.hover_nav != nav
            || app.hover_btn != btn
            || app.search_hover != search_hover
            || app.scrollbar_hover != scrollbar_hover
            || app.pressed_btn != pressed_btn;
        let changed = full || old_row != row;
        app.hover_nav = nav;
        app.hover_row = row;
        app.hover_btn = btn;
        app.search_hover = search_hover;
        app.scrollbar_hover = scrollbar_hover;
        app.pressed_btn = pressed_btn;
        (changed, old_row, row, full, app.page, app.scroll)
    });
    if changed {
        unsafe {
            if full {
                let _ = InvalidateRect(hwnd, None, false);
            } else {
                // 只改了一行悬停：仅失效旧/新行区域，绘制 DC 裁剪可避免整窗 Clear 与重绘。
                let mut dirty: Option<RECT> = None;
                for row in [old_row, new_row].into_iter().flatten() {
                    if let Some(r) = table_row_rect_px(hwnd, page, row, scroll) {
                        dirty = Some(match dirty {
                            None => r,
                            Some(d) => RECT {
                                left: d.left.min(r.left),
                                top: d.top.min(r.top),
                                right: d.right.max(r.right),
                                bottom: d.bottom.max(r.bottom),
                            },
                        });
                    }
                }
                if let Some(rect) = dirty {
                    let _ = InvalidateRect(hwnd, Some(&rect), false);
                } else {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
        }
    }
}

fn clear_hover(hwnd: HWND) {
    let changed = APP.with(|slot| {
        let mut app = slot.borrow_mut();
        let changed = app.hover_nav.is_some()
            || app.hover_row.is_some()
            || app.hover_btn.is_some()
            || app.search_hover
            || app.scrollbar_hover;
        app.hover_nav = None;
        app.hover_row = None;
        app.hover_btn = None;
        app.search_hover = false;
        app.scrollbar_hover = false;
        changed
    });
    if changed {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

fn ensure_hover_tracking(hwnd: HWND) {
    HOVER_TRACKING.with(|tracking| {
        if !*tracking.borrow() {
            let mut event = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            unsafe {
                let _ = TrackMouseEvent(&mut event);
            }
            *tracking.borrow_mut() = true;
        }
    });
}

fn visible_row_len(app: &App, page: Page) -> usize {
    let rev = data::rev();
    if let Some(cache) = &app.rows_cache {
        if cache.page == page && cache.filter == app.filter && cache.rev == rev {
            return cache.rows.len();
        }
    }
    match page {
        Page::Dashboard => monthly_stats(&app.data).len(),
        Page::Inspections => filter_inspections(&app.data, &app.filter, &app.month_filter).len(),
        Page::Tenants => tenant_list_filtered(&app.data, &app.filter, &app.month_filter).len(),
        Page::Ledger => filter_ledger(&app.data, &app.filter, &app.month_filter).len(),
        Page::Buildings => app.data.buildings.len(),
        Page::Library => app.data.problem_library.len(),
        _ => 0,
    }
}

fn switch_page(hwnd: HWND, page: Page) {
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        if app.page != page {
            app.page = page;
            app.scroll = 0;
            app.status = None;
            app.hover_nav = None;
            app.hover_row = None;
            app.hover_btn = None;
            app.search_hover = false;
            app.scrollbar_hover = false;
            app.rows_cache = None;
            app.diag = None;
            app.filter.clear();
            app.month_filter.clear();
            app.search_focused = false;
            app.ledger_selected.clear();
            app.focus = None;
            app.focus_row = 0;
        }
    });
    clear_search_box(hwnd);
    layout_search(hwnd);
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
    a11y::notify_name_change();
}

fn search_move_hover(hwnd: HWND, delta: i32) {
    let (page, len) = APP.with(|slot| {
        let app = slot.borrow();
        (app.page, visible_row_len(&app, app.page))
    });
    if !matches!(page, Page::Inspections | Page::Tenants | Page::Ledger) || len == 0 {
        return;
    }
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        let cur = app
            .hover_row
            .map(|i| i as i32)
            .unwrap_or(if delta > 0 { -1 } else { len as i32 });
        let next = (cur + delta).clamp(0, len as i32 - 1) as usize;
        app.hover_row = Some(next);
        let body_top = table_body_top(page);
        let (_, ch) = client_size(hwnd);
        let view_h = (ch - 46.0 - body_top).max(ROW_H);
        let row_top = next as f32 * ROW_H;
        let row_bottom = row_top + ROW_H;
        if row_top < app.scroll as f32 {
            app.scroll = row_top as i32;
        } else if row_bottom > app.scroll as f32 + view_h {
            app.scroll = (row_bottom - view_h).ceil() as i32;
        }
        app.scroll = app.scroll.max(0);
    });
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn search_activate_row(hwnd: HWND) {
    let (page, index, len) = APP.with(|slot| {
        let app = slot.borrow();
        let page = app.page;
        let len = visible_row_len(&app, page);
        (page, app.hover_row.unwrap_or(0), len)
    });
    if !matches!(page, Page::Inspections | Page::Tenants | Page::Ledger) || len == 0 || index >= len {
        return;
    }
    let busy = APP.with(|slot| slot.borrow().busy.is_some());
    if busy {
        return;
    }
    let body_top = table_body_top(page);
    let (cw, _) = client_size(hwnd);
    let scroll = APP.with(|slot| slot.borrow().scroll) as f32;
    let y = body_top + index as f32 * ROW_H + ROW_H / 2.0 - scroll;
    let x = SIDEBAR_W + PAD + 120.0;
    if y >= body_top && y < client_size(hwnd).1 - 46.0 && table_row_hit_x(x, cw) {
        on_click(hwnd, x, y);
    }
}

fn search_hover_at_cursor(hwnd: HWND) -> bool {
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let under = WindowFromPoint(pt);
        let is_edit = SEARCH.with(|slot| match *slot.borrow() {
            Some(search) => under == search,
            None => false,
        });
        if is_edit {
            return true;
        }
        let _ = ScreenToClient(hwnd, &mut pt);
        let scale = dpi_scale(hwnd);
        let page = APP.with(|slot| slot.borrow().page);
        let (cw, _) = client_size(hwnd);
        search_rect(cw, page)
            .is_some_and(|r| in_rect(pt.x as f32 * scale, pt.y as f32 * scale, r))
    }
}

fn valid_sync_addr(addr: &str) -> bool {
    let Some((host, port)) = addr.rsplit_once(':') else {
        return false;
    };
    if host.is_empty() || host.chars().any(|c| c.is_whitespace()) || addr.len() > 255 {
        return false;
    }
    let host_ok = if let Some(v6) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        !v6.is_empty() && v6.chars().all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
    } else {
        host.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    };
    let port_ok = port.parse::<u16>().map(|p| p > 0).unwrap_or(false);
    host_ok && port_ok
}

unsafe extern "system" fn search_subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            let parent = GetParent(hwnd);
            if parent.0 != 0 {
                let _ = PostMessageW(parent, WM_SEARCH_HOVER, WPARAM(1), LPARAM(0));
            }
            let mut ev = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut ev);
        }
        WM_MOUSELEAVE => {
            let parent = GetParent(hwnd);
            if parent.0 != 0 {
                let _ = PostMessageW(parent, WM_SEARCH_HOVER, WPARAM(0), LPARAM(0));
            }
        }
        WM_KEYDOWN => {
            let key = wparam.0 as u16;
            let parent = GetParent(hwnd);
            if parent.0 != 0 {
                match key {
                    0x09 => {
                        let shift = (GetKeyState(0x10) as u16 & 0x8000) != 0;
                        APP.with(|slot| {
                            let mut app = slot.borrow_mut();
                            if app.focus != Some(Hit::Search) {
                                app.focus = Some(Hit::Search);
                            }
                        });
                        move_focus(parent, if shift { -1 } else { 1 }, true);
                        return LRESULT(0);
                    }
                    0x1B => {
                        let _ = SetWindowTextW(hwnd, w!(""));
                        APP.with(|slot| {
                            let mut app = slot.borrow_mut();
                            app.filter.clear();
                            app.scroll = 0;
                            app.hover_row = None;
                            app.search_focused = false;
                            app.focus = None;
                        });
                        let _ = SetFocus(parent);
                        let _ = InvalidateRect(parent, None, false);
                        refresh_a11y_snapshot(parent);
                        return LRESULT(0);
                    }
                    0x0D => {
                        search_activate_row(parent);
                        return LRESULT(0);
                    }
                    0x26 => {
                        search_move_hover(parent, -1);
                        return LRESULT(0);
                    }
                    0x28 => {
                        search_move_hover(parent, 1);
                        return LRESULT(0);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if hdc.0 != 0 {
                paint(hwnd, hdc);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            let mode = APP.with(|slot| {
                let mut app = slot.borrow_mut();
                app.diag = None;
                app.theme_mode
            });
            // 高对比度与系统主题都可能变化，统一重算调色板并广播。
            set_palette(mode);
            broadcast_theme();
            SEARCH.with(|slot| {
                if let Some(search) = *slot.borrow() {
                    let _ = InvalidateRect(search, None, true);
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == 1 {
                let (expired, remaining_ms) = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    match app.status_deadline {
                        Some(deadline) if Instant::now() >= deadline => {
                            app.status = None;
                            app.status_seen = None;
                            app.status_deadline = None;
                            (true, 0u64)
                        }
                        Some(deadline) => {
                            let left = deadline.saturating_duration_since(Instant::now());
                            (false, left.as_millis().max(1) as u64)
                        }
                        None => (true, 0),
                    }
                });
                if expired {
                    let _ = KillTimer(hwnd, 1);
                    let _ = InvalidateRect(hwnd, None, false);
                } else {
                    let _ = SetTimer(hwnd, 1, remaining_ms.min(u32::MAX as u64) as u32, None);
                }
            } else if wparam.0 == 2 {
                let _ = KillTimer(hwnd, 2);
                trim_working_set();
            }
            LRESULT(0)
        }
        WM_SEARCH_HOVER => {
            let hover = wparam.0 != 0 && search_hover_at_cursor(hwnd);
            let changed = APP.with(|slot| {
                let mut app = slot.borrow_mut();
                if app.search_hover != hover {
                    app.search_hover = hover;
                    true
                } else {
                    false
                }
            });
            if changed {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let info = lparam.0 as *mut MINMAXINFO;
            if !info.is_null() {
                let dpi = GetDpiForWindow(hwnd) as f32;
                let s = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
                (*info).ptMinTrackSize.x = (1000.0 * s) as i32;
                (*info).ptMinTrackSize.y = (640.0 * s) as i32;
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let suggested = lparam.0 as *const RECT;
            if !suggested.is_null() {
                let r = *suggested;
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let dpi = GetDpiForWindow(hwnd) as f32;
            if dpi > 0.0 {
                UI.with(|slot| {
                    if let Some(ui) = slot.borrow().as_ref() {
                        if let Some(target) = &ui.target {
                            let _ = target.SetDpi(dpi, dpi);
                        }
                    }
                });
            }
            refresh_search_font(hwnd);
            layout_search(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_SIZE => {
            layout_search(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_GETOBJECT => {
            if lparam.0 as i32 == OBJID_CLIENT.0 {
                let acc = a11y::create_provider(hwnd);
                let lres = LresultFromObject(&IAccessible::IID, WPARAM(wparam.0), &acc);
                return lres;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        a11y::WM_A11Y_ACTIVATE => {
            let idx = wparam.0;
            let snap = a11y::current_snapshot();
            if idx >= 1 {
                if let Some(item) = snap.items.get(idx - 1) {
                    if item.state & a11y::STATE_UNAVAILABLE != 0 {
                        return LRESULT(0);
                    }
                    let (x, y, w, h) = item.rect_logical;
                    let hit = hit_test(hwnd, x + w / 2.0, y + h / 2.0);
                    let blocked = APP.with(|slot| {
                        let app = slot.borrow();
                        hit == Hit::None || hit_disabled(&app, hit)
                    });
                    if !blocked {
                        on_click(hwnd, x + w / 2.0, y + h / 2.0);
                    }
                }
            }
            LRESULT(0)
        }
        a11y::WM_A11Y_FOCUS => {
            let idx = wparam.0;
            let snap = a11y::current_snapshot();
            if idx >= 1 {
                if let Some(item) = snap.items.get(idx - 1) {
                    let (x, y, w, h) = item.rect_logical;
                    let hit = hit_test(hwnd, x + w / 2.0, y + h / 2.0);
                    if matches!(hit, Hit::Nav(_) | Hit::Button(_) | Hit::Search | Hit::Row(_)) {
                        APP.with(|slot| {
                            let mut app = slot.borrow_mut();
                            app.focus = Some(hit);
                            if let Hit::Row(i) = hit {
                                app.focus_row = i;
                            }
                        });
                        let _ = InvalidateRect(hwnd, None, false);
                        refresh_a11y_snapshot(hwnd);
                        a11y::notify_focus(Some(idx as usize - 1));
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let dpi = GetDpiForWindow(hwnd) as f32;
            let scale = dpi_scale(hwnd);
            let raw_x = (lparam.0 as u32 & 0xffff) as i16 as f32;
            let raw_y = ((lparam.0 as u32 >> 16) & 0xffff) as i16 as f32;
            let x = raw_x * scale;
            let y = raw_y * scale;
            let (cw_all, ch_all) = client_size(hwnd);
            let scroll_click = APP.with(|slot| {
                let app = slot.borrow();
                scrollbar_click_scroll(app.page, x, y, cw_all, ch_all, app.scroll_max)
            });
            let page = APP.with(|slot| slot.borrow().page);
            let on_search = search_rect(client_size(hwnd).0, page).is_some_and(|r| in_rect(x, y, r));
            if !on_search {
                let search_focused = SEARCH.with(|slot| match *slot.borrow() {
                    Some(search) => GetFocus() == search,
                    None => false,
                });
                if search_focused {
                    let _ = SetFocus(hwnd);
                    APP.with(|slot| slot.borrow_mut().search_focused = false);
                }
            }
            let _ = SetCapture(hwnd);
            if let Some(scroll) = scroll_click {
                APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    app.scroll = scroll;
                    app.scroll_dragging = true;
                    app.press_hit = None;
                    app.pressed_btn = None;
                    app.hover_nav = None;
                    app.hover_row = None;
                    app.hover_btn = None;
                    app.scrollbar_hover = true;
                });
                let _ = InvalidateRect(hwnd, None, false);
            } else {
                let hit = hit_test(hwnd, x, y);
                APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    app.press_hit = Some(hit);
                    app.pressed_btn = match hit {
                        Hit::Button(code) => Some(code),
                        _ => None,
                    };
                    app.focus = match hit {
                        Hit::Nav(_) | Hit::Button(_) | Hit::Search | Hit::Row(_) => Some(hit),
                        _ => None,
                    };
                    if let Hit::Row(i) = hit {
                        app.focus_row = i;
                    }
                });
                if on_search {
                    APP.with(|slot| {
                        let mut app = slot.borrow_mut();
                        app.focus = Some(Hit::Search);
                        app.search_focused = true;
                    });
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let dragging = APP.with(|slot| {
                let mut app = slot.borrow_mut();
                if app.scroll_dragging {
                    app.scroll_dragging = false;
                    true
                } else {
                    false
                }
            });
            if dragging {
                let _ = ReleaseCapture();
                let _ = InvalidateRect(hwnd, None, false);
                return LRESULT(0);
            }
            let dpi = GetDpiForWindow(hwnd) as f32;
            let scale = dpi_scale(hwnd);
            let raw_x = (lparam.0 as u32 & 0xffff) as i16 as f32;
            let raw_y = ((lparam.0 as u32 >> 16) & 0xffff) as i16 as f32;
            let x = raw_x * scale;
            let y = raw_y * scale;
            let press = APP.with(|slot| {
                let mut app = slot.borrow_mut();
                app.pressed_btn = None;
                app.press_hit.take()
            });
            // 先取出按下记录再释放捕获：ReleaseCapture 会同步触发 WM_CAPTURECHANGED。
            let _ = ReleaseCapture();
            let hit = hit_test(hwnd, x, y);
            if press.is_some() && press == Some(hit) && hit != Hit::None {
                on_click(hwnd, x, y);
            }
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            APP.with(|slot| {
                let mut app = slot.borrow_mut();
                app.scroll_dragging = false;
                app.pressed_btn = None;
                app.press_hit = None;
                app.scrollbar_hover = false;
            });
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let dpi = GetDpiForWindow(hwnd) as f32;
            let scale = dpi_scale(hwnd);
            let raw_x = (lparam.0 as u32 & 0xffff) as i16 as f32;
            let raw_y = ((lparam.0 as u32 >> 16) & 0xffff) as i16 as f32;
            let x = raw_x * scale;
            let y = raw_y * scale;
            let dragging = APP.with(|slot| slot.borrow().scroll_dragging);
            if dragging {
                let scrolled = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    let (_, ch) = client_size(hwnd);
                    if let Some(scroll) = scroll_from_y(app.page, y, ch, app.scroll_max) {
                        if app.scroll != scroll {
                            app.scroll = scroll;
                            app.hover_nav = None;
                            app.hover_row = None;
                            app.hover_btn = None;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                });
                if scrolled {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            } else {
                update_hover(hwnd, x, y);
                ensure_hover_tracking(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            HOVER_TRACKING.with(|tracking| *tracking.borrow_mut() = false);
            clear_hover(hwnd);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hit = (lparam.0 & 0xffff) as u32;
            if hit == HTCLIENT {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let _ = ScreenToClient(hwnd, &mut pt);
                let dpi = GetDpiForWindow(hwnd) as f32;
                let scale = dpi_scale(hwnd);
                update_hover(hwnd, pt.x as f32 * scale, pt.y as f32 * scale);
                let interactive = APP.with(|slot| {
                    let app = slot.borrow();
                    app.hover_nav.is_some()
                        || app.hover_btn.is_some()
                        || app.hover_row.is_some()
                        || app.scrollbar_hover
                });
                if let Ok(cursor) = LoadCursorW(None, if interactive { IDC_HAND } else { IDC_ARROW }) {
                    SetCursor(cursor);
                }
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_KEYDOWN => {
            let key = wparam.0 as u16;
            let ctrl = (GetKeyState(0x11) as u16 & 0x8000) != 0;
            if ctrl && (0x31..=0x37).contains(&key) {
                let idx = (key - 0x31) as usize;
                let target = if idx < NAV.len() { NAV[idx].1 } else { Page::Settings };
                switch_page(hwnd, target);
                return LRESULT(0);
            }
            if ctrl && matches!(key, 0xBB | 0x6B) {
                zoom_set(hwnd, ZOOM_PCT.load(Ordering::Relaxed) + 10);
                return LRESULT(0);
            }
            if ctrl && matches!(key, 0xBD | 0x6D) {
                zoom_set(hwnd, ZOOM_PCT.load(Ordering::Relaxed).saturating_sub(10));
                return LRESULT(0);
            }
            if ctrl && key == 0x30 {
                zoom_set(hwnd, 100);
                return LRESULT(0);
            }
            if ctrl && key == 0x46 {
                // 本页已有搜索框就原地聚焦，别把用户从巡检/承租页跳到台账页。
                let page = APP.with(|slot| slot.borrow().page);
                if search_rect(client_size(hwnd).0, page).is_none() {
                    switch_page(hwnd, Page::Ledger);
                }
                APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    app.search_focused = true;
                    app.focus = Some(Hit::Search);
                });
                SEARCH.with(|slot| {
                    if let Some(search) = *slot.borrow() {
                        let _ = SetFocus(search);
                        let _ = SendMessageW(search, EM_SETSEL, WPARAM(0), LPARAM(-1));
                    }
                });
                let _ = InvalidateRect(hwnd, None, false);
                let (cw, ch) = client_size(hwnd);
                refresh_a11y_snapshot(hwnd);
                let idx = APP.with(|slot| focus_index_for(&slot.borrow(), cw, ch, Hit::Search));
                a11y::notify_focus(idx);
                return LRESULT(0);
            }
            if key == 0x09 && !ctrl {
                let shift = (GetKeyState(0x10) as u16 & 0x8000) != 0;
                move_focus(hwnd, if shift { -1 } else { 1 }, false);
                return LRESULT(0);
            }
            if matches!(key, 0x0D | 0x20) && !ctrl {
                if activate_focus(hwnd) {
                    return LRESULT(0);
                }
            }
            if matches!(key, 0x21 | 0x22 | 0x24 | 0x23 | 0x26 | 0x28) {
                let (_, ch_f) = client_size(hwnd);
                let moved_row = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    let Some(Hit::Row(cur)) = app.focus else {
                        return None;
                    };
                    let len = visible_row_len(&app, app.page);
                    if len == 0 {
                        return None;
                    }
                    let page_step = (((ch_f - 46.0 - table_body_top(app.page)).max(ROW_H)) / ROW_H)
                        .max(1.0) as i32;
                    let next = match key {
                        0x21 => cur as i32 - page_step,
                        0x22 => cur as i32 + page_step,
                        0x24 => 0,
                        0x23 => len as i32 - 1,
                        0x26 => cur as i32 - 1,
                        _ => cur as i32 + 1,
                    }
                    .clamp(0, len as i32 - 1) as usize;
                    app.focus_row = next;
                    app.focus = Some(Hit::Row(next));
                    ensure_row_visible(&mut app, next, ch_f);
                    app.hover_row = None;
                    app.hover_btn = None;
                    Some(next)
                });
                if let Some(next) = moved_row {
                    let _ = InvalidateRect(hwnd, None, false);
                    refresh_a11y_snapshot(hwnd);
                    let idx = APP.with(|slot| {
                        let app = slot.borrow();
                        let (cw2, ch2) = (client_size(hwnd).0, client_size(hwnd).1);
                        visible_focus_targets(&app, cw2, ch2).iter().position(|t| *t == Hit::Row(next))
                    });
                    a11y::notify_focus(idx);
                    return LRESULT(0);
                }
            }
            if key == 0x74 && !ctrl {
                let busy = APP.with(|slot| {
                    let app = slot.borrow();
                    app.busy.is_some()
                });
                let syncing = SYNC_RUNNING.lock().map(|r| *r).unwrap_or(false);
                if !busy && !syncing {
                    let dir = APP.with(|slot| slot.borrow().data.dir.clone());
                    let _ = spawn_job(hwnd, BgJob::Refresh { dir }, "正在刷新数据…");
                }
                return LRESULT(0);
            }
            if key == 0x1B {
                let handled = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    if !app.filter.is_empty() {
                        app.filter.clear();
                        app.scroll = 0;
                        app.hover_row = None;
                        true
                    } else if app.scroll > 0 {
                        app.scroll = 0;
                        true
                    } else if app.focus.is_some() {
                        app.focus = None;
                        true
                    } else {
                        false
                    }
                });
                if handled {
                    clear_search_box(hwnd);
                    APP.with(|slot| slot.borrow_mut().search_focused = false);
                    let _ = InvalidateRect(hwnd, None, false);
                }
                return LRESULT(0);
            }
            if matches!(key, 0x21 | 0x22 | 0x24 | 0x23 | 0x26 | 0x28) {
                let changed = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    let (_, ch) = client_size(hwnd);
                    let unit = if matches!(app.page, Page::Reports | Page::Settings) {
                        (ch as f32 * 0.35).clamp(60.0, 240.0) as i32
                    } else {
                        (ROW_H * 8.0) as i32
                    };
                    let before = app.scroll;
                    match key {
                        0x21 => app.scroll -= unit,
                        0x22 => app.scroll += unit,
                        0x24 => app.scroll = 0,
                        0x23 => app.scroll = app.scroll_max,
                        0x26 => app.scroll -= ROW_H as i32,
                        0x28 => app.scroll += ROW_H as i32,
                        _ => {}
                    }
                    app.scroll = app.scroll.clamp(0, app.scroll_max);
                    app.hover_row = None;
                    app.hover_btn = None;
                    app.scroll != before
                });
                if changed {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xffff) as u16 as i16;
            let ctrl_down = (GetKeyState(0x11) as u16 & 0x8000) != 0;
            if ctrl_down && delta != 0 {
                let cur = ZOOM_PCT.load(Ordering::Relaxed);
                if delta > 0 {
                    zoom_set(hwnd, cur + 10);
                } else {
                    zoom_set(hwnd, cur.saturating_sub(10));
                }
                return LRESULT(0);
            }
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = ScreenToClient(hwnd, &mut pt);
            // 光标坐标是物理像素，先换算成绘制用的逻辑坐标再判断区域。
            let wheel_scale = dpi_scale(hwnd);
            let logical_x = pt.x as f32 * wheel_scale;
            let logical_y = pt.y as f32 * wheel_scale;
            if logical_x >= SIDEBAR_W && logical_y > 100.0 {
                APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    let (_, ch) = client_size(hwnd);
                    let unit = if matches!(app.page, Page::Reports | Page::Settings) {
                        (ch as f32 * 0.12).clamp(40.0, 96.0) as i32
                    } else {
                        (ROW_H * 3.0) as i32
                    };
                    let step = if delta > 0 { -unit } else { unit };
                    app.scroll = (app.scroll + step).clamp(0, app.scroll_max);
                    app.hover_nav = None;
                    app.hover_row = None;
                    app.hover_btn = None;
                    app.scrollbar_hover = false;
                });
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_SYNC_PROMPT => {
            let code = SYNC_PROMPT_CODE.lock().ok().and_then(|slot| slot.clone());
            let tx = SYNC_PROMPT_TX.lock().ok().and_then(|mut slot| slot.take());
            if let (Some(code), Some(tx)) = (code, tx) {
                // 缩到托盘时弹窗可能被压在别的窗口后面，对方等 180 秒后会收到「已取消」。
                if !OFFSCREEN.load(Ordering::Relaxed) {
                    activate_main_window(hwnd);
                }
                let answer = message_box(
                    hwnd,
                    &HSTRING::from(format!(
                        "对端校验码：{code}\n\n请与对方屏幕核对，一致才继续同步。是否继续？"
                    )),
                    w!("核对同步校验码"),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                );
                let _ = tx.send(answer == IDYES);
            }
            LRESULT(0)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_SETFOCUS => {
            let (cw, ch) = client_size(hwnd);
            let focused_search = SEARCH.with(|slot| match *slot.borrow() {
                Some(search) => GetFocus() == search,
                None => false,
            });
            let idx = APP.with(|slot| {
                let mut app = slot.borrow_mut();
                app.search_focused = focused_search;
                if focused_search {
                    app.focus = Some(Hit::Search);
                }
                app.focus.and_then(|hit| focus_index_for(&app, cw, ch, hit))
            });
            refresh_a11y_snapshot(hwnd);
            if let Some(index) = idx {
                a11y::notify_focus(Some(index));
            }
            LRESULT(0)
        }
        WM_SYNC_INCOMING => {
            let ops = wparam.0;
            APP.with(|slot| {
                let mut app = slot.borrow_mut();
                let dir = app.data.dir.clone();
                if !dir.as_os_str().is_empty() {
                    app.data = Dataset::load(dir);
                    app.rows_cache = None;
                    app.diag = None;
                    app.status = Some((
                        format!("收到对端同步数据（{ops} 条操作），已刷新"),
                        true,
                    ));
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
            refresh_a11y_snapshot(hwnd);
            a11y::notify_alert();
            LRESULT(0)
        }
        WM_AUTO_UPDATE => {
            let msg = AUTO_UPDATE_MSG.lock().ok().and_then(|mut slot| slot.take());
            if let Some((msg, ok)) = msg {
                APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    app.status = Some((msg, ok));
                });
                let _ = InvalidateRect(hwnd, None, false);
                refresh_a11y_snapshot(hwnd);
                a11y::notify_alert();
            }
            LRESULT(0)
        }
        WM_SERVER_SYNC_FAILED => {
            let msg = SERVER_FAILURE.lock().ok().and_then(|mut slot| slot.take());
            if let Some(msg) = msg {
                APP.with(|slot| {
                    slot.borrow_mut().status = Some((format!("同步失败：{msg}"), false));
                });
                let _ = InvalidateRect(hwnd, None, false);
                refresh_a11y_snapshot(hwnd);
                a11y::notify_alert();
            }
            LRESULT(0)
        }
        WM_SYNC_DONE => {
            let result = SYNC_RESULT.lock().ok().and_then(|mut slot| slot.take());
            if let Some(result) = result {
                APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    app.busy = None;
                    app.hover_row = None;
                    app.hover_btn = None;
                    app.rows_cache = None;
                    app.diag = None;
                    match result {
                        Ok(message) => {
                            let dir = app.data.dir.clone();
                            app.data = Dataset::load(dir);
                            app.status = Some(match app.data.error.clone() {
                                Some(error) => (
                                    format!("同步完成，但重新加载数据失败：{error}"),
                                    false,
                                ),
                                None => (message, true),
                            });
                        }
                        Err(error) => {
                            app.status = Some((format!("同步失败：{error}"), false));
                        }
                    }
                });
                let _ = InvalidateRect(hwnd, None, false);
                refresh_a11y_snapshot(hwnd);
                a11y::notify_alert();
            }
            LRESULT(0)
        }
        WM_TASK_DONE => {
            close_progress_window();
            let result = TASK_RESULT.lock().ok().and_then(|mut slot| slot.take());
            if let Some(result) = result {
                let mut reloaded = false;
                let mut exported_result: Option<PathBuf> = None;
                APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    app.busy = None;
                    app.hover_row = None;
                    app.hover_btn = None;
                    app.rows_cache = None;
                    match result {
                        TaskResult::Message { ok, message, reload_dir } => {
                            if !ok {
                                op_log(&format!("后台任务失败：{message}"));
                            }
                            if let Some(dir) = reload_dir {
                                reloaded = true;
                                app.data = Dataset::load(dir);
                                clear_reload_filters(&mut app);
                            }
                            app.status = Some((message, ok));
                            app.diag = None;
                            if ok {
                                exported_result = LAST_EXPORT
                                    .lock()
                                    .ok()
                                    .and_then(|mut slot| slot.take());
                            }
                        }
                        TaskResult::Reloaded(dataset) => {
                            if dataset.error.is_some()
                                && app.data.error.is_none()
                                && app.data.store.is_some()
                            {
                                app.status = Some((
                                    format!("刷新失败：{}", dataset.error.unwrap_or_default()),
                                    false,
                                ));
                            } else {
                                reloaded = true;
                                app.status = Some(match dataset.error.clone() {
                                    Some(e) => (format!("刷新失败：{e}"), false),
                                    None => ("数据已刷新".to_string(), true),
                                });
                                app.data = dataset;
                                clear_reload_filters(&mut app);
                                app.diag = None;
                            }
                        }
                        TaskResult::Restored { ok, message, dataset } => {
                            app.data = dataset;
                            if ok {
                                reloaded = true;
                                clear_reload_filters(&mut app);
                            }
                            app.diag = None;
                            app.status = Some((message, ok));
                        }
                    }
                });
                if reloaded {
                    clear_search_box(hwnd);
                }
                let _ = InvalidateRect(hwnd, None, false);
                refresh_a11y_snapshot(hwnd);
                a11y::notify_alert();
                if let Some(path) = exported_result {
                    open_export_result_dialog(hwnd, path);
                }
            }
            // 完成消息处理完才释放任务闸门，避免与用户开新任务抢跑。
            if let Ok(mut running) = TASK_RUNNING.lock() {
                *running = false;
            }
            LRESULT(0)
        }
        WM_TRAY => {
            let event = (lparam.0 as u32) & 0xffff;
            if event == WM_LBUTTONUP {
                show_window_from_tray(hwnd);
                let _ = SetForegroundWindow(hwnd);
                let _ = InvalidateRect(hwnd, None, false);
            } else if event == WM_RBUTTONUP {
                show_tray_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let theme = palette();
            let (surface, _) = dialog_brushes();
            let hdc = HDC(wparam.0 as isize);
            SetBkColor(hdc, COLORREF(rgb_to_colorref(theme.surface)));
            SetTextColor(hdc, COLORREF(rgb_to_colorref(theme.text)));
            LRESULT(surface.0 as isize)
        }
        WM_COMMAND => {
        let cmd_id = (wparam.0 & 0xffff) as u16;
        let notify = ((wparam.0 >> 16) & 0xffff) as u16;

            let notify = ((wparam.0 >> 16) & 0xffff) as u16;
            if (wparam.0 & 0xffff) as u16 == 501 {
                if notify == 0x0100 {
                    let became = APP.with(|slot| {
                        let mut app = slot.borrow_mut();
                        let first = !app.search_focused;
                        app.search_focused = true;
                        if app.focus != Some(Hit::Search) {
                            app.focus = Some(Hit::Search);
                        }
                        first
                    });
                    let _ = InvalidateRect(hwnd, None, false);
                    if became {
                        let (cw, ch) = client_size(hwnd);
                        refresh_a11y_snapshot(hwnd);
                        let idx = APP.with(|slot| {
                            focus_index_for(&slot.borrow(), cw, ch, Hit::Search)
                        });
                        a11y::notify_focus(idx);
                    }
                    return LRESULT(0);
                }
                if notify == 0x0200 {
                    APP.with(|slot| slot.borrow_mut().search_focused = false);
                    let _ = InvalidateRect(hwnd, None, false);
                    refresh_a11y_snapshot(hwnd);
                    return LRESULT(0);
                }
                if notify == 0x0300 {
                    let text = read_text(HWND(lparam.0));
                    APP.with(|slot| {
                        let mut app = slot.borrow_mut();
                        app.filter = text;
                        app.scroll = 0;
                        app.hover_row = None;
                        app.ledger_selected.clear();
                    });
                    let _ = InvalidateRect(hwnd, None, false);
                }
                return LRESULT(0);
            }
            match (wparam.0 & 0xffff) as u16 {
                1 => {
                    activate_main_window(hwnd);
                }
                2 => {
                    let task_running = TASK_RUNNING.lock().map(|r| *r).unwrap_or(false);
                    let sync_running = SYNC_RUNNING.lock().map(|r| *r).unwrap_or(false);
                    // 别的电脑正在往本机同步（含正在恢复备份）时也要确认，不能静默退出。
                    let busy = sync_or_restore_active();
                    let mut proceed = true;
                    if task_running || sync_running || busy {
                        let answer = message_box(
                            hwnd,
                            &HSTRING::from("后台任务仍在进行（备份/恢复备份或同步），立即退出可能中断备份、恢复或同步，确定退出？"),
                            w!("确认退出"),
                            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                        );
                        proceed = answer == IDYES;
                    }
                    if proceed {
                        EXITING.store(true, Ordering::Relaxed);
                        remove_tray(hwnd);
                        save_state(hwnd);
                        let _ = DestroyWindow(hwnd);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if OFFSCREEN.load(Ordering::Relaxed) || !TRAY_OK.load(Ordering::Relaxed) {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            save_state(hwnd);
            release_render();
            APP.with(|slot| {
                let mut app = slot.borrow_mut();
                app.status = None;
                app.status_seen = None;
                app.status_deadline = None;
                app.hover_nav = None;
                app.hover_row = None;
                app.hover_btn = None;
                app.search_hover = false;
                app.scrollbar_hover = false;
                app.search_focused = false;
                app.press_hit = None;
                app.pressed_btn = None;
                app.scroll_dragging = false;
                app.rows_cache = None;
                app.diag = None;
            });
            HOVER_TRACKING.with(|tracking| *tracking.borrow_mut() = false);
            let _ = KillTimer(hwnd, 1);
            let _ = KillTimer(hwnd, 2);
            let _ = ShowWindow(hwnd, SW_HIDE);
            LRESULT(0)
        }
        WM_QUERYENDSESSION => {
            save_state(hwnd);
            LRESULT(1)
        }
        WM_DESTROY => {
            remove_tray(hwnd);
            save_state(hwnd);
            release_render();
            let _ = KillTimer(hwnd, 1);
            let _ = KillTimer(hwnd, 2);
            SEARCH_FONT.with(|slot| {
                if let Some(font) = slot.borrow_mut().take() {
                    let _ = DeleteObject(HGDIOBJ(font.0));
                }
            });
            UI.with(|slot| {
                *slot.borrow_mut() = None;
            });
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => {
            if msg != 0
                && msg == TASKBAR_CREATED.load(Ordering::Relaxed)
                && TRAY_ENABLED.load(Ordering::Relaxed)
            {
                add_tray(hwnd);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

fn primary_metrics(page: Page) -> Option<(f32, &'static str, u8)> {
    match page {
        Page::Dashboard => Some((118.0, "刷新数据", 1)),
        Page::Ledger => Some((140.0, "＋ 新增台账", 2)),
        Page::Inspections => Some((140.0, "＋ 新增巡检", 3)),
        Page::Buildings => Some((150.0, "＋ 新增楼栋", 5)),
        Page::Library => Some((150.0, "＋ 新增短语", 6)),
        Page::Tenants => Some((140.0, "＋ 新增走访", 4)),
        _ => None,
    }
}

fn nav_rect(index: usize) -> (f32, f32, f32, f32) {
    (14.0, NAV_TOP + index as f32 * NAV_STEP, SIDEBAR_W - 28.0, 40.0)
}

fn settings_rect() -> (f32, f32, f32, f32) {
    let y = NAV_TOP + NAV.len() as f32 * NAV_STEP;
    (14.0, y + 34.0, SIDEBAR_W - 28.0, 40.0)
}

fn in_rect(x: f32, y: f32, r: (f32, f32, f32, f32)) -> bool {
    x >= r.0 && x <= r.0 + r.2 && y >= r.1 && y <= r.1 + r.3
}

struct BatchCloseCtx {
    parent: HWND,
    date: HWND,
    repairer: HWND,
    font: HFONT,
    keys: Vec<String>,
}

thread_local! {
    static BATCH_CLOSE: RefCell<Option<BatchCloseCtx>> = const { RefCell::new(None) };
}

/// 批量销号：给选中的台账行统一填销号日期/整改人（留空则保留原值）。
unsafe fn open_ledger_batch_close(parent: HWND) {
    if BATCH_CLOSE.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let keys = APP.with(|slot| slot.borrow().ledger_selected.clone());
    if keys.is_empty() {
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(parent, style, WS_EX_DLGMODALFRAME, 580.0, 260.0, base_scale, dpi);
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmBatchCloseDialog"),
        &HSTRING::from(format!("批量销号（{} 条）", keys.len())),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateWindowFont(scale);
    let sx = |v: f32| (v * scale) as i32;
    let hint = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("只更新填写的字段；留空不会清除原值。销号日期不能早于发现日期。"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(24.0),
        sx(16.0),
        sx(532.0),
        sx(28.0),
        dialog,
        None,
        instance,
        None,
    );
    let l_date = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("销号日期"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(24.0),
        sx(62.0),
        sx(80.0),
        sx(28.0),
        dialog,
        None,
        instance,
        None,
    );
    let date_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(110.0),
        sx(58.0),
        sx(150.0),
        sx(30.0),
        dialog,
        HMENU(301),
        instance,
        None,
    );
    let (_, today_date) = today_strings();
    let _ = SetWindowTextW(date_edit, &HSTRING::from(today_date));
    set_edit_cue(date_edit, "YYYY-MM-DD（可留空）");
    let l_rep = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("整改人"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(280.0),
        sx(62.0),
        sx(60.0),
        sx(28.0),
        dialog,
        None,
        instance,
        None,
    );
    let repairer_edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(342.0),
        sx(58.0),
        sx(140.0),
        sx(30.0),
        dialog,
        HMENU(302),
        instance,
        None,
    );
    set_edit_cue(repairer_edit, "最多两人，空格分隔");
    let pick = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("选人"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(488.0),
        sx(58.0),
        sx(68.0),
        sx(30.0),
        dialog,
        // 不用 ID 3：绘制规则把 3 当危险按钮，会把「选人」画成红色。
        HMENU(4),
        instance,
        None,
    );
    let save = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("确定销号"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32),
        sx(442.0),
        sx(178.0),
        sx(114.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(330.0),
        sx(178.0),
        sx(100.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [hint, l_date, l_rep, date_edit, repairer_edit, pick, save, cancel] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    style_dialog_controls(dialog);
    BATCH_CLOSE.with(|slot| {
        *slot.borrow_mut() = Some(BatchCloseCtx {
            parent,
            date: date_edit,
            repairer: repairer_edit,
            font,
            keys,
        });
    });
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(date_edit);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn batch_close_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 4 {
                let (staff, current) = BATCH_CLOSE.with(|slot| {
                    let borrow = slot.borrow();
                    let staff = APP.with(|app| app.borrow().data.staff.clone());
                    let current = borrow
                        .as_ref()
                        .map(|ctx| read_text(ctx.repairer))
                        .unwrap_or_default();
                    (staff, current)
                });
                if let Some(choice) = choose_from_list(hwnd, "选择整改人", &staff) {
                    let mut names = split_names(&current);
                    if !names.contains(&choice) {
                        if names.len() >= 2 {
                            message_box(
                                hwnd,
                                &HSTRING::from("整改人最多两人。"),
                                w!("提示"),
                                MB_OK | MB_ICONWARNING,
                            );
                            return LRESULT(0);
                        }
                        names.push(choice);
                        BATCH_CLOSE.with(|slot| {
                            if let Some(ctx) = slot.borrow().as_ref() {
                                let _ = SetWindowTextW(ctx.repairer, &HSTRING::from(names.join(" ")));
                            }
                        });
                    }
                }
            } else if id == 1 {
                let data = BATCH_CLOSE.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|ctx| (read_text(ctx.date), read_text(ctx.repairer), ctx.keys.clone()))
                });
                let Some((date, repairer, keys)) = data else {
                    return LRESULT(0);
                };
                let date = date.trim().to_string();
                if !date.is_empty() && !valid_date(&date) {
                    message_box(
                        hwnd,
                        &HSTRING::from("销号日期格式应为 YYYY-MM-DD（或留空）"),
                        w!("日期不正确"),
                        MB_OK | MB_ICONWARNING,
                    );
                    return LRESULT(0);
                }
                let mut names = split_names(&repairer);
                if names.len() > 2 {
                    // 提示写的是「最多两人」，手打三人也必须拦，不能悄悄截断。
                    message_box(
                        hwnd,
                        &HSTRING::from("整改人最多两人，请手动删去多余的人。"),
                        w!("提示"),
                        MB_OK | MB_ICONWARNING,
                    );
                    return LRESULT(0);
                }
                let repairer_text = names.join(" ");
                if date.is_empty() && repairer_text.is_empty() {
                    message_box(
                        hwnd,
                        &HSTRING::from("销号日期和整改人至少填一项。"),
                        w!("提示"),
                        MB_OK | MB_ICONWARNING,
                    );
                    return LRESULT(0);
                }
                let (result, staff_errors) = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    let mut staff_errors = Vec::new();
                    for name in &names {
                        if let Err(e) = app.data.ensure_staff(name) {
                            staff_errors.push(format!("{name}：{e}"));
                        }
                    }
                    let r = app.data.batch_close(&keys, &date, &repairer_text);
                    if let Ok(n) = r {
                        app.ledger_selected.clear();
                        app.rows_cache = None;
                        app.diag = None;
                        app.status = Some((format!("已批量销号 {n} 条"), true));
                    }
                    (r, staff_errors)
                });
                match result {
                    Ok(n) => {
                        op_log(&format!("批量销号 {n} 条"));
                        if !staff_errors.is_empty() {
                            message_box(
                                hwnd,
                                &HSTRING::from(format!(
                                    "已批量销号 {n} 条，但人员库保存失败：{}。本次销号不受影响。",
                                    staff_errors.join("；")
                                )),
                                w!("人员库保存失败"),
                                MB_OK | MB_ICONWARNING,
                            );
                        }
                        let _ = DestroyWindow(hwnd);
                    }
                    Err(e) => {
                        message_box(hwnd, &HSTRING::from(e), w!("批量销号失败"), MB_OK | MB_ICONERROR);
                    }
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            BATCH_CLOSE.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct LedgerViewCtx {
    parent: HWND,
    key: String,
    font: HFONT,
}

thread_local! {
    static LEDGER_VIEW: RefCell<Option<LedgerViewCtx>> = const { RefCell::new(None) };
}

/// 台账只读查看页：整条记录完整展示，点「编辑」才进入可改模式。
unsafe fn open_ledger_view(parent: HWND, key: String) {
    if LEDGER_VIEW.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let Some(row) = APP.with(|slot| slot.borrow().data.ledger.iter().find(|r| r.source_key == key).cloned()) else {
        return;
    };
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(parent, style, WS_EX_DLGMODALFRAME, 660.0, 470.0, base_scale, dpi);
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmLedgerViewDialog"),
        w!("台账详情（只读）"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateWindowFont(scale);
    let sx = |v: f32| (v * scale) as i32;
    let body = format!(
        "楼栋/单位：{}\r\n月份：{}\r\n系统：{}\r\n问题描述：{}\r\n发现日期：{}\r\n来源：{}\r\n整改人：{}\r\n销号日期：{}\r\n备注：{}",
        row.building,
        row.month,
        if row.system.is_empty() { "—" } else { row.system.as_str() },
        row.desc,
        row.found_date,
        if row.source_deleted {
            format!("{}（来源已删除）", row.source_kind.label())
        } else {
            row.source_kind.label().to_string()
        },
        if row.repairer.is_empty() { "—" } else { row.repairer.as_str() },
        if row.close_date.is_empty() { "—" } else { row.close_date.as_str() },
        if row.remark.is_empty() { "—" } else { row.remark.as_str() },
    );
    let view = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0
                | WS_VISIBLE.0
                | WS_VSCROLL.0
                | ES_MULTILINE as u32
                | ES_READONLY as u32
                | ES_AUTOVSCROLL as u32,
        ),
        sx(24.0),
        sx(24.0),
        sx(612.0),
        sx(340.0),
        dialog,
        HMENU(901),
        instance,
        None,
    );
    let _ = SetWindowTextW(view, &HSTRING::from(crlf(&body)));
    let edit = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("编辑"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32),
        sx(406.0),
        sx(386.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let close = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("关闭"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(526.0),
        sx(386.0),
        sx(110.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [view, edit, close] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    style_dialog_controls(dialog);
    LEDGER_VIEW.with(|slot| {
        *slot.borrow_mut() = Some(LedgerViewCtx { parent, key: row.source_key.clone(), font });
    });
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(edit);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn ledger_view_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let target = LEDGER_VIEW.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| (ctx.parent, ctx.key.clone()))
                });
                if let Some((parent, key)) = target {
                    let _ = DestroyWindow(hwnd);
                    open_ledger_edit(parent, key);
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            LEDGER_VIEW.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct NoteLibraryCtx {
    parent: HWND,
    list: HWND,
    font: HFONT,
}

thread_local! {
    static NOTE_LIBRARY: RefCell<Option<NoteLibraryCtx>> = const { RefCell::new(None) };
}

unsafe fn note_library_fill(list: HWND) {
    let _ = SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    let notes = APP.with(|slot| slot.borrow().data.note_library.clone());
    if notes.is_empty() {
        let wide: Vec<u16> = "（暂无常用语，点「新增」添加）".encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    } else {
        for note in &notes {
            let wide: Vec<u16> = note.encode_utf16().chain(std::iter::once(0)).collect();
            let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
        }
        let _ = SendMessageW(list, LB_SETCURSEL, WPARAM(0), LPARAM(0));
    }
}

unsafe fn open_note_library_dialog(parent: HWND) {
    if NOTE_LIBRARY.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(parent, style, WS_EX_DLGMODALFRAME, 560.0, 460.0, base_scale, dpi);
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmNoteLibraryDialog"),
        w!("备注常用语库"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateWindowFont(scale);
    let sx = |v: f32| (v * scale) as i32;
    let hint = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("台账编辑备注时点「常用语」即可选用；保存新备注也会自动收进来。"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(20.0),
        sx(14.0),
        sx(520.0),
        sx(24.0),
        dialog,
        None,
        instance,
        None,
    );
    let list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32 | WS_VSCROLL.0),
        sx(20.0),
        sx(48.0),
        sx(520.0),
        sx(296.0),
        dialog,
        HMENU(161),
        instance,
        None,
    );
    let mk = |label: PCWSTR, id: usize, left: f32, width: f32| -> HWND {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            label,
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
            sx(left),
            sx(358.0),
            sx(width),
            sx(36.0),
            dialog,
            HMENU(id as isize),
            instance,
            None,
        )
    };
    let add = mk(w!("新增"), 1, 20.0, 84.0);
    let edit = mk(w!("编辑"), 2, 114.0, 84.0);
    let del = mk(w!("删除"), 3, 208.0, 84.0);
    let reset = mk(w!("恢复内置"), 4, 302.0, 104.0);
    let close = mk(w!("关闭"), 5, 420.0, 120.0);
    for handle in [hint, list, add, edit, del, reset, close] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    note_library_fill(list);
    style_dialog_controls(dialog);
    NOTE_LIBRARY.with(|slot| {
        *slot.borrow_mut() = Some(NoteLibraryCtx { parent, list, font });
    });
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(list);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe fn save_notes_and_refresh(
    dialog: HWND,
    list: HWND,
    notes: Vec<String>,
    ok_msg: &str,
) -> bool {
    let result = APP.with(|slot| {
        let mut app = slot.borrow_mut();
        let r = app.data.save_note_library(notes);
        match &r {
            Ok(()) => {
                app.rows_cache = None;
                app.status = Some((ok_msg.to_string(), true));
            }
            Err(e) => app.status = Some((format!("保存备注常用语失败：{e}"), false)),
        }
        r
    });
    match result {
        Ok(()) => {
            note_library_fill(list);
            let _ = InvalidateRect(dialog, None, false);
            true
        }
        Err(e) => {
            message_box(dialog, &HSTRING::from(e), w!("保存失败"), MB_OK | MB_ICONERROR);
            false
        }
    }
}

unsafe extern "system" fn note_library_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            let list = GetDlgItem(hwnd, 161);
            let sel = if list.0 != 0 {
                SendMessageW(list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0
            } else {
                -1
            };
            if id == 5 {
                let _ = DestroyWindow(hwnd);
            } else if id == 1 {
                if let Some(text) = open_input_dialog(hwnd, "新增备注常用语", "要加入常用语库的备注文字", "", false) {
                    let text = text.trim().to_string();
                    if !text.is_empty() {
                        let notes = APP.with(|slot| {
                            let mut notes = slot.borrow().data.note_library.clone();
                            if !notes.contains(&text) {
                                notes.push(text);
                            }
                            notes
                        });
                        save_notes_and_refresh(hwnd, list, notes, "已新增备注常用语");
                    }
                }
            } else if id == 2 {
                if sel >= 0 {
                    let current = APP.with(|slot| {
                        slot.borrow().data.note_library.get(sel as usize).cloned().unwrap_or_default()
                    });
                    if !current.is_empty() {
                        if let Some(text) = open_input_dialog(hwnd, "编辑备注常用语", "常用语内容", &current, false) {
                            let text = text.trim().to_string();
                            if !text.is_empty() {
                                let notes = APP.with(|slot| {
                                    let mut notes = slot.borrow().data.note_library.clone();
                                    if let Some(item) = notes.get_mut(sel as usize) {
                                        *item = text;
                                    }
                                    notes
                                });
                                save_notes_and_refresh(hwnd, list, notes, "已保存备注常用语");
                            }
                        }
                    }
                }
            } else if id == 3 {
                if sel >= 0 {
                    let current = APP.with(|slot| {
                        slot.borrow().data.note_library.get(sel as usize).cloned().unwrap_or_default()
                    });
                    if !current.is_empty() {
                        let answer = message_box(
                            hwnd,
                            &HSTRING::from(format!("删除常用语「{current}」？")),
                            w!("确认删除"),
                            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                        );
                        if answer == IDYES {
                            let notes = APP.with(|slot| {
                                let mut notes = slot.borrow().data.note_library.clone();
                                if (sel as usize) < notes.len() {
                                    notes.remove(sel as usize);
                                }
                                notes
                            });
                            save_notes_and_refresh(hwnd, list, notes, "已删除备注常用语");
                        }
                    }
                }
            } else if id == 4 {
                let answer = message_box(
                    hwnd,
                    w!("恢复内置备注常用语？本机增删改将被覆盖。"),
                    w!("恢复内置"),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                );
                if answer == IDYES {
                    let result = APP.with(|slot| {
                        let mut app = slot.borrow_mut();
                        let r = app.data.reset_note_library();
                        match &r {
                            Ok(()) => {
                                app.rows_cache = None;
                                app.status = Some(("已恢复内置备注常用语".to_string(), true));
                            }
                            Err(e) => app.status = Some((format!("恢复失败：{e}"), false)),
                        }
                        r
                    });
                    if let Ok(()) = result {
                        note_library_fill(list);
                        let _ = InvalidateRect(hwnd, None, false);
                    } else if let Err(e) = result {
                        // 对话框还开着，主窗底部提示会被挡住，必须弹框告知。
                        message_box(hwnd, &HSTRING::from(format!("恢复内置备注常用语失败：{e}")), w!("恢复失败"), MB_OK | MB_ICONERROR);
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            NOTE_LIBRARY.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 场所码：把内置图片写到 tmp/qr 并用只读的图片查看器打开（可放大缩小）。
/// 只读：这里不是照片目录，不能粘贴、删除，也不参与照片计数与同步。
unsafe fn open_project_qr(parent: HWND) {
    let dir = exe_dir().join("tmp").join("qr");
    if let Err(e) = fs::create_dir_all(&dir) {
        APP.with(|slot| {
            slot.borrow_mut().status = Some((format!("打开场所码失败：{e}"), false));
        });
        let _ = InvalidateRect(parent, None, false);
        return;
    }
    let path = dir.join("project-qr.png");
    if !path.is_file() {
        if let Err(e) = fs::write(&path, PROJECT_QR_PNG) {
            APP.with(|slot| {
                slot.borrow_mut().status = Some((format!("写入场所码图片失败：{e}"), false));
            });
            let _ = InvalidateRect(parent, None, false);
            return;
        }
    }
    open_gallery(parent, dir, true);
}

/// 台账批量删除：仅删除手工台账行与人工字段；来源派生行不能删（去原记录改）。
unsafe fn confirm_ledger_batch_delete(hwnd: HWND) {
    let keys = APP.with(|slot| slot.borrow().ledger_selected.clone());
    if keys.is_empty() {
        return;
    }
    let (manual, derived, preview) = APP.with(|slot| {
        let app = slot.borrow();
        let mut manual = Vec::new();
        let mut derived = 0usize;
        let mut preview: Vec<String> = Vec::new();
        for key in &keys {
            match app.data.ledger.iter().find(|r| &r.source_key == key) {
                Some(row) if row.source_kind == data::LedgerSource::Manual => {
                    manual.push(key.clone());
                    if preview.len() < 6 {
                        let desc = ellipsize(&row.desc, 22.0 * 12.0, 12.0);
                        preview.push(format!(
                            "· {} {} {}：{}",
                            row.building, row.month, row.system, desc
                        ));
                    }
                }
                Some(_) => derived += 1,
                None => {}
            }
        }
        (manual, derived, preview)
    });
    if manual.is_empty() {
        message_box(
            hwnd,
            &HSTRING::from(format!(
                "所选 {derived} 条都来自检查记录，台账里不能直接删除。\n\n请到对应巡检/承租记录里删除那条隐患。"
            )),
            w!("无法删除"),
            MB_OK | MB_ICONWARNING,
        );
        return;
    }
    let note = if derived > 0 {
        format!("其中 {derived} 条来自检查记录，将跳过。")
    } else {
        String::new()
    };
    let mut listing = preview.join("\n");
    if manual.len() > preview.len() {
        listing.push_str(&format!("\n… 另有 {} 条", manual.len() - preview.len()));
    }
    let answer = message_box(
        hwnd,
        &HSTRING::from(format!(
            "确定删除 {0} 条手工台账？{note}\n\n{listing}\n\n删除后无法恢复（如需保险请先备份）。",
            manual.len()
        )),
        w!("确认批量删除"),
        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
    );
    if answer != IDYES {
        return;
    }
    let mut deleted = 0usize;
    let mut first_err = None;
    for key in &manual {
        let result = APP.with(|slot| slot.borrow_mut().data.delete_manual_ledger(key));
        match result {
            Ok(()) => deleted += 1,
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        app.ledger_selected.clear();
        app.rows_cache = None;
        app.diag = None;
        app.status = Some(match first_err {
            Some(e) => (format!("删除了 {deleted} 条，其余失败：{e}"), false),
            None => (format!("已删除 {deleted} 条手工台账"), true),
        });
    });
    let _ = InvalidateRect(hwnd, None, false);
}

// ==================== 回收站 / 照片包 / 日志 ====================

fn human_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / 1024.0 / 1024.0 / 1024.0)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[derive(Clone)]
enum RecycleItem {
    Backup {
        label: String,
        path: PathBuf,
    },
    TrashDir {
        label: String,
        path: PathBuf,
    },
    /// 软删除项目：数据仍在库里，只是从项目列表隐藏。
    DeletedProject {
        label: String,
        key: String,
    },
}

impl RecycleItem {
    fn label(&self) -> &str {
        match self {
            Self::Backup { label, .. }
            | Self::TrashDir { label, .. }
            | Self::DeletedProject { label, .. } => label,
        }
    }

    fn path(&self) -> Option<&Path> {
        match self {
            Self::Backup { path, .. } | Self::TrashDir { path, .. } => Some(path),
            Self::DeletedProject { .. } => None,
        }
    }
}

struct RecycleCtx {
    parent: HWND,
    list: HWND,
    font: HFONT,
    items: Vec<RecycleItem>,
}

thread_local! {
    static RECYCLE: RefCell<Option<RecycleCtx>> = const { RefCell::new(None) };
}

/// 恢复一个软删除项目后只刷新列表，不关闭对话框，方便继续处理其他项目。
unsafe fn recycle_refresh_after_restore(hwnd: HWND, key: &str) {
    RECYCLE.with(|slot| {
        let mut cell = slot.borrow_mut();
        let Some(ctx) = cell.as_mut() else { return; };
        ctx.items.retain(|item| {
            !matches!(item, RecycleItem::DeletedProject { key: k, .. } if k == key)
        });
        let list = ctx.list;
        let _ = SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
        if ctx.items.is_empty() {
            let wide: Vec<u16> = "（回收站是空的）".encode_utf16().chain(std::iter::once(0)).collect();
            let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
        } else {
            for item in &ctx.items {
                let wide: Vec<u16> = item.label().encode_utf16().chain(std::iter::once(0)).collect();
                let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
            }
            let _ = SendMessageW(list, LB_SETCURSEL, WPARAM(0), LPARAM(0));
        }
    });
    let _ = InvalidateRect(hwnd, None, false);
}

/// 回收站：备份 zip 可整体恢复；软删除项目可放回项目列表。
unsafe fn open_recycle_dialog(parent: HWND) {
    if RECYCLE.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let base = exe_dir();
    let mut items: Vec<RecycleItem> = Vec::new();
    if let Ok(entries) = fs::read_dir(base.join("backups")) {
        let mut list: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("zip"))
                        .unwrap_or(false)
            })
            .collect();
        list.sort();
        list.reverse();
        for path in list {
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            items.push(RecycleItem::Backup {
                label: format!(
                    "备份  {}  （{}）",
                    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                    human_size(size)
                ),
                path,
            });
        }
    }
    if let Ok(entries) = fs::read_dir(base.join("backups").join("trash")) {
        let mut list: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        list.sort();
        list.reverse();
        for path in list {
            items.push(RecycleItem::TrashDir {
                label: format!(
                    "已删除  {}",
                    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
                ),
                path,
            });
        }
    }
    let deleted_projects = APP.with(|slot| slot.borrow().data.deleted_projects.clone());
    for (key, name) in deleted_projects {
        items.push(RecycleItem::DeletedProject {
            label: format!("已删除项目  {name}"),
            key,
        });
    }
    let Ok(instance) = GetModuleHandleW(None) else { return };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(parent, style, WS_EX_DLGMODALFRAME, 720.0, 520.0, base_scale, dpi);
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmRecycleDialog"),
        w!("回收站"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateWindowFont(scale);
    let sx = |v: f32| (v * scale) as i32;
    let hint = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("备份可整体恢复（覆盖当前数据）；「已删除」项目可恢复回原位；永久删除会清掉磁盘文件。"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(18.0),
        sx(14.0),
        sx(684.0),
        sx(36.0),
        dialog,
        None,
        instance,
        None,
    );
    let list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32 | WS_VSCROLL.0),
        sx(18.0),
        sx(56.0),
        sx(684.0),
        sx(340.0),
        dialog,
        HMENU(131),
        instance,
        None,
    );
    let restore = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("恢复选中"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32),
        sx(286.0),
        sx(410.0),
        sx(120.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let open_dir_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("打开目录"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(154.0),
        sx(410.0),
        sx(120.0),
        sx(38.0),
        dialog,
        HMENU(6),
        instance,
        None,
    );
    let purge = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("永久删除"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(418.0),
        sx(410.0),
        sx(120.0),
        sx(38.0),
        dialog,
        HMENU(3),
        instance,
        None,
    );
    let close = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("关闭"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(550.0),
        sx(410.0),
        sx(152.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [hint, list, restore, open_dir_btn, purge, close] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    for item in &items {
        let wide: Vec<u16> = item.label().encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    }
    if items.is_empty() {
        let wide: Vec<u16> = "（回收站是空的）".encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    } else {
        let _ = SendMessageW(list, LB_SETCURSEL, WPARAM(0), LPARAM(0));
    }
    RECYCLE.with(|slot| {
        *slot.borrow_mut() = Some(RecycleCtx { parent, list, font, items });
    });
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(list);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

fn CreateWindowFont(scale: f32) -> HFONT {
    unsafe {
        CreateFontW(
            (-15.0 * scale) as i32,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            &HSTRING::from(font_face()),
        )
    }
}

unsafe extern "system" fn recycle_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 2 {
                let _ = DestroyWindow(hwnd);
            } else if id == 3 {
                let picked = RECYCLE.with(|slot| {
                    let borrow = slot.borrow();
                    let ctx = borrow.as_ref()?;
                    let sel = SendMessageW(ctx.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                    if sel < 0 {
                        return None;
                    }
                    ctx.items.get(sel as usize).cloned()
                });
                let Some(item) = picked else {
                    return LRESULT(0);
                };
                let label = item.label().to_string();
                let Some(path) = (match &item {
                    RecycleItem::Backup { path, .. } | RecycleItem::TrashDir { path, .. } => {
                        Some(path.clone())
                    }
                    RecycleItem::DeletedProject { .. } => None,
                }) else {
                    message_box(
                        hwnd,
                        &HSTRING::from(format!(
                            "「{label}」是软删除：记录仍完整保留在数据库里，照片也原样留在磁盘上。\n这里不会清掉任何文件，只在项目列表里隐藏，可随时恢复。\n要连同照片彻底删除，请先备份，再到数据目录手动处理。"
                        )),
                        w!("数据仍保留"),
                        MB_OK | MB_ICONINFORMATION,
                    );
                    return LRESULT(0);
                };
                let hint = format!(
                    "永久删除「{label}」？\n\n这会真正删除磁盘上的文件，无法恢复。\n如果还不确定，先关掉这个窗口到「报告导出」页生成一份备份再删。"
                );
                let answer = message_box(
                    hwnd,
                    &HSTRING::from(hint),
                    w!("确认永久删除"),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                );
                if answer == IDYES {
                    let result = if path.is_dir() {
                        fs::remove_dir_all(&path).map_err(|e| e.to_string())
                    } else {
                        fs::remove_file(&path).map_err(|e| e.to_string())
                    };
                    match result {
                        Ok(()) => {
                            let parent = RECYCLE.with(|slot| {
                                let mut borrow = slot.borrow_mut();
                                if let Some(ctx) = borrow.as_mut() {
                                    ctx.items.retain(|it| it.path() != Some(path.as_path()));
                                    let _ = SendMessageW(ctx.list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
                                    if ctx.items.is_empty() {
                                        let wide: Vec<u16> = "（回收站是空的）".encode_utf16().chain(std::iter::once(0)).collect();
                                        let _ = SendMessageW(ctx.list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
                                    } else {
                                        for it in &ctx.items {
                                            let wide: Vec<u16> = it.label().encode_utf16().chain(std::iter::once(0)).collect();
                                            let _ = SendMessageW(ctx.list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
                                        }
                                        let _ = SendMessageW(ctx.list, LB_SETCURSEL, WPARAM(0), LPARAM(0));
                                    }
                                    Some(ctx.parent)
                                } else {
                                    None
                                }
                            });
                            APP.with(|slot| {
                                let mut app = slot.borrow_mut();
                                app.status = Some((format!("已永久删除「{label}」"), true));
                            });
                            op_log(&format!("回收站永久删除：{label}"));
                            if let Some(parent) = parent {
                                let _ = InvalidateRect(parent, None, false);
                            }
                        }
                        Err(e) => {
                            message_box(
                                hwnd,
                                &HSTRING::from(format!("永久删除失败：{e}")),
                                w!("删除失败"),
                                MB_OK | MB_ICONERROR,
                            );
                        }
                    }
                }
            } else if id == 6 {
                let dir = exe_dir().join("backups");
                let _ = fs::create_dir_all(&dir);
                let path = HSTRING::from(dir.to_string_lossy().to_string());
                let _ = ShellExecuteW(hwnd, w!("open"), &path, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            } else if id == 1 {
                let picked = RECYCLE.with(|slot| {
                    let borrow = slot.borrow();
                    let ctx = borrow.as_ref()?;
                    let sel = SendMessageW(ctx.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                    if sel < 0 {
                        return None;
                    }
                    ctx.items.get(sel as usize).cloned()
                });
                let Some(item) = picked else {
                    return LRESULT(0);
                };
                let label = item.label().to_string();
                if let RecycleItem::DeletedProject { key, .. } = &item {
                    let name = APP.with(|slot| {
                        slot.borrow()
                            .data
                            .deleted_projects
                            .iter()
                            .find(|(k, _)| k == key)
                            .map(|(_, n)| n.clone())
                            .unwrap_or_else(|| label.clone())
                    });
                    let hint = format!("恢复已删除项目「{name}」？恢复后它会重新出现在项目列表里，历史数据原样保留。");
                    let answer = message_box(
                        hwnd,
                        &HSTRING::from(hint),
                        w!("确认恢复"),
                        MB_YESNO | MB_ICONQUESTION,
                    );
                    if answer == IDYES {
                        let restored = APP.with(|slot| {
                            let mut app = slot.borrow_mut();
                            let Some(store) = app.data.store.as_mut() else {
                                app.status =
                                    Some(("数据库未打开，无法恢复项目".to_string(), false));
                                return false;
                            };
                            match store.set_project_deleted(key, false) {
                                Ok(()) => true,
                                Err(e) => {
                                    app.status = Some((format!("恢复失败：{e}"), false));
                                    false
                                }
                            }
                        });
                        if restored {
                            op_log(&format!("回收站恢复项目：{name}"));
                            APP.with(|slot| {
                                let mut app = slot.borrow_mut();
                                app.data.deleted_projects.retain(|(k, _)| k != key);
                                app.rows_cache = None;
                                app.status = Some((format!("已恢复项目「{name}」"), true));
                            });
                            // 只刷新列表，不关对话框：可继续恢复或永久删除其他项目。
                            recycle_refresh_after_restore(hwnd, &key);
                        }
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                    return LRESULT(0);
                }
                let hint = match &item {
                    RecycleItem::Backup { .. } => restore_confirm_message(&label),
                    _ => format!("将把「{label}」恢复到原位置，确定继续？"),
                };
                let answer = message_box(
                    hwnd,
                    &HSTRING::from(hint),
                    w!("确认恢复"),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                );
                if answer == IDYES {
                    if let RecycleItem::Backup { path, .. } = &item {
                        if let Some(reason) = restore_block_reason() {
                            // 同步进行中绝不能先关库再恢复：保留对话框和当前数据，提示稍后再试。
                            let _ = message_box(
                                hwnd,
                                &HSTRING::from(reason),
                                w!("无法恢复"),
                                MB_OK | MB_ICONWARNING,
                            );
                            return LRESULT(0);
                        }
                        let zip = path.clone();
                        let parent = RECYCLE.with(|slot| slot.borrow().as_ref().map(|ctx| ctx.parent));
                        let Some(parent) = parent else {
                            return LRESULT(0);
                        };
                        let (dir, root) = APP.with(|slot| {
                            let mut app = slot.borrow_mut();
                            let dir = app.data.dir.clone();
                            let root = dir.parent().unwrap_or(&dir).to_path_buf();
                            // 替换 itm.db 前必须先释放连接；失败路径会重新加载数据（见下）。
                            app.data.store = None;
                            (dir, root)
                        });
                        // 先关对话框并解锁主窗口，恢复结果由主窗 WM_TASK_DONE 统一处理；
                        // 否则结果发进对话框，busy 和进度窗永远不会结束。
                        let _ = DestroyWindow(hwnd);
                        if !spawn_job(parent, BgJob::Restore { zip, root, dir }, "正在恢复备份…") {
                            APP.with(|slot| {
                                slot.borrow_mut().status =
                                    Some(("已有后台任务在运行，请稍候".to_string(), false));
                            });
                            reload_active_dataset(parent);
                        }
                    } else if let RecycleItem::TrashDir { path, .. } = &item {
                        let (_dir, root) = APP.with(|slot| {
                            let app = slot.borrow();
                            let dir = app.data.dir.clone();
                            let root = dir.parent().unwrap_or(&dir).to_path_buf();
                            (dir, root)
                        });
                        let path = path.clone();
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        let dest = root.join(&name);
                        if dest.exists() {
                            APP.with(|slot| {
                                slot.borrow_mut().status =
                                    Some((format!("目标位置已存在同名项目：{name}"), false));
                            });
                        } else if let Err(e) = fs::rename(&path, &dest) {
                            APP.with(|slot| {
                                slot.borrow_mut().status =
                                    Some((format!("恢复失败：{e}"), false));
                            });
                        } else {
                            // 绝不切换到手工放入目录的数据根（会新建空库），只把目录移回原位。
                            APP.with(|slot| {
                                slot.borrow_mut().status = Some((
                                    format!("「{name}」已移回原位，请点「刷新数据」重新读取"),
                                    true,
                                ));
                            });
                        }
                        let _ = DestroyWindow(hwnd);
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            RECYCLE.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// ---- 照片包导出 ----

struct PhotoPackCtx {
    parent: HWND,
    list: HWND,
    font: HFONT,
    months: Vec<String>,
}

thread_local! {
    static PHOTO_PACK: RefCell<Option<PhotoPackCtx>> = const { RefCell::new(None) };
}

unsafe fn open_photo_export_dialog(parent: HWND) {
    if PHOTO_PACK.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let (photos_root, project_key) = APP.with(|slot| {
        let app = slot.borrow();
        (
            app.data.photos_root.clone(),
            app.data.project_key.clone(),
        )
    });
    let mut months: Vec<String> = Vec::new();
    let root = photos_root.join(safe_name(&project_key));
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with('.') {
                    months.push(name);
                }
            }
        }
    }
    months.sort();
    months.dedup();
    months.reverse();
    let Ok(instance) = GetModuleHandleW(None) else { return };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(parent, style, WS_EX_DLGMODALFRAME, 620.0, 540.0, base_scale, dpi);
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmPhotoPackDialog"),
        w!("导出照片包"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateWindowFont(scale);
    let sx = |v: f32| (v * scale) as i32;
    let hint = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("选择月份和照片类型后导出 zip；只传了照片、还没保存记录的月份也会出现在这里。"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(18.0),
        sx(14.0),
        sx(580.0),
        sx(36.0),
        dialog,
        None,
        instance,
        None,
    );
    let list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32 | WS_VSCROLL.0),
        sx(18.0),
        sx(56.0),
        sx(580.0),
        sx(290.0),
        dialog,
        HMENU(141),
        instance,
        None,
    );
    let kind_label = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("照片类型"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(18.0),
        sx(364.0),
        sx(90.0),
        sx(28.0),
        dialog,
        None,
        instance,
        None,
    );
    let kind_combo = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("COMBOBOX"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | CBS_DROPDOWNLIST as u32),
        sx(112.0),
        sx(360.0),
        sx(240.0),
        sx(200.0),
        dialog,
        HMENU(142),
        instance,
        None,
    );
    for label in ["全部照片（巡检记录 + 承租单位）", "仅巡检记录照片", "仅承租单位走访照片"] {
        let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(kind_combo, CB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    }
    let _ = SendMessageW(kind_combo, CB_SETCURSEL, WPARAM(0), LPARAM(0));
    let export = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("导出照片包"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32),
        sx(372.0),
        sx(420.0),
        sx(132.0),
        sx(38.0),
        dialog,
        HMENU(1),
        instance,
        None,
    );
    let close = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("关闭"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(514.0),
        sx(420.0),
        sx(84.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [hint, list, kind_label, kind_combo, export, close] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    for month in &months {
        let wide: Vec<u16> = month.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    }
    if months.is_empty() {
        let wide: Vec<u16> = "（还没有照片）".encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    } else {
        let _ = SendMessageW(list, LB_SETCURSEL, WPARAM(0), LPARAM(0));
    }
    PHOTO_PACK.with(|slot| {
        *slot.borrow_mut() = Some(PhotoPackCtx { parent, list, font, months });
    });
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(list);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn photo_pack_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 2 {
                let _ = DestroyWindow(hwnd);
            } else if id == 1 {
                let month = PHOTO_PACK.with(|slot| {
                    let borrow = slot.borrow();
                    let ctx = borrow.as_ref()?;
                    let sel = SendMessageW(ctx.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                    if sel < 0 {
                        return None;
                    }
                    ctx.months.get(sel as usize).cloned()
                });
                let Some(month) = month else {
                    return LRESULT(0);
                };
                let kind = {
                    let combo = GetDlgItem(hwnd, 142);
                    let index = if combo.0 != 0 {
                        SendMessageW(combo, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0
                    } else {
                        0
                    };
                    match index {
                        1 => "fire",
                        2 => "tenant",
                        _ => "all",
                    }
                };
                let (photos_root, project_key, project_name, buildings, tenants) = APP.with(|slot| {
                    let app = slot.borrow();
                    let buildings = app
                        .data
                        .buildings
                        .iter()
                        .map(|b| (b.id.clone(), b.name.clone()))
                        .collect::<Vec<_>>();
                    let tenants = app
                        .data
                        .tenant_names
                        .iter()
                        .filter_map(|name| {
                            app.data
                                .tenant_ids
                                .get(name)
                                .map(|id| (id.clone(), name.clone()))
                        })
                        .collect::<Vec<_>>();
                    (
                        app.data.photos_root.clone(),
                        app.data.project_key.clone(),
                        app.data.project_name.clone(),
                        buildings,
                        tenants,
                    )
                });
                // 大目录压缩放后台线程，先关对话框再用主窗统一消费结果，界面不会卡住。
                let parent = PHOTO_PACK.with(|slot| slot.borrow().as_ref().map(|ctx| ctx.parent));
                let Some(parent) = parent else {
                    return LRESULT(0);
                };
                let _ = DestroyWindow(hwnd);
                if !spawn_job(
                    parent,
                    BgJob::PhotoPack {
                        photos_root,
                        project_key,
                        project_name,
                        month,
                        kind,
                        buildings,
                        tenants,
                    },
                    "正在打包照片…",
                ) {
                    APP.with(|slot| {
                        slot.borrow_mut().status =
                            Some(("已有后台任务在运行，请稍候".to_string(), false));
                    });
                    let _ = InvalidateRect(parent, None, false);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PHOTO_PACK.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 照片包内主体目录名：同名主体（楼栋与承租单位撞名）附加短 ID，避免包内路径撞车丢文件。
fn photo_pack_folder(display: &str, owner: &str, owner_kind: &str, collides: bool) -> String {
    if !collides {
        return display.to_string();
    }
    let tail: String = owner
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if tail.is_empty() {
        format!("{display}（{owner_kind}）")
    } else {
        format!("{display}（{owner_kind}-{tail}）")
    }
}

/// 把某月照片按「月份/主体/文件」打包成 zip，写进 outputs/。
/// kind：all = 全部，fire = 仅巡检楼栋，tenant = 仅承租单位。
fn export_photo_pack(
    photos_root: &Path,
    project_key: &str,
    project_name: &str,
    month: &str,
    kind: &str,
    buildings: &[(String, String)],
    tenants: &[(String, String)],
) -> Result<PathBuf, String> {
    export_photo_pack_with_progress(
        photos_root,
        project_key,
        project_name,
        month,
        kind,
        buildings,
        tenants,
        &|_done, _total| {},
        &|| false,
    )
}

/// 照片包导出（带进度回调与取消检查）。
///
/// `progress(done, total)` 在每个文件写完后调用；`cancelled()` 返回 true 时尽快中止并删除临时包。
#[allow(clippy::too_many_arguments)]
fn export_photo_pack_with_progress(
    photos_root: &Path,
    project_key: &str,
    project_name: &str,
    month: &str,
    kind: &str,
    buildings: &[(String, String)],
    tenants: &[(String, String)],
    progress: &dyn Fn(usize, usize),
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    let out_dir = exe_dir().join("outputs");
    export_photo_pack_to_output(
        photos_root,
        project_key,
        project_name,
        month,
        kind,
        buildings,
        tenants,
        &out_dir,
        progress,
        cancelled,
    )
}

/// 与 `export_photo_pack_with_progress` 相同，但输出目录可注入（便于测试）。
#[allow(clippy::too_many_arguments)]
fn export_photo_pack_to_output(
    photos_root: &Path,
    project_key: &str,
    project_name: &str,
    month: &str,
    kind: &str,
    buildings: &[(String, String)],
    tenants: &[(String, String)],
    out_dir: &Path,
    progress: &dyn Fn(usize, usize),
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    let month_dir = photos_root
        .join(safe_name(project_key))
        .join(safe_name(month));
    if !month_dir.is_dir() {
        return Err(format!("{project_name} 的 {month} 没有照片目录"));
    }
    let kind_label = match kind {
        "fire" => "巡检",
        "tenant" => "承租",
        _ => "全部",
    };
    fs::create_dir_all(out_dir).map_err(|e| format!("创建输出目录失败：{e}"))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let zip_path = out_dir.join(format!(
        "{}_{}_照片包_{}_{}.zip",
        safe_name(project_name),
        safe_name(month),
        kind_label,
        stamp
    ));
    let tmp = zip_path.with_extension("zip.tmp");
    // 先扫一遍待打包文件，用于进度百分比；扫描本身也响应取消。
    let mut planned: Vec<(String, String, PathBuf)> = Vec::new();
    {
        let mut seen = std::collections::BTreeSet::new();
        let mut entries: Vec<_> = fs::read_dir(&month_dir)
            .map_err(|e| format!("读取照片目录失败：{e}"))?
            .flatten()
            .collect();
        entries.sort_by_key(|e| e.file_name());
        let mut owners: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries {
            if cancelled() {
                return Err("已取消".to_string());
            }
            if !entry.path().is_dir() {
                continue;
            }
            let owner = entry.file_name().to_string_lossy().to_string();
            if owner.starts_with('.') {
                continue;
            }
            let in_list = |list: &[(String, String)]| {
                list.iter().any(|(id, _)| safe_name(id) == owner)
            };
            if kind == "fire" && !in_list(buildings) {
                continue;
            }
            if kind == "tenant" && !in_list(tenants) {
                continue;
            }
            owners.push((owner, entry.path()));
        }
        // 同名主体（楼栋和承租单位撞名）必须放进不同文件夹，否则后写覆盖前写、文件静默丢失。
        let displays: Vec<String> = owners
            .iter()
            .map(|(owner, _)| {
                buildings
                    .iter()
                    .chain(tenants.iter())
                    .find(|(id, _)| safe_name(id) == *owner)
                    .map(|(_, name)| safe_name(name))
                    .unwrap_or_else(|| owner.clone())
            })
            .collect();
        let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for display in &displays {
            *counts.entry(display.as_str()).or_insert(0) += 1;
        }
        for ((owner, dir), display) in owners.iter().zip(displays.iter()) {
            let is_building = buildings.iter().any(|(id, _)| safe_name(id) == *owner);
            let folder = photo_pack_folder(
                display,
                owner,
                if is_building { "楼栋" } else { "单位" },
                counts.get(display.as_str()).copied().unwrap_or(0) > 1,
            );
            let mut files: Vec<_> = fs::read_dir(dir)
                .map_err(|e| format!("读取子目录失败：{e}"))?
                .flatten()
                .collect();
            files.sort_by_key(|f| f.file_name());
            for f in files {
                let p = f.path();
                if !p.is_file() {
                    continue;
                }
                let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                if name.starts_with('.') {
                    continue;
                }
                // 目录里可能有导入失败留下的 .tmp 等杂文件，只打包图片。
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !crate::gallery::is_supported_image_ext(&ext) {
                    continue;
                }
                let rel = format!("{}/{}/{}", safe_name(month), folder, name);
                if seen.insert(rel.clone()) {
                    planned.push((rel, owner.clone(), p));
                }
            }
        }
    }
    let total = planned.len();
    progress(0, total);
    let result = (|| -> Result<usize, String> {
        let file = fs::File::create(&tmp).map_err(|e| format!("创建压缩包失败：{e}"))?;
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let mut count = 0usize;
        for (rel, _owner, p) in &planned {
            if cancelled() {
                return Err("已取消".to_string());
            }
            zip.start_file(rel.clone(), options)
                .map_err(|e| format!("写压缩包失败：{e}"))?;
            let mut src = fs::File::open(p).map_err(|e| format!("读照片失败：{e}"))?;
            std::io::copy(&mut src, &mut zip).map_err(|e| format!("写压缩包失败：{e}"))?;
            count += 1;
            progress(count, total);
        }
        zip.finish().map_err(|e| format!("完成压缩包失败：{e}"))?;
        // 先 fsync 再 rename：断电时不会留下半个正式压缩包。
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&tmp)
            .map_err(|e| format!("落盘失败：{e}"))?;
        file.sync_all().map_err(|e| format!("落盘失败：{e}"))?;
        Ok(count)
    })();
    match result {
        Ok(0) => {
            let _ = fs::remove_file(&tmp);
            Err(format!("该月份没有可导出的{}照片", kind_label))
        }
        Ok(_) => {
            fs::rename(&tmp, &zip_path).map_err(|e| format!("落盘失败：{e}"))?;
            Ok(zip_path)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

// ---- 运行日志 ----

struct LogCtx {
    parent: HWND,
    list: HWND,
    view: HWND,
    font: HFONT,
    dates: Vec<String>,
}

thread_local! {
    static LOG_CTX: RefCell<Option<LogCtx>> = const { RefCell::new(None) };
}

unsafe fn open_log_dialog(parent: HWND) {
    if LOG_CTX.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let log_dir = logs_dir();
    let mut dates: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(&log_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".log") {
                dates.push(stem.to_string());
            }
        }
    }
    dates.sort();
    dates.reverse();
    let Ok(instance) = GetModuleHandleW(None) else { return };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(parent, style, WS_EX_DLGMODALFRAME, 780.0, 580.0, base_scale, dpi);
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmLogDialog"),
        w!("运行日志"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateWindowFont(scale);
    let sx = |v: f32| (v * scale) as i32;
    let hint = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("STATIC"),
        w!("按天记录保存、删除、导出、同步、更新等操作。选左侧日期查看内容。"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(16.0),
        sx(12.0),
        sx(740.0),
        sx(30.0),
        dialog,
        None,
        instance,
        None,
    );
    let list = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | LBS_NOTIFY as u32 | WS_VSCROLL.0),
        sx(16.0),
        sx(50.0),
        sx(180.0),
        sx(440.0),
        dialog,
        HMENU(151),
        instance,
        None,
    );
    let view = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_VSCROLL.0 | ES_MULTILINE as u32 | ES_READONLY as u32 | ES_AUTOVSCROLL as u32,
        ),
        sx(204.0),
        sx(50.0),
        sx(552.0),
        sx(440.0),
        dialog,
        HMENU(152),
        instance,
        None,
    );
    let open_dir_btn = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("打开日志目录"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(16.0),
        sx(504.0),
        sx(150.0),
        sx(38.0),
        dialog,
        HMENU(3),
        instance,
        None,
    );
    let close = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("BUTTON"),
        w!("关闭"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32),
        sx(648.0),
        sx(504.0),
        sx(108.0),
        sx(38.0),
        dialog,
        HMENU(2),
        instance,
        None,
    );
    for handle in [hint, list, view, open_dir_btn, close] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    for date in &dates {
        let wide: Vec<u16> = date.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    }
    if dates.is_empty() {
        let wide: Vec<u16> = "（暂无日志）".encode_utf16().chain(std::iter::once(0)).collect();
        let _ = SendMessageW(list, LB_ADDSTRING, WPARAM(0), LPARAM(wide.as_ptr() as isize));
    } else {
        let _ = SendMessageW(list, LB_SETCURSEL, WPARAM(0), LPARAM(0));
        let content = match fs::read_to_string(log_dir.join(format!("{}.log", dates[0]))) {
            Ok(c) => c,
            Err(e) => format!("读取失败：{e}"),
        };
        let _ = SetWindowTextW(view, &HSTRING::from(crlf(&content)));
    }
    LOG_CTX.with(|slot| {
        *slot.borrow_mut() = Some(LogCtx { parent, list, view, font, dates });
    });
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(list);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn log_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            let notify = ((wparam.0 >> 16) & 0xffff) as u16;
            if id == 151 && notify == LBN_SELCHANGE as u16 {
                let (date, log_dir) = LOG_CTX.with(|slot| {
                    let borrow = slot.borrow();
                    let Some(ctx) = borrow.as_ref() else {
                        return (None, PathBuf::new());
                    };
                    let sel = SendMessageW(ctx.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                    let date = if sel >= 0 {
                        ctx.dates.get(sel as usize).cloned()
                    } else {
                        None
                    };
                    let dir = logs_dir();
                    (date, dir)
                });
                if let Some(date) = date {
                    let content = match fs::read_to_string(log_dir.join(format!("{date}.log"))) {
                        Ok(c) => c,
                        Err(e) => format!("读取失败：{e}"),
                    };
                    LOG_CTX.with(|slot| {
                        if let Some(ctx) = slot.borrow().as_ref() {
                            let _ = SetWindowTextW(ctx.view, &HSTRING::from(crlf(&content)));
                        }
                    });
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            } else if id == 3 {
                let dir = logs_dir();
                let _ = fs::create_dir_all(&dir);
                let text = HSTRING::from(dir.to_string_lossy().to_string());
                let _ = ShellExecuteW(hwnd, w!("open"), &text, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            LOG_CTX.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 数据重载后清掉与旧数据绑定的筛选与勾选，和手动刷新保持一致。
fn clear_reload_filters(app: &mut App) {
    app.filter.clear();
    app.month_filter.clear();
    app.ledger_selected.clear();
    app.scroll = 0;
}

/// 重新加载当前项目数据并刷新界面状态。
unsafe fn reload_active_dataset(hwnd: HWND) {
    let dir = APP.with(|slot| slot.borrow().data.dir.clone());
    let fresh = Dataset::load(dir);
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        app.data = fresh;
        clear_reload_filters(&mut app);
        app.rows_cache = None;
        app.diag = None;
        app.status = Some((format!("当前项目：{}", app.data.project_name), true));
    });
    clear_search_box(hwnd);
    let _ = InvalidateRect(hwnd, None, false);
}

/// 项目菜单：切换项目 / 新建项目 / 项目信息。
unsafe fn open_project_menu(hwnd: HWND) {
    let projects = APP.with(|slot| slot.borrow().data.projects.clone());
    let current = APP.with(|slot| slot.borrow().data.project_key.clone());
    let Ok(menu) = CreatePopupMenu() else { return };
    for (i, (key, name)) in projects.iter().enumerate() {
        let flags = if key == &current { MF_STRING | MF_CHECKED } else { MF_STRING };
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = AppendMenuW(menu, flags, 2000 + i, PCWSTR(wide.as_ptr()));
    }
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let new_item: Vec<u16> = "＋ 新建项目…".encode_utf16().chain(std::iter::once(0)).collect();
    let _ = AppendMenuW(menu, MF_STRING, 2900, PCWSTR(new_item.as_ptr()));
    let info_item: Vec<u16> = "⚙ 项目信息与人员…".encode_utf16().chain(std::iter::once(0)).collect();
    let _ = AppendMenuW(menu, MF_STRING, 2901, PCWSTR(info_item.as_ptr()));
    let del_item: Vec<u16> = "🗑 删除当前项目…".encode_utf16().chain(std::iter::once(0)).collect();
    let _ = AppendMenuW(menu, MF_STRING, 2902, PCWSTR(del_item.as_ptr()));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None).0;
    let _ = DestroyMenu(menu);
    if cmd >= 2000 && cmd < 2900 {
        if let Some((key, _)) = projects.get((cmd - 2000) as usize).cloned() {
            if key != current {
                APP.with(|slot| {
                    let dir = slot.borrow().data.dir.clone();
                    drop(dir);
                });
                data::set_active_project(Some(key.clone()));
                reload_active_dataset(hwnd);
            }
        }
    } else if cmd == 2900 {
        open_new_project_dialog(hwnd);
    } else if cmd == 2901 {
        open_project_info_dialog(hwnd);
    } else if cmd == 2902 {
        let name = APP.with(|slot| slot.borrow().data.project_name.clone());
        let answer = message_box(
            hwnd,
            &HSTRING::from(format!(
                "确定删除当前项目「{name}」？\n\n删除只是标记删除（历史数据保留），可在「回收站」恢复。"
            )),
            w!("确认删除项目"),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        );
        if answer == IDYES {
            let result = APP.with(|slot| {
                let mut app = slot.borrow_mut();
                let key = app.data.project_key.clone();
                app.data.delete_project(&key).map(|_| ())
            });
            match result {
                Ok(()) => {
                    let next = APP.with(|slot| slot.borrow().data.projects.first().cloned());
                    if let Some((key, _)) = next {
                        data::set_active_project(Some(key));
                    }
                    reload_active_dataset(hwnd);
                }
                Err(e) => {
                    message_box(hwnd, &HSTRING::from(e), w!("删除失败"), MB_OK | MB_ICONERROR);
                }
            }
        }
    }
}

struct NewProjectCtx {
    parent: HWND,
    edit: HWND,
    font: HFONT,
}

thread_local! {
    static NEW_PROJECT: RefCell<Option<NewProjectCtx>> = const { RefCell::new(None) };
}

unsafe fn open_new_project_dialog(parent: HWND) {
    if NEW_PROJECT.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else { return };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(parent, style, WS_EX_DLGMODALFRAME, 480.0, 180.0, base_scale, dpi);
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmNewProjectDialog"),
        w!("新建项目"),
        style, x, y, w, h, parent, None, instance, None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateWindowFont(scale);
    let sx = |v: f32| (v * scale) as i32;
    let label = CreateWindowExW(
        WINDOW_EX_STYLE(0), w!("STATIC"), w!("新项目名称"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(20.0), sx(20.0), sx(110.0), sx(28.0), dialog, None, instance, None,
    );
    let edit = CreateWindowExW(
        WS_EX_CLIENTEDGE, w!("EDIT"), w!(""),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
        sx(132.0), sx(22.0), sx(328.0), sx(30.0), dialog, HMENU(91), instance, None,
    );
    let hint = CreateWindowExW(
        WINDOW_EX_STYLE(0), w!("STATIC"),
        w!("空项目：楼栋、承租单位、记录从零开始维护。"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(20.0), sx(62.0), sx(440.0), sx(24.0), dialog, None, instance, None,
    );
    let ok = CreateWindowExW(
        WINDOW_EX_STYLE(0), w!("BUTTON"), w!("创建"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32),
        sx(230.0), sx(112.0), sx(100.0), sx(38.0), dialog, HMENU(1), instance, None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0), w!("BUTTON"), w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(338.0), sx(112.0), sx(100.0), sx(38.0), dialog, HMENU(2), instance, None,
    );
    for hnd in [label, edit, hint, ok, cancel] {
        SendMessageW(hnd, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    NEW_PROJECT.with(|slot| *slot.borrow_mut() = Some(NewProjectCtx { parent, edit, font }));
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(edit);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn new_project_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let name = NEW_PROJECT.with(|slot| {
                    slot.borrow().as_ref().map(|c| read_text(c.edit)).unwrap_or_default()
                });
                let result = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    let dir = app.data.dir.clone();
                    let key = app.data.create_project(&name)?;
                    Ok::<(String, PathBuf), String>((key, dir))
                });
                match result {
                    Ok((key, _dir)) => {
                        data::set_active_project(Some(key));
                        reload_active_dataset(hwnd);
                        let _ = DestroyWindow(hwnd);
                    }
                    Err(e) => {
                        message_box(hwnd, &HSTRING::from(e), w!("创建失败"), MB_OK | MB_ICONERROR);
                    }
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => { let _ = DestroyWindow(hwnd); LRESULT(0) }
        WM_DESTROY => {
            NEW_PROJECT.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 项目信息：名称、维保单位、维保人员、技术负责人、整改人名单（人库）。
unsafe fn open_project_info_dialog(parent: HWND) {
    if PROJECT_INFO.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let (name0, unit0, people0, lead0, staff0) = APP.with(|slot| {
        let app = slot.borrow();
        (
            app.data.project_name.clone(),
            app.data.maint_unit.clone(),
            app.data.maint_people.clone(),
            app.data.tech_lead.clone(),
            app.data.staff.join("、"),
        )
    });
    let Ok(instance) = GetModuleHandleW(None) else { return };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(parent, style, WS_EX_DLGMODALFRAME, 640.0, 380.0, base_scale, dpi);
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmProjectInfoDialog"),
        w!("项目信息与人员"),
        style, x, y, w, h, parent, None, instance, None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateWindowFont(scale);
    let sx = |v: f32| (v * scale) as i32;
    let mk_label = |text: PCWSTR, top: f32| CreateWindowExW(
        WINDOW_EX_STYLE(0), w!("STATIC"), text,
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(20.0), sx(top), sx(110.0), sx(28.0), dialog, None, instance, None,
    );
    let mk_edit = |id: usize, top: f32, val: &str, hint: &str| {
        let e = CreateWindowExW(
            WS_EX_CLIENTEDGE, w!("EDIT"), w!(""),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
            sx(132.0), sx(top), sx(488.0), sx(30.0), dialog, HMENU(id as isize), instance, None,
        );
        let _ = SetWindowTextW(e, &HSTRING::from(val));
        set_edit_cue(e, hint);
        e
    };
    let l1 = mk_label(w!("项目名称"), 20.0);
    let l2 = mk_label(w!("维保单位"), 60.0);
    let l3 = mk_label(w!("维保人员"), 100.0);
    let l4 = mk_label(w!("项目负责人"), 140.0);
    let l5 = mk_label(w!("整改人名单"), 180.0);
    let e1 = mk_edit(111, 22.0, &name0, "");
    let e2 = mk_edit(112, 62.0, &unit0, "");
    let e3 = mk_edit(113, 102.0, &people0, "多个姓名用顿号分隔");
    let e4 = mk_edit(114, 142.0, &lead0, "");
    let e5 = mk_edit(115, 182.0, &staff0, "整改人候选名单，用顿号分隔");
    let hint = CreateWindowExW(
        WINDOW_EX_STYLE(0), w!("STATIC"),
        w!("提示：整改人名单用于台账销号选人；维保人员与负责人会写入报告封面。"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | 0x0200),
        sx(132.0), sx(222.0), sx(488.0), sx(44.0), dialog, None, instance, None,
    );
    let save = CreateWindowExW(
        WINDOW_EX_STYLE(0), w!("BUTTON"), w!("保存"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32),
        sx(388.0), sx(290.0), sx(110.0), sx(38.0), dialog, HMENU(1), instance, None,
    );
    let cancel = CreateWindowExW(
        WINDOW_EX_STYLE(0), w!("BUTTON"), w!("取消"),
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
        sx(506.0), sx(290.0), sx(110.0), sx(38.0), dialog, HMENU(2), instance, None,
    );
    for hnd in [l1, l2, l3, l4, l5, e1, e2, e3, e4, e5, hint, save, cancel] {
        SendMessageW(hnd, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    PROJECT_INFO.with(|slot| *slot.borrow_mut() = Some(ProjectInfoCtx { parent, e1, e2, e3, e4, e5, font }));
    style_dialog_controls(dialog);
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(e1);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

struct ProjectInfoCtx {
    parent: HWND,
    e1: HWND, e2: HWND, e3: HWND, e4: HWND, e5: HWND,
    font: HFONT,
}

thread_local! {
    static PROJECT_INFO: RefCell<Option<ProjectInfoCtx>> = const { RefCell::new(None) };
}

unsafe extern "system" fn project_info_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let values = PROJECT_INFO.with(|slot| {
                    slot.borrow().as_ref().map(|c| {
                        (read_text(c.e1), read_text(c.e2), read_text(c.e3), read_text(c.e4), read_text(c.e5))
                    })
                });
                let Some((name, unit, people, lead, staff)) = values else { return LRESULT(0) };
                let result = APP.with(|slot| slot.borrow_mut().data.save_project_info(&name, &unit, &people, &lead, &staff));
                match result {
                    Ok(()) => {
                        let parent = GetParent(hwnd);
                        let _ = DestroyWindow(hwnd);
                        // 项目改名后楼栋行里保存的旧项目名要重新载入，不能只更新 project_name。
                        reload_active_dataset(parent);
                        APP.with(|slot| {
                            let mut app = slot.borrow_mut();
                            app.rows_cache = None;
                            app.diag = None;
                            app.status = Some(("项目信息已保存".to_string(), true));
                        });
                    }
                    Err(e) => {
                        message_box(hwnd, &HSTRING::from(e), w!("保存失败"), MB_OK | MB_ICONERROR);
                    }
                }
            } else if id == 2 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => { let _ = DestroyWindow(hwnd); LRESULT(0) }
        WM_DESTROY => {
            PROJECT_INFO.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn open_month_menu(hwnd: HWND) {
    let page = APP.with(|slot| slot.borrow().page);
    let options = APP.with(|slot| month_options(&slot.borrow().data, page));
    let current = APP.with(|slot| slot.borrow().month_filter.clone());
    let Ok(menu) = CreatePopupMenu() else { return };
    let wide: Vec<u16> = "全部月份".encode_utf16().chain(std::iter::once(0)).collect();
    let _ = AppendMenuW(menu, MF_STRING, 1, PCWSTR(wide.as_ptr()));
    for (index, month) in options.iter().enumerate() {
        let wide: Vec<u16> = month.encode_utf16().chain(std::iter::once(0)).collect();
        let flags = if current == *month { MF_STRING | MF_CHECKED } else { MF_STRING };
        let _ = AppendMenuW(menu, flags, index + 2, PCWSTR(wide.as_ptr()));
    }
    let (cw, _) = client_size(hwnd);
    let Some((rx, ry, _rw, rh)) = month_combo_rect(cw, page) else {
        let _ = DestroyMenu(menu);
        return;
    };
    // 按钮坐标是逻辑单位，菜单入口是屏幕像素：乘 DPI×界面缩放，不能用反向的 dpi_scale。
    let scale = ui_scale(GetDpiForWindow(hwnd) as f32, ZOOM_PCT.load(Ordering::Relaxed));
    let mut pt = POINT {
        x: (rx * scale) as i32,
        y: ((ry + rh + 4.0) * scale) as i32,
    };
    let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt);
    let _ = SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
    let _ = DestroyMenu(menu);
    if cmd.0 > 0 {
        let month = if cmd.0 == 1 {
            String::new()
        } else {
            options.get((cmd.0 - 2) as usize).cloned().unwrap_or_default()
        };
        APP.with(|slot| {
            let mut app = slot.borrow_mut();
            app.month_filter = month;
            app.rows_cache = None;
            app.scroll = 0;
            app.ledger_selected.clear();
        });
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn status_should_announce(before: Option<&String>, after: Option<&String>) -> bool {
    match after {
        Some(after) => before != Some(after),
        None => false,
    }
}

/// 点击/键盘激活后如果产生了新的状态提示，刷新读屏快照并播报一次。
fn on_click(hwnd: HWND, x: f32, y: f32) {
    let before = APP.with(|slot| slot.borrow().status.as_ref().map(|(msg, _)| msg.clone()));
    on_click_inner(hwnd, x, y);
    let after = APP.with(|slot| slot.borrow().status.as_ref().map(|(msg, _)| msg.clone()));
    if status_should_announce(before.as_ref(), after.as_ref()) {
        refresh_a11y_snapshot(hwnd);
        a11y::notify_alert();
    }
}

fn on_click_inner(hwnd: HWND, x: f32, y: f32) {
    let toast_clicked = APP.with(|slot| {
        let mut app = slot.borrow_mut();
        if app.busy.is_some() {
            return false;
        }
        let Some((msg, _)) = app.status.clone() else {
            return false;
        };
        let (cw, ch) = client_size(hwnd);
        let x0 = SIDEBAR_W + PAD;
        let content_w = cw - x0 - PAD;
        if in_rect(x, y, toast_rect(ch, x0, content_w, &msg, false)) {
            app.status = None;
            app.status_seen = None;
            app.status_deadline = None;
            return true;
        }
        false
    });
    if toast_clicked {
        unsafe {
            let _ = KillTimer(hwnd, 1);
            let _ = InvalidateRect(hwnd, None, false);
        }
        return;
    }
    let ignore_click = APP.with(|slot| {
        let app = slot.borrow();
        let (cw, _) = client_size(hwnd);
        if !matches!(app.page, Page::Inspections | Page::Tenants) {
            return false;
        }
        ignore_button_rect(cw, app.page).is_some_and(|r| in_rect(x, y, r))
    });
    if ignore_click {
        unsafe { open_ignore_dialog(hwnd); }
        return;
    }
    let month_click = APP.with(|slot| {
        let app = slot.borrow();
        let (cw, _) = client_size(hwnd);
        month_rect_hit(&app, cw, x, y)
    });
    if month_click {
        unsafe { open_month_menu(hwnd); }
        return;
    }
    let mut changed = false;
    let mut clear_search = false;
    let mut search_click = false;
    let mut export_job: Option<(ExportKind, &'static str)> = None;
    let mut inspection_sections_request = false;
    let mut pending_ledger_export: Option<(ExportKind, &'static str)> = None;
    let mut ledger_scope_filter: Option<(String, String)> = None;
    /// 承租/巡检报告需要先选月份：(导出类型, 提示文案, 是否承租)。
    let mut month_export_request: Option<(ExportKind, &'static str, bool)> = None;
    let mut export_month_override: Option<String> = None;
    let mut backup_job = false;
    let mut refresh_job = false;
    let mut restore_zip: Option<PathBuf> = None;
    let mut edit_request: Option<(String, String, String, String, bool)> = None;
    let _ = &edit_request;
    let mut manual_request = false;
    let mut quarantine_request = false;
    let mut conflict_request = false;
    let mut inspection_request = false;
    let mut building_new_request = false;
    let mut project_info_request = false;
    let mut tenant_manage_request = false;
    let mut building_edit_request: Option<String> = None;
    let mut library_edit_request: Option<Option<usize>> = None;
    let mut library_reset_request = false;
    let mut note_library_request = false;
    let mut rule_view_request = false;
    let mut qr_request = false;
    let mut ledger_batch_request = false;
    let mut ledger_close_request = false;
    let mut ledger_view_request: Option<String> = None;
    let mut project_menu_request = false;
    let mut recycle_request = false;
    let mut photo_export_request = false;
    let mut log_request = false;
    let mut tenant_request = false;
    let mut tenant_edit_request: Option<(
        String,
        String,
        String,
        String,
        String,
        String,
        bool,
    )> = None;
    let mut tenant_new_request: Option<(String, String)> = None;
    let mut inspection_edit_request: Option<(String, String, String, bool, Option<PathBuf>)> = None;
    let mut open_dir: Option<PathBuf> = None;
    let mut theme_request: Option<ThemeMode> = None;
    let mut sync_request = false;
    let mut update_request = false;
    let mut online_request = false;
    let mut checkup_request = false;
    let mut backup_saveas_request = false;
    APP.with(|slot| {
        let mut app = slot.borrow_mut();
        let (cw_all, ch_all) = client_size(hwnd);
        let search_clicked = search_rect(cw_all, app.page).is_some_and(|r| in_rect(x, y, r));
        if search_clicked {
            search_click = true;
            changed = true;
        } else if let Some(scroll) =
            scrollbar_click_scroll(app.page, x, y, cw_all, ch_all, app.scroll_max)
        {
            app.scroll = scroll;
            app.hover_row = None;
            app.hover_btn = None;
            changed = true;
        } else if x < SIDEBAR_W {
            if show_project_qr(&app.data)
                && qr_button_rect(ch_all).is_some_and(|r| in_rect(x, y, r))
            {
                qr_request = true;
            }
            for (index, (_, page)) in NAV.iter().enumerate() {
                if in_rect(x, y, nav_rect(index)) {
                    if app.page != *page {
                        app.page = *page;
                        app.scroll = 0;
                        app.status = None;
                        app.hover_row = None;
                        app.hover_btn = None;
                        app.rows_cache = None;
                        app.diag = None;
                        app.filter.clear();
                        app.month_filter.clear();
                        app.ledger_selected.clear();
                        clear_search = true;
                        changed = true;
                    }
                    break;
                }
            }
            if in_rect(x, y, settings_rect()) && app.page != Page::Settings {
                app.page = Page::Settings;
                app.scroll = 0;
                app.status = None;
                app.hover_row = None;
                app.hover_btn = None;
                app.rows_cache = None;
                app.diag = None;
                app.filter.clear();
                app.ledger_selected.clear();
                clear_search = true;
                changed = true;
            }
        } else if app.page == Page::Dashboard {
            let cw = client_size(hwnd).0;
            if project_chip_rect(cw).is_some_and(|r| in_rect(x, y, r)) {
                project_menu_request = true;
            } else if app.busy.is_none() && primary_button_rect(Page::Dashboard, cw).is_some_and(|r| in_rect(x, y, r)) {
                refresh_job = true;
            } else if y >= table_body_top(Page::Dashboard)
                && y < client_size(hwnd).1 - 46.0
                && table_row_hit_x(x, cw)
            {
                let index = ((y - table_body_top(Page::Dashboard) + app.scroll as f32) / ROW_H) as usize;
                let rows = monthly_stats(&app.data);
                if let Some((month, stat)) = rows.iter().rev().nth(index).map(|m| (m.month.clone(), m.clone())) {
                    let _ = stat;
                    app.page = Page::Inspections;
                    app.month_filter = month;
                    app.filter.clear();
                    app.scroll = 0;
                    app.status = None;
                    app.hover_row = None;
                    app.hover_btn = None;
                    app.rows_cache = None;
                    clear_search = true;
                    changed = true;
                }
            }
        } else if app.page == Page::Buildings {
            let cw = client_size(hwnd).0;
            if primary_button_rect(Page::Buildings, cw).is_some_and(|r| in_rect(x, y, r)) {
                building_new_request = true;
            } else if project_info_rect(cw).is_some_and(|r| in_rect(x, y, r)) {
                project_info_request = true;
            } else if tenant_manage_rect(cw).is_some_and(|r| in_rect(x, y, r)) {
                tenant_manage_request = true;
            } else if y >= TABLE_BODY_TOP
                && y < client_size(hwnd).1 - 46.0
                && table_row_hit_x(x, cw)
            {
                let index = ((y - TABLE_BODY_TOP + app.scroll as f32) / ROW_H) as usize;
                let rows = building_rows(&app.data);
                if let Some(_row) = rows.get(index) {
                    let names: Vec<String> = app.data.buildings.iter().map(|b| b.name.clone()).collect();
                    if let Some(name) = names.get(index) {
                        building_edit_request = Some(name.clone());
                    }
                }
            }
        } else if app.page == Page::Inspections {
            let cw = client_size(hwnd).0;
            if primary_button_rect(Page::Inspections, cw).is_some_and(|r| in_rect(x, y, r)) {
                inspection_request = true;
            } else if y >= TABLE_BODY_TOP
                && y < client_size(hwnd).1 - 46.0
                && table_row_hit_x(x, cw)
            {
                let index = ((y - TABLE_BODY_TOP + app.scroll as f32) / ROW_H) as usize;
                let rows = filter_inspections(&app.data, &app.filter, &app.month_filter);
                if let Some(row) = rows.get(index) {
                    let dir = app.data.inspection_photo_dir(row);
                    let photo_dir = if dir.is_dir() { Some(dir) } else { None };
                    inspection_edit_request = Some((
                        row.id.clone(),
                        row.date.clone(),
                        row.handling.clone(),
                        row.custom,
                        photo_dir,
                    ));
                }
            }
        } else if app.page == Page::Tenants {
            let cw = client_size(hwnd).0;
            if primary_button_rect(Page::Tenants, cw).is_some_and(|r| in_rect(x, y, r)) {
                tenant_request = true;
            } else if y >= TABLE_BODY_TOP
                && y < client_size(hwnd).1 - 46.0
                && table_row_hit_x(x, cw)
            {
                let index = ((y - TABLE_BODY_TOP + app.scroll as f32) / ROW_H) as usize;
                let rows = tenant_list_filtered(&app.data, &app.filter, &app.month_filter);
                if let Some(row) = rows.get(index) {
                    if let Some(id) = &row.visit_id {
                        tenant_edit_request = Some((
                            id.clone(),
                            row.tenant.clone(),
                            row.month.clone(),
                            row.date.clone(),
                            row.status.clone(),
                            row.advice.clone(),
                            row.custom,
                        ));
                    } else {
                        tenant_new_request = Some((row.tenant.clone(), row.month.clone()));
                    }
                }
            }
        } else if app.page == Page::Library {
            let cw = client_size(hwnd).0;
            if in_rect(x, y, library_tool_rect(0, cw)) {
                library_reset_request = true;
            } else if in_rect(x, y, library_tool_rect(1, cw)) {
                note_library_request = true;
            } else if in_rect(x, y, library_tool_rect(2, cw)) {
                rule_view_request = true;
            } else if primary_button_rect(Page::Library, cw).is_some_and(|r| in_rect(x, y, r)) {
                library_edit_request = Some(None);
            } else if y >= TABLE_BODY_TOP
                && y < client_size(hwnd).1 - 46.0
                && table_row_hit_x(x, cw)
            {
                let index = ((y - TABLE_BODY_TOP + app.scroll as f32) / ROW_H) as usize;
                if index < app.data.problem_library.len() {
                    library_edit_request = Some(Some(index));
                }
            }
        } else if app.page == Page::Ledger {
            let cw = client_size(hwnd).0;
            if primary_button_rect(Page::Ledger, cw).is_some_and(|r| in_rect(x, y, r)) {
                manual_request = true;
            } else if in_rect(x, y, ledger_close_rect(cw)) {
                ledger_close_request = true;
            } else if in_rect(x, y, ledger_batch_rect(cw)) {
                ledger_batch_request = true;
            } else if in_rect(x, y, quarantine_button_rect(cw))
                && !app.data.quarantine_rows.is_empty()
            {
                quarantine_request = true;
            }
            let body_top = TABLE_BODY_TOP;
            if y >= body_top
                && y < client_size(hwnd).1 - 46.0
                && table_row_hit_x(x, cw)
            {
                let index = ((y - body_top + app.scroll as f32) / ROW_H) as usize;
                let picked: Option<(String, String, String, String, bool)> = {
                    let rows = filter_ledger(&app.data, &app.filter, &app.month_filter);
                    rows.get(index).map(|row| {
                        (
                            row.source_key.clone(),
                            row.remark.clone(),
                            row.repairer.clone(),
                            row.close_date.clone(),
                            row.source_kind == data::LedgerSource::Manual,
                        )
                    })
                };
                if let Some(row_tuple) = picked {
                    let ctrl = unsafe { GetKeyState(0x11) } < 0;
                    if ctrl {
                        let key = row_tuple.0.clone();
                        if let Some(pos) = app.ledger_selected.iter().position(|k| k == &key) {
                            app.ledger_selected.remove(pos);
                        } else {
                            app.ledger_selected.push(key);
                        }
                        app.status = if app.ledger_selected.is_empty() {
                            None
                        } else {
                            Some((
                                format!(
                                    "已选择 {} 条，可点「批量销号」或「批量删除」（按住 Ctrl 再点可取消）",
                                    app.ledger_selected.len()
                                ),
                                true,
                            ))
                        };
                        changed = true;
                    } else {
                        ledger_view_request = Some(row_tuple.0.clone());
                        let _ = row_tuple;
                    }
                }
            }
        } else if app.page == Page::Reports {
            let cw = client_size(hwnd).0;
            let x0 = SIDEBAR_W + PAD;
            let content_w = cw - x0 - PAD;
            let sy = y + app.scroll as f32;
            if app.busy.is_none() {
                if in_rect(x, y, tools_button_rect(0, x0, content_w)) {
                    recycle_request = true;
                } else if in_rect(x, y, tools_button_rect(1, x0, content_w)) {
                    photo_export_request = true;
                } else if in_rect(x, y, tools_button_rect(2, x0, content_w)) {
                    log_request = true;
                }
            }
            if app.busy.is_none() && y >= 96.0 {
                let export_blocked = app.data.error.is_some();
                let hit_any_export = (0..8).any(|i| in_rect(x, sy, report_button_rect(i, x0, content_w)));
                if export_blocked && hit_any_export {
                    app.status = Some(("数据未加载，无法导出；请先修复数据文件或恢复备份".to_string(), false));
                    changed = true;
                } else if !export_blocked {
                    // 顺序必须与 draw_reports 的卡片一致：
                    // Excel 台账 / 巡检记录 Word / 承租单位走访报告 /
                    // 承租台账 Word / 承租台账 Excel / 台账 CSV /
                    // 巡检 CSV / Word 台账
                    if in_rect(x, sy, report_button_rect(0, x0, content_w)) {
                        pending_ledger_export = Some((ExportKind::LedgerXlsx6, "正在导出 Excel 台账…"));
                    }
                    if in_rect(x, sy, report_button_rect(1, x0, content_w)) {
                        inspection_sections_request = true;
                    }
                    if in_rect(x, sy, report_button_rect(2, x0, content_w)) {
                        month_export_request = Some((
                            ExportKind::TenantReportWord,
                            "正在导出承租单位走访报告…",
                            true,
                        ));
                    }
                    if in_rect(x, sy, report_button_rect(3, x0, content_w)) {
                        month_export_request = Some((
                            ExportKind::TenantLedgerWord,
                            "正在导出承租隐患台账 Word…",
                            true,
                        ));
                    }
                    if in_rect(x, sy, report_button_rect(4, x0, content_w)) {
                        month_export_request = Some((
                            ExportKind::TenantLedgerXlsx,
                            "正在导出承租隐患台账 Excel…",
                            true,
                        ));
                    }
                    if in_rect(x, sy, report_button_rect(5, x0, content_w)) {
                        pending_ledger_export = Some((ExportKind::LedgerCsv, "正在导出隐患台账 CSV…"));
                    }
                    if in_rect(x, sy, report_button_rect(6, x0, content_w)) {
                        export_job = Some((ExportKind::InspectionsCsv, "正在导出巡检记录 CSV…"));
                    }
                    if in_rect(x, sy, report_button_rect(7, x0, content_w)) {
                        pending_ledger_export = Some((ExportKind::LedgerWord, "正在导出 Word 台账…"));
                    }
                }
                if in_rect(x, sy, backup_button_rect(1, x0, content_w)) {
                    match backup_saveas_gate(app.busy.is_some()) {
                        Ok(()) => backup_job = true,
                        Err(msg) => {
                            app.status = Some((msg.to_string(), false));
                            changed = true;
                        }
                    }
                }
                if in_rect(x, sy, backup_button_rect(0, x0, content_w)) {
                    match latest_backup() {
                        Some(zip) => {
                            restore_zip = Some(zip);
                        }
                        None => {
                            app.status = Some(("backups/ 里还没有备份".to_string(), false));
                            changed = true;
                        }
                    }
                }
                if in_rect(x, sy, outputs_button_rect(x0, content_w)) {
                    open_dir = Some(exe_dir().join("outputs"));
                }
            }
        } else if app.page == Page::Settings {
            let cw = client_size(hwnd).0;
            let x0 = SIDEBAR_W + PAD;
            let content_w = cw - x0 - PAD;
            let sy = y + app.scroll as f32;
            if in_rect(x, y, sync_button_rect(x0, content_w)) {
                if app.busy.is_some() {
                    app.status = Some(("后台任务进行中，等它完成后再同步".to_string(), false));
                    changed = true;
                } else {
                    sync_request = true;
                }
            } else if y < 96.0 {
                // 标题区只允许命中同步按钮，滚动内容在裁剪区外不响应
            } else if in_rect(x, sy, theme_button_rect(0, x0, content_w)) {
                theme_request = Some(ThemeMode::System);
            } else if in_rect(x, sy, theme_button_rect(1, x0, content_w)) {
                theme_request = Some(ThemeMode::Light);
            } else if in_rect(x, sy, theme_button_rect(2, x0, content_w)) {
                theme_request = Some(ThemeMode::Dark);
            } else if in_rect(x, sy, settings_button_rect(0, x0, content_w)) {
                if app.busy.is_none() {
                    open_dir = Some(app.data.dir.clone());
                }
            } else if in_rect(x, sy, settings_button_rect(1, x0, content_w)) {
                if app.busy.is_none() {
                    open_dir = Some(exe_dir().join("outputs"));
                }
            } else if in_rect(x, sy, settings_button_rect(2, x0, content_w)) {
                if app.busy.is_none() {
                    open_dir = Some(exe_dir().join("backups"));
                }
            } else if in_rect(x, sy, update_button_rect(x0, content_w)) {
                if app.busy.is_some() {
                    app.status = Some(("后台任务进行中，等它完成后再安装更新".to_string(), false));
                    changed = true;
                } else {
                    update_request = true;
                }
            } else if in_rect(x, sy, online_update_button_rect(x0, content_w)) {
                if app.busy.is_some() {
                    app.status = Some(("后台任务进行中，等它完成后再检查更新".to_string(), false));
                    changed = true;
                } else {
                    online_request = true;
                }
            } else if in_rect(x, sy, extra_button_rect(0, x0, content_w)) {
                if app.busy.is_some() {
                    app.status = Some(("后台任务进行中，等它完成后再体检".to_string(), false));
                    changed = true;
                } else {
                    checkup_request = true;
                }
            } else if in_rect(x, sy, extra_button_rect(1, x0, content_w)) {
                match backup_saveas_gate(app.busy.is_some()) {
                    Ok(()) => backup_saveas_request = true,
                    Err(msg) => {
                        app.status = Some((msg.to_string(), false));
                        changed = true;
                    }
                }
            } else if in_rect(x, sy, extra_button_rect(2, x0, content_w)) {
                conflict_request = true;
            }
        }
    });
    if clear_search {
        clear_search_box(hwnd);
    }
    if search_click {
        unsafe {
            SEARCH.with(|slot| {
                if let Some(search) = *slot.borrow() {
                    let _ = SetFocus(search);
                    let _ = SendMessageW(search, EM_SETSEL, WPARAM(0), LPARAM(-1));
                }
            });
        }
        changed = true;
    }
    if inspection_sections_request {
        let months = APP.with(|slot| month_options(&slot.borrow().data, Page::Inspections));
        let month = if months.is_empty() {
            APP.with(|slot| {
                slot.borrow_mut().status =
                    Some(("还没有可导出的巡检记录".to_string(), false));
            });
            changed = true;
            None
        } else if months.len() == 1 {
            Some(months[0].clone())
        } else {
            unsafe { choose_from_list(hwnd, "选择巡检月份", &months) }
        };
        if let Some(month) = month {
            let options: Vec<String> = vec![
                "全套（汇总 + 总览 + 明细 + 照片）".to_string(),
                "仅汇总（汇总 + 总览）".to_string(),
                "仅明细（明细 + 照片）".to_string(),
            ];
            let choice = unsafe { choose_from_list(hwnd, "巡检记录 Word 导出范围", &options) };
            if let Some(choice) = choice {
                let (kind, label) = if choice.starts_with("仅汇总") {
                    (ExportKind::InspectionWordSummary, "正在导出巡检记录 Word（仅汇总）…")
                } else if choice.starts_with("仅明细") {
                    (ExportKind::InspectionWordDetail, "正在导出巡检记录 Word（仅明细）…")
                } else {
                    (ExportKind::InspectionWord, "正在导出巡检记录 Word…")
                };
                export_month_override = Some(month);
                export_job = Some((kind, label));
            }
        }
    }
    if let Some((kind, label, tenant)) = month_export_request.take() {
        let months = APP.with(|slot| {
            month_options(
                &slot.borrow().data,
                if tenant { Page::Tenants } else { Page::Inspections },
            )
        });
        if months.is_empty() {
            APP.with(|slot| {
                slot.borrow_mut().status = Some((
                    if tenant {
                        "还没有可导出的承租单位走访记录".to_string()
                    } else {
                        "还没有可导出的巡检记录".to_string()
                    },
                    false,
                ));
            });
            changed = true;
        } else {
            let month = if months.len() == 1 {
                Some(months[0].clone())
            } else {
                unsafe {
                    choose_from_list(
                        hwnd,
                        if tenant { "选择承租单位走访月份" } else { "选择巡检月份" },
                        &months,
                    )
                }
            };
            if let Some(month) = month {
                export_month_override = Some(month);
                export_job = Some((kind, label));
            }
        }
    }
    if let Some((kind, label)) = pending_ledger_export.take() {
        let (filter, month) = APP.with(|slot| {
            let app = slot.borrow();
            (app.filter.clone(), app.month_filter.clone())
        });
        if filter.trim().is_empty() && month.is_empty() {
            export_job = Some((kind, label));
        } else {
            let options: Vec<String> = vec![
                "全部台账（不受当前筛选影响）".to_string(),
                format!(
                    "仅当前筛选（月份：{}，搜索：{}）",
                    if month.is_empty() { "全部" } else { month.as_str() },
                    if filter.trim().is_empty() { "无" } else { filter.trim() }
                ),
            ];
            match unsafe { choose_from_list(hwnd, "台账导出范围", &options) } {
                None => {}
                Some(choice) if choice.starts_with("仅当前") => {
                    let mut probe = APP.with(|slot| export_snapshot(&slot.borrow().data));
                    retain_ledger_export_scope(&mut probe, &filter, &month);
                    if probe.ledger.is_empty() {
                        APP.with(|slot| {
                            slot.borrow_mut().status =
                                Some(("当前筛选没有可导出的台账行".to_string(), false));
                        });
                        changed = true;
                    } else {
                        ledger_scope_filter = Some((filter, month));
                        export_job = Some((kind, label));
                    }
                }
                Some(_) => {
                    export_job = Some((kind, label));
                }
            }
        }
    }
    if let Some((kind, label)) = export_job {
        let mut snapshot = APP.with(|slot| export_snapshot(&slot.borrow().data));
        if let Some(month) = export_month_override.take() {
            snapshot.month = month;
        }
        if let Some((filter, month)) = ledger_scope_filter.take() {
            retain_ledger_export_scope(&mut snapshot, &filter, &month);
        }
        if !spawn_job(hwnd, BgJob::Export(kind, snapshot), label) {
            APP.with(|slot| {
                slot.borrow_mut().status =
                    Some(("已有后台任务在运行，请稍候".to_string(), false));
            });
            changed = true;
        }
    }
    if backup_job {
        let (db_path, data_dir) = APP.with(|slot| {
            let app = slot.borrow();
            let dir = app.data.dir.clone();
            let root = dir.parent().unwrap_or(&dir).to_path_buf();
            (root.join("itm.db"), dir)
        });
        if !spawn_job(hwnd, BgJob::Backup { db_path, data_dir }, "正在备份数据…") {
            APP.with(|slot| {
                slot.borrow_mut().status =
                    Some(("已有后台任务在运行，请稍候".to_string(), false));
            });
            changed = true;
        }
    }
    if refresh_job {
        let dir = APP.with(|slot| slot.borrow().data.dir.clone());
        if !spawn_job(hwnd, BgJob::Refresh { dir }, "正在刷新数据…") {
            APP.with(|slot| {
                slot.borrow_mut().status =
                    Some(("已有后台任务在运行，请稍候".to_string(), false));
            });
            changed = true;
        }
    }
    let block_reason = restore_block_reason();
    if block_reason.is_some() && restore_zip.is_some() {
        APP.with(|slot| {
            slot.borrow_mut().status =
                Some((block_reason.unwrap_or("").to_string(), false));
        });
        changed = true;
    }
    let restore_blocked = block_reason.is_some();
    if let Some(zip) = restore_zip.filter(|_| !restore_blocked) {
        let name = zip
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let answer = unsafe {
            message_box(
                hwnd,
                &HSTRING::from(restore_confirm_message(&name)),
                w!("确认恢复"),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            )
        };
        if answer == IDYES {
            note("restore begin");
            let (dir, root) = APP.with(|slot| {
                let mut app = slot.borrow_mut();
                let dir = app.data.dir.clone();
                let root = dir.parent().unwrap_or(&dir).to_path_buf();
                app.data.store = None;
                (dir, root)
            });
            if !spawn_job(
                hwnd,
                BgJob::Restore { zip, root, dir: dir.clone() },
                "正在恢复备份…",
            ) {
                APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    app.data = Dataset::load(dir);
                    app.status = Some(("已有后台任务在运行，请稍候".to_string(), false));
                });
                changed = true;
            }
        }
    }
    if manual_request {
        unsafe {
            open_manual_dialog(hwnd);
        }
    }
    if quarantine_request {
        unsafe {
            open_quarantine_dialog(hwnd);
        }
    }
    if conflict_request {
        unsafe {
            open_conflict_dialog(hwnd);
        }
    }
    if sync_request {
        unsafe {
            open_sync_dialog(hwnd);
        }
    }
    if let Some(mode) = theme_request {
        APP.with(|slot| {
            let mut app = slot.borrow_mut();
            app.theme_mode = mode;
            app.hover_row = None;
            app.hover_btn = None;
        });
        set_palette(mode);
        unsafe {
            apply_frame_style(hwnd);
            broadcast_theme();
            save_state(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
            SEARCH.with(|slot| {
                if let Some(search) = *slot.borrow() {
                    let _ = InvalidateRect(search, None, true);
                }
            });
        }
        changed = true;
    }
    if let Some(dir) = open_dir {
        if let Err(e) = fs::create_dir_all(&dir) {
            APP.with(|slot| {
                let mut app = slot.borrow_mut();
                app.status = Some((format!("创建目录失败：{e}"), false));
            });
            changed = true;
        } else {
            unsafe {
                let path = HSTRING::from(dir.to_string_lossy().to_string());
                let r = ShellExecuteW(hwnd, w!("open"), &path, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
                if r.0 as isize <= 32 {
                    let _ = message_box(hwnd, &HSTRING::from("打开文件夹失败"), w!("错误"), MB_OK | MB_ICONERROR);
                }
            }
        }
    }
    if building_new_request {
        unsafe {
            open_building_dialog(hwnd, None);
        }
    }
    if let Some(name) = building_edit_request {
        unsafe {
            open_building_dialog(hwnd, Some(name));
        }
    }
    if tenant_manage_request {
        unsafe {
            open_tenant_manage_dialog(hwnd);
        }
    }
    if project_info_request {
        unsafe {
            open_project_info_dialog(hwnd);
        }
    }
    if let Some(index) = library_edit_request {
        unsafe {
            open_library_phrase_dialog(hwnd, index);
        }
    }
    if library_reset_request {
        let answer = unsafe {
            message_box(
                hwnd,
                w!("恢复内置短语库？本机对短语库的增删改将被覆盖，恢复为导入的内置词表。"),
                w!("恢复内置"),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            )
        };
        if answer == IDYES {
            let result = APP.with(|slot| {
                let mut app = slot.borrow_mut();
                let r = app.data.reset_problem_library();
                match &r {
                    Ok(()) => {
                        app.rows_cache = None;
                        app.status = Some(("已恢复内置短语库".to_string(), true));
                    }
                    Err(e) => app.status = Some((format!("恢复失败：{e}"), false)),
                }
                r
            });
            if result.is_ok() {
                op_log("恢复内置短语库");
            }
            changed = true;
        }
    }
    if note_library_request {
        unsafe {
            open_note_library_dialog(hwnd);
        }
    }
    if rule_view_request {
        let mut text = String::from("承租问题匹配规则\n按关键词包含匹配，命中后给出默认整改建议。\n\n【匹配规则】\n");
        for rule in ADVICE_RULES {
            text.push_str(&format!(
                "[优先级 {} · {}] {} → {}\n",
                rule.priority, rule.group, rule.pattern, rule.advice
            ));
        }
        text.push_str(&format!("\n【兜底规则】\n{}\n", ADVICE_FALLBACK));
        unsafe {
            open_text_dialog(hwnd, "承租问题匹配规则", &text);
        }
    }
    if qr_request {
        unsafe {
            open_project_qr(hwnd);
        }
    }
    if ledger_batch_request {
        unsafe {
            confirm_ledger_batch_delete(hwnd);
        }
    }
    if ledger_close_request {
        unsafe {
            open_ledger_batch_close(hwnd);
        }
    }
    if let Some(key) = ledger_view_request {
        unsafe {
            open_ledger_view(hwnd, key);
        }
    }
    if project_menu_request {
        unsafe {
            open_project_menu(hwnd);
        }
    }
    if recycle_request {
        unsafe {
            open_recycle_dialog(hwnd);
        }
    }
    if photo_export_request {
        unsafe {
            open_photo_export_dialog(hwnd);
        }
    }
    if log_request {
        unsafe {
            open_log_dialog(hwnd);
        }
    }
    if inspection_request {
        unsafe {
            open_inspection_dialog(hwnd);
        }
    }
    if tenant_request {
        unsafe {
            open_tenant_dialog(hwnd);
        }
    }
    if let Some((tenant, month)) = tenant_new_request {
        unsafe {
            open_tenant_dialog_prefill(hwnd, Some((tenant, month)));
        }
        changed = true;
    }
    if let Some((id, _tenant, _month, _date, _status, _advice, _custom)) = tenant_edit_request {
        unsafe {
            open_tenant_edit_dialog(hwnd, id);
        }
    }
    if let Some((id, date, handling, custom, photo_dir)) = inspection_edit_request {
        unsafe {
            let _ = (date, handling, custom, photo_dir);
            open_inspection_edit_dialog(hwnd, id);
        }
    }
    if let Some((key, remark, repairer, close_date, custom)) = edit_request {
        unsafe {
            let _ = (remark, repairer, close_date, custom);
            open_ledger_edit(hwnd, key);
        }
    }
    if online_request {
        unsafe {
            open_online_update_dialog(hwnd);
        }
    }
    if backup_saveas_request {
        let (db_path, data_dir) = APP.with(|slot| {
            let app = slot.borrow();
            let dir = app.data.dir.clone();
            let root = dir.parent().unwrap_or(&dir).to_path_buf();
            (root.join("itm.db"), dir)
        });
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let default_name = format!("联齐消防工作台_数据备份_{stamp}.zip");
        let picked = unsafe { choose_save_path(hwnd, &default_name, "备份包 (*.zip)\0*.zip\0所有文件 (*.*)\0*.*\0\0") };
        if let Some(target) = picked {
            if !spawn_job(
                hwnd,
                BgJob::BackupTo { db_path, data_dir, target },
                "正在备份数据…",
            ) {
                APP.with(|slot| {
                    slot.borrow_mut().status =
                        Some(("已有后台任务在运行，请稍候".to_string(), false));
                });
                changed = true;
            }
        }
    }
    if checkup_request {
        let suspects = APP.with(|slot| slot.borrow().data.suspect_projects());
        if suspects.is_empty() {
            APP.with(|slot| {
                slot.borrow_mut().status = Some(("没有发现测试残留项目".to_string(), true));
            });
            changed = true;
        } else {
            let names: Vec<String> = suspects.iter().map(|(_, n)| n.clone()).collect();
            let msg = format!(
                "发现 {} 个疑似测试残留项目：\n{}\n\n点「是」把它们移入回收站（软删除，之后还能在回收站恢复）。",
                suspects.len(),
                names.join("、")
            );
            let answer = unsafe {
                message_box(
                    hwnd,
                    &HSTRING::from(msg),
                    w!("数据体检"),
                    MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                )
            };
            if answer == IDYES {
                let (removed, failed, next_active) = APP.with(|slot| {
                    let mut app = slot.borrow_mut();
                    let mut removed = 0usize;
                    let mut failed = 0usize;
                    let current = app.data.project_key.clone();
                    for (key, _) in &suspects {
                        if app.data.delete_project(key).is_ok() {
                            removed += 1;
                        } else {
                            failed += 1;
                        }
                    }
                    let still = app.data.projects.iter().any(|(k, _)| k == &current);
                    let next = if still {
                        None
                    } else {
                        app.data.projects.first().map(|(k, _)| k.clone())
                    };
                    (removed, failed, next)
                });
                if let Some(key) = next_active {
                    data::set_active_project(Some(key));
                }
                unsafe {
                    reload_active_dataset(hwnd);
                }
                APP.with(|slot| {
                    slot.borrow_mut().status = Some((
                        if failed == 0 {
                            format!("已把 {removed} 个测试残留项目移入回收站")
                        } else {
                            format!("已移入回收站 {removed} 个，{failed} 个未处理")
                        },
                        failed == 0,
                    ));
                });
                op_log(&format!("数据体检：移入回收站 {removed} 个测试残留项目"));
                changed = true;
            }
        }
    }
    if update_request {
        unsafe {
            let root = exe_dir();
            match find_update_package(&root) {
                Ok(pkg) => match itm_sync::update::load_package(&pkg, &itm_sync::update::RELEASE_PUBLIC_KEY) {
                    Ok(manifest) => {
                        let answer = message_box(
                            hwnd,
                            &HSTRING::from(format!(
                                "发现已签名更新包 v{}（{} 个文件），是否安装？\n\n安装完成后请关闭并重新启动程序生效；新版本启动失败会自动回滚。",
                                manifest.version,
                                manifest.files.len()
                            )),
                            w!("安装更新"),
                            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                        );
                        if answer == IDYES
                            && !spawn_job(
                                hwnd,
                                BgJob::InstallUpdate { root: root.clone(), pkg: pkg.clone() },
                                "正在安装更新…",
                            )
                        {
                            APP.with(|slot| {
                                slot.borrow_mut().status =
                                    Some(("已有后台任务在运行，请稍候".to_string(), false));
                            });
                            changed = true;
                        }
                    }
                    Err(e) => {
                        APP.with(|slot| {
                            slot.borrow_mut().status =
                                Some((format!("更新包校验失败：{e}"), false));
                        });
                        changed = true;
                    }
                },
                Err(e) => {
                    APP.with(|slot| {
                        slot.borrow_mut().status = Some((e, false));
                    });
                    changed = true;
                }
            }
        }
    }
    layout_search(hwnd);
    if changed {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

/// 逻辑坐标 → 屏幕物理像素的倍率（DPI × 界面缩放）。菜单/Win32 子控件定位必须用这个方向。
fn ui_scale(dpi: f32, zoom_pct: u32) -> f32 {
    if dpi > 0.0 {
        (dpi / 96.0) * (zoom_pct as f32 / 100.0)
    } else {
        1.0
    }
}

fn dpi_scale(hwnd: HWND) -> f32 {
    // 屏幕物理像素 → 逻辑坐标，与 ui_scale 互为倒数。
    let scale = ui_scale(unsafe { GetDpiForWindow(hwnd) } as f32, ZOOM_PCT.load(Ordering::Relaxed));
    if scale > 0.0 { 1.0 / scale } else { 1.0 }
}

/// 调整界面缩放（70%–150%，步进 10%），并写入状态文件。
fn zoom_set(hwnd: HWND, pct: u32) {
    let pct = pct.clamp(70, 150);
    if pct == ZOOM_PCT.swap(pct, Ordering::Relaxed) {
        return;
    }
    unsafe {
        save_state(hwnd);
        refresh_search_font(hwnd);
        layout_search(hwnd);
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn client_size(hwnd: HWND) -> (f32, f32) {
    unsafe {
        let mut rc = RECT::default();
        if GetClientRect(hwnd, &mut rc).is_err() {
            return (1.0, 1.0);
        }
        let scale = dpi_scale(hwnd);
        (
            (rc.right - rc.left).max(1) as f32 * scale,
            (rc.bottom - rc.top).max(1) as f32 * scale,
        )
    }
}

fn color(rgb: (f32, f32, f32)) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: rgb.0, g: rgb.1, b: rgb.2, a: 1.0 }
}

unsafe fn ensure_ui(hwnd: HWND) -> bool {
    let _ = hwnd;
    UI.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            let d2d = match D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) {
                Ok(v) => v,
                Err(e) => {
                    note_fmt!("d2d factory failed: {e:?}");
                    return false;
                }
            };
            let dwrite = match DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) {
                Ok(v) => v,
                Err(e) => {
                    note_fmt!("dwrite factory failed: {e:?}");
                    return false;
                }
            };
            let mut font_family = HSTRING::from("Microsoft YaHei UI");
            let mut collection: Option<windows::Win32::Graphics::DirectWrite::IDWriteFontCollection> =
                None;
            if dwrite.GetSystemFontCollection(&mut collection, false).is_ok() {
                if let Some(collection) = collection.as_ref() {
                    for name in [
                        "Microsoft YaHei UI",
                        "Microsoft YaHei",
                        "SimHei",
                        "SimSun",
                        "Segoe UI",
                    ] {
                        let candidate = HSTRING::from(name);
                        let mut index = 0u32;
                        let mut exists = BOOL(0);
                        if collection
                            .FindFamilyName(&candidate, &mut index, &mut exists)
                            .is_ok()
                            && exists.as_bool()
                        {
                            font_family = candidate;
                            break;
                        }
                    }
                }
            }
            let font = font_family;
            let make = |size: f32, weight: i32, centered: bool, middle: bool| -> Option<IDWriteTextFormat> {
                let format = match dwrite.CreateTextFormat(
                    &font,
                    None,
                    windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT(weight),
                    windows::Win32::Graphics::DirectWrite::DWRITE_FONT_STYLE(0),
                    windows::Win32::Graphics::DirectWrite::DWRITE_FONT_STRETCH(5),
                    size,
                    &HSTRING::from("zh-CN"),
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        note_fmt!("CreateTextFormat(size={size}) failed: {e:?}");
                        return None;
                    }
                };
                let align = if centered { DWRITE_TEXT_ALIGNMENT_CENTER } else { DWRITE_TEXT_ALIGNMENT_LEADING };
                let para = if middle { DWRITE_PARAGRAPH_ALIGNMENT_CENTER } else { DWRITE_PARAGRAPH_ALIGNMENT_NEAR };
                let _ = format.SetTextAlignment(align);
                let _ = format.SetParagraphAlignment(para);
                let _ = format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                Some(format)
            };
            let semi = DWRITE_FONT_WEIGHT_SEMI_BOLD.0;
            let normal = DWRITE_FONT_WEIGHT_NORMAL.0;
            // 字号收敛为固定几档：10.5 / 11.5 / 13.5 / 15 / 17 / 28 / 30。
            let (Some(h1), Some(h2), Some(body), Some(small), Some(tiny), Some(nav), Some(nav_active), Some(stat), Some(stat_label), Some(pill), Some(button), Some(logo), Some(chip), Some(table_head), Some(empty_title)) = (
                make(30.0, semi, false, false),
                make(17.0, semi, false, false),
                make(13.5, normal, false, false),
                make(11.5, normal, false, false),
                make(10.5, normal, false, false),
                make(13.5, normal, false, true),
                make(13.5, semi, false, true),
                make(28.0, semi, false, false),
                make(11.5, normal, false, false),
                make(11.5, semi, true, true),
                make(13.5, semi, true, true),
                make(20.0, semi, true, true),
                make(11.5, normal, true, true),
                make(11.5, normal, false, true),
                make(15.0, semi, true, false),
            ) else {
                note("text format failed");
                return false;
            };
            *slot = Some(Ui { d2d, dwrite, target: None, dc_target: None, brush: None, size: (0, 0), h1, h2, body, small, tiny, nav, nav_active, stat, stat_label, pill, button, logo, chip, table_head, empty_title });
        }
        true
    })
}

unsafe fn refresh_search_font(hwnd: HWND) {
    let scale = ((GetDpiForWindow(hwnd) as f32 / 96.0).max(0.5)) * zoom_factor();
    let font = CreateFontW(
        (-14.0 * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        &HSTRING::from(font_face()),
    );
    let old = SEARCH_FONT.with(|slot| {
        let mut slot = slot.borrow_mut();
        let old = *slot;
        *slot = Some(font);
        old
    });
    if let Some(old) = old {
        let _ = DeleteObject(HGDIOBJ(old.0));
    }
    SEARCH.with(|slot| {
        if let Some(search) = *slot.borrow() {
            SendMessageW(search, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
        }
    });
}

fn layout_search(hwnd: HWND) {
    let page = APP.with(|slot| slot.borrow().page);
    let show = matches!(page, Page::Ledger | Page::Inspections | Page::Tenants);
    if !show {
        APP.with(|slot| {
            let mut app = slot.borrow_mut();
            app.search_focused = false;
            app.search_hover = false;
        });
    }
    SEARCH.with(|slot| {
        let Some(search) = *slot.borrow() else {
            return;
        };
        unsafe {
            if !show {
                let _ = ShowWindow(search, SW_HIDE);
                let _ = SetFocus(hwnd);
                return;
            }
            let (cw, _) = client_size(hwnd);
            let dpi = GetDpiForWindow(hwnd) as f32;
            let scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
            let Some((sx, sy, sw, sh)) = search_rect(cw, page) else {
                return;
            };
            let x = ((sx + 38.0) * scale) as i32;
            let y = ((sy + 7.0) * scale) as i32;
            let w = ((sw - 54.0) * scale) as i32;
            let h = ((sh - 14.0) * scale) as i32;
            // 用系统占位提示（cue banner），避免提示文字变成真实文本被全选复制。
            let mut hint_wide: Vec<u16> = search_hint(page).encode_utf16().collect();
            hint_wide.push(0);
            let _ = SendMessageW(
                search,
                EM_SETCUEBANNER,
                WPARAM(1),
                LPARAM(hint_wide.as_ptr() as isize),
            );
            let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
                search,
                None,
                x,
                y,
                w,
                h,
                windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
            );
            let _ = ShowWindow(search, SW_SHOW);
        }
    });
}

fn matches_query(parts: &[&str], query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let terms: Vec<&str> = query.split_whitespace().collect();
    if terms.len() > 1 {
        return terms.iter().all(|term| matches_query(parts, term));
    }
    if parts.iter().any(|part| part.to_lowercase().contains(query)) {
        return true;
    }
    let clean: String = query
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '_' | '/' | '·' | ',' | '，' | '.' | '。' | ';' | '；' | ':' | '：' | '、'))
        .collect();
    if clean.is_empty() {
        return true;
    }
    let initials: String = parts.iter().map(|part| pinyin_initials(part)).collect();
    initials.contains(&clean.to_lowercase())
}

fn page_scroll_max(page: Page, ch: f32) -> i32 {
    match page {
        Page::Reports => ((REPORTS_CONTENT_BOTTOM + 14.0 - ch).max(0.0)) as i32,
        Page::Settings => ((SETTINGS_CONTENT_BOTTOM + 14.0 - ch).max(0.0)) as i32,
        _ => 0,
    }
}

fn page_scroll_ratio_from_y(y: f32, ch: f32) -> Option<f32> {
    let track_top = 110.0;
    let track_bottom = (ch - 20.0).max(track_top + 40.0);
    if y < track_top || y > track_bottom {
        return None;
    }
    Some(((y - track_top) / (track_bottom - track_top).max(1.0)).clamp(0.0, 1.0))
}

fn scroll_from_y(page: Page, y: f32, ch: f32, scroll_max: i32) -> Option<i32> {
    if scroll_max <= 0 {
        return None;
    }
    if matches!(page, Page::Reports | Page::Settings) {
        return page_scroll_ratio_from_y(y, ch).map(|ratio| (ratio * scroll_max as f32) as i32);
    }
    if y <= 100.0 || y >= ch - 10.0 {
        return None;
    }
    let body_top = table_body_top(page);
    if y < body_top {
        return None;
    }
    let body_h = (ch - 46.0 - body_top).max(1.0);
    let ratio = ((y - body_top) / body_h).clamp(0.0, 1.0);
    Some((ratio * scroll_max as f32) as i32)
}

fn scrollbar_click_scroll(
    page: Page,
    x: f32,
    y: f32,
    cw: f32,
    ch: f32,
    scroll_max: i32,
) -> Option<i32> {
    if scroll_max <= 0 {
        return None;
    }
    if matches!(page, Page::Reports | Page::Settings) {
        let track_x = cw - 28.0;
        if x < track_x - 6.0 || x > track_x + 12.0 {
            return None;
        }
        return page_scroll_ratio_from_y(y, ch).map(|ratio| (ratio * scroll_max as f32) as i32);
    }
    let x0 = SIDEBAR_W + PAD;
    let content_w = cw - x0 - PAD;
    let row_w = (content_w - 40.0).max(40.0);
    let track_right = x0 + 20.0 + row_w;
    let track_x = track_right - 6.0;
    if x < track_x - 6.0 || x > track_right + 2.0 {
        return None;
    }
    scroll_from_y(page, y, ch, scroll_max)
}

/// 台账面板标题行右侧：批量销号 / 批量删除（选中行后可用）。
unsafe fn draw_ledger_batch_buttons(
    ui: &Ui,
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    cw: f32,
    app: &App,
) {
    let selected = app.ledger_selected.len();
    let busy = app.busy.is_some();
    let enabled = selected > 0 && !busy;
    let rects = [ledger_close_rect(cw), ledger_batch_rect(cw)];
    let codes = [65u8, 64u8];
    let labels = [
        if selected > 0 { format!("批量销号（{selected}）") } else { "批量销号".to_string() },
        if selected > 0 { format!("批量删除（{selected}）") } else { "批量删除".to_string() },
    ];
    for i in 0..2 {
        let (bx, by, bw, bh) = rects[i];
        let code = codes[i];
        let hot = enabled && (app.hover_btn == Some(code) || app.pressed_btn == Some(code));
        let (bg, border, fg) = if !enabled {
            (palette().surface_alt, palette().border_soft, palette().subtle)
        } else if i == 1 {
            if hot {
                (palette().danger_bg, palette().danger, palette().danger)
            } else {
                (palette().surface, palette().border, palette().danger)
            }
        } else if hot {
            (palette().accent_soft, palette().accent, palette().accent_ink)
        } else {
            (palette().surface, palette().border, palette().accent_ink)
        };
        fill_round(target, brush, bx, by, bw, bh, RADIUS_MD, bg);
        stroke_round(target, brush, bx, by, bw, bh, RADIUS_MD, border, 1.0);
        draw_text(ui, target, brush, &labels[i], bx, by, bw, bh, &ui.button, fg);
    }
}

unsafe fn draw_page_scrollbar(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    cw: f32,
    ch: f32,
    scroll_max: i32,
    scroll: i32,
    page: Page,
) {
    if scroll_max <= 0 {
        return;
    }
    let track_x = cw - 28.0;
    let track_top = 110.0;
    let track_bottom = (ch - 20.0).max(track_top + 40.0);
    let track_h = track_bottom - track_top;
    fill_round(target, brush, track_x, track_top, 6.0, track_h, 3.0, palette().border_soft);
    let content_bottom = if page == Page::Reports {
        REPORTS_CONTENT_BOTTOM
    } else {
        SETTINGS_CONTENT_BOTTOM
    };
    let content_total = (content_bottom + 14.0 - 96.0).max(1.0);
    let viewport = (ch - track_top - 10.0).max(1.0);
    let ratio = (viewport / content_total).clamp(0.0, 1.0);
    let thumb_h = (track_h * ratio).clamp(28.0_f32.min(track_h), track_h);
    let progress = (scroll as f32 / scroll_max as f32).clamp(0.0, 1.0);
    let thumb_y = track_top + (track_h - thumb_h) * progress;
    fill_round(target, brush, track_x, thumb_y, 6.0, thumb_h, 3.0, palette().accent);
}

fn filter_ledger<'a>(data: &'a Dataset, query: &str, month: &str) -> Vec<&'a LedgerRow> {
    let query = query.trim().to_lowercase();
    data.ledger
        .iter()
        .filter(|r| month.is_empty() || r.month == month)
        .filter(|r| {
            matches_query(
                &[
                    &r.building,
                    &r.month,
                    &r.system,
                    &r.desc,
                    &r.found_date,
                    &r.remark,
                    &r.repairer,
                    &r.close_date,
                    r.source_kind.label(),
                ],
                &query,
            )
        })
        .collect()
}

fn filter_inspections<'a>(data: &'a Dataset, query: &str, month: &str) -> Vec<&'a InspectionRow> {
    let query = query.trim().to_lowercase();
    data.inspections
        .iter()
        .filter(|r| month.is_empty() || r.month == month)
        .filter(|r| matches_query(&[&r.building, &r.month, &r.date, &r.handling], &query))
        .collect()
}

unsafe fn paint(hwnd: HWND, hdc: HDC) {
    let ui_ok = ensure_ui(hwnd);
    note_fmt!("paint enter ui={ui_ok}");
    if !ui_ok {
        return;
    }
    UI.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(ui) = slot.as_mut() else {
            return;
        };
        let mut rc = RECT::default();
        if GetClientRect(hwnd, &mut rc).is_err() {
            return;
        }
        let w = (rc.right - rc.left).max(1) as u32;
        let h = (rc.bottom - rc.top).max(1) as u32;
        note_fmt!("paint client {w}x{h}");

        // 画刷创建失败（如显存不足）后不能永久卡住：下一帧若目标还在就重试创建。
        if ui.brush.is_none() && ui.target.is_some() {
            let retry = ui
                .target
                .as_ref()
                .and_then(|t| t.CreateSolidColorBrush(&color(palette().text), None).ok());
            if let Some(brush) = retry {
                ui.brush = Some(brush);
            }
        }
        if ui.target.is_none() {
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: windows::Win32::Graphics::Direct2D::Common::D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 0.0,
                dpiY: 0.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            match ui.d2d.CreateDCRenderTarget(&props) {
                Ok(render) => {
                    let Ok(target) = render.cast::<ID2D1RenderTarget>() else {
                        return;
                    };
                    let dpi = GetDpiForWindow(hwnd) as f32;
                    if dpi > 0.0 {
                        let z = zoom_factor();
                        target.SetDpi(dpi * z, dpi * z);
                    }
                    match target.CreateSolidColorBrush(&color(palette().text), None) {
                        Ok(brush) => ui.brush = Some(brush),
                        Err(e) => note_fmt!("brush failed: {e:?}"),
                    }
                    ui.target = Some(target);
                    ui.dc_target = Some(render);
                    ui.size = (w, h);
                    trim_working_set();
                    note("target ok");
                }
                Err(e) => {
                    note_fmt!("dc render target failed: {e:?}");
                    return;
                }
            }
        } else {
            ui.size = (w, h);
        }

        let Some(target) = &ui.target else { return };
        let Some(brush) = &ui.brush else { return };
        if let Some(dc_target) = &ui.dc_target {
            let bind_rect = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
            if let Err(e) = dc_target.BindDC(hdc, &bind_rect) {
                note_fmt!("bind dc failed: {e:?}");
                return;
            }
        }
        {
            let dpi = GetDpiForWindow(hwnd) as f32;
            if dpi > 0.0 {
                let z = zoom_factor();
                target.SetDpi(dpi * z, dpi * z);
            }
        }
        target.BeginDraw();
        target.Clear(Some(&color(palette().bg)));
        note("cleared");
        let scale = dpi_scale(hwnd);
        let cw = w as f32 * scale;
        let ch = h as f32 * scale;

        APP.with(|app_slot| {
            let mut app = app_slot.borrow_mut();
            app.last_h = ch;
            let page = app.page;
            if app.status != app.status_seen {
                app.status_seen = app.status.clone();
                // 同步结果（含对端校验码）需要用户慢慢核对，保持到点击或下一条提示覆盖。
                let sticky = app
                    .status
                    .as_ref()
                    .map(|(msg, _)| msg.starts_with("同步完成：") || msg.starts_with("同步失败："))
                    .unwrap_or(false);
                if app.status.is_some() && !sticky {
                    // 失败提示留得更久，避免用户没看到就消失。
                    let ok = app.status.as_ref().map(|(_, ok)| *ok).unwrap_or(true);
                    let secs: u64 = if ok { 6 } else { 20 };
                    app.status_deadline = Some(Instant::now() + Duration::from_secs(secs));
                    let _ = SetTimer(hwnd, 1, (secs * 1000) as u32, None);
                } else {
                    app.status_deadline = None;
                    let _ = KillTimer(hwnd, 1);
                }
            }

            // 侧栏
            fill_rect(target, brush, 0.0, 0.0, SIDEBAR_W, ch, palette().sidebar);
            fill_round(target, brush, 24.0, 26.0, 42.0, 42.0, RADIUS_LG, palette().accent);
            draw_text(ui, target, brush, "联", 24.0, 26.0, 42.0, 42.0, &ui.logo, palette().white);
            draw_text(ui, target, brush, "联齐消防", 78.0, 26.0, 150.0, 26.0, &ui.h2, palette().sidebar_strong_text);
            draw_text(ui, target, brush, "消防维保工作台", 78.0, 52.0, 160.0, 16.0, &ui.tiny, palette().sidebar_text);
            draw_text(ui, target, brush, "工作", 28.0, 108.0, 100.0, 16.0, &ui.tiny, palette().sidebar_muted);

            for (index, (label, item)) in NAV.iter().enumerate() {
                let top = NAV_TOP + index as f32 * NAV_STEP;
                let active = *item == page;
                let hovered = app.hover_nav == Some(index);
                if active || hovered {
                    fill_round(
                        target,
                        brush,
                        14.0,
                        top,
                        SIDEBAR_W - 28.0,
                        40.0,
                        RADIUS_MD,
                        if active { palette().sidebar_active } else { palette().sidebar_hover },
                    );
                }
                if active {
                    fill_round(target, brush, 16.0, top + 10.0, 3.0, 20.0, 2.0, palette().accent);
                }
                let fg = if active || hovered { palette().sidebar_strong_text } else { palette().sidebar_text };
                draw_nav_icon(target, brush, *item, 28.0, top + 11.0, fg);
                let nav_fmt = if active { &ui.nav_active } else { &ui.nav };
                draw_text(ui, target, brush, label, 58.0, top, 160.0, 40.0, nav_fmt, fg);
            }
            let nav_end = NAV_TOP + NAV.len() as f32 * NAV_STEP;
            fill_rect(target, brush, 26.0, nav_end + 14.0, SIDEBAR_W - 52.0, 1.0, palette().sidebar_divider);
            let settings_top = nav_end + 34.0;
            let settings_active = page == Page::Settings;
            let settings_hover = app.hover_nav == Some(NAV.len());
            if settings_active || settings_hover {
                fill_round(
                    target,
                    brush,
                    14.0,
                    settings_top,
                    SIDEBAR_W - 28.0,
                    40.0,
                    RADIUS_MD,
                    if settings_active { palette().sidebar_active } else { palette().sidebar_hover },
                );
            }
            if settings_active {
                fill_round(target, brush, 16.0, settings_top + 10.0, 3.0, 20.0, 2.0, palette().accent);
            }
            let settings_fg = if settings_active || settings_hover { palette().sidebar_strong_text } else { palette().sidebar_text };
            draw_nav_icon(target, brush, Page::Settings, 28.0, settings_top + 11.0, settings_fg);
            let settings_fmt = if settings_active { &ui.nav_active } else { &ui.nav };
            draw_text(ui, target, brush, "设置", 58.0, settings_top, 160.0, 40.0, settings_fmt, settings_fg);
            if show_project_qr(&app.data) {
                if let Some((qx, qy, qw, qh)) = qr_button_rect(ch) {
                    let hovered = app.hover_btn == Some(67);
                    fill_round(
                        target,
                        brush,
                        14.0,
                        qy,
                        SIDEBAR_W - 28.0,
                        40.0,
                        RADIUS_MD,
                        if hovered { palette().sidebar_hover } else { palette().sidebar_card },
                    );
                    draw_text(ui, target, brush, "消防安全场所码", 28.0, qy, 180.0, 40.0, &ui.nav, palette().sidebar_text_bright);
                    let _ = (qx, qw, qh);
                }
            }

            let card_y = ch - 104.0;
            if card_y > settings_top + 48.0 {
                fill_round(target, brush, 16.0, card_y, SIDEBAR_W - 32.0, 76.0, RADIUS_LG, palette().sidebar_card);
                let (dot_color, data_label) = if app.data.error.is_some() {
                    (palette().danger, "本地数据 · 读取异常")
                } else if app.data.store_error.is_some() || app.data.store.is_none() {
                    (palette().danger, "本地数据 · 数据库异常")
                } else {
                    (palette().success, "本地数据 · 已就绪")
                };
                fill_ellipse(target, brush, 32.0, card_y + 21.0, 7.0, 7.0, dot_color);
                draw_text(ui, target, brush, data_label, 47.0, card_y + 15.0, 170.0, 20.0, &ui.small, palette().sidebar_text_bright);
                let version_note = format!("v{}  ·  离线可用", env!("CARGO_PKG_VERSION"));
                draw_text(ui, target, brush, &version_note, 32.0, card_y + 42.0, 180.0, 16.0, &ui.tiny, palette().sidebar_muted);
            }

            fill_rect(target, brush, SIDEBAR_W - 1.0, 0.0, 1.0, ch, palette().sidebar_divider);
            // 内容区
            let x0 = SIDEBAR_W + PAD;
            let content_w = cw - x0 - PAD;
            let (title, subtitle) = page_titles(page, &app.data);
            let right_reserve = match page {
                Page::Dashboard => 392.0,
                Page::Inspections | Page::Tenants | Page::Ledger | Page::Settings => 360.0,
                Page::Buildings => 424.0,
                Page::Library => 534.0,
                Page::Reports => 382.0,
            };
            let narrow = header_narrow(page, cw);
            let primary = primary_metrics(page);
            let title_w = if narrow {
                (content_w - primary.map(|p| p.0).unwrap_or(0.0) - 12.0).max(120.0)
            } else {
                (content_w - right_reserve).max(160.0)
            };
            let title_text = ellipsize(title, title_w, 30.0);
            if narrow {
                // 窄窗口：标题上移一行，副标题让位给第二行筛选/工具按钮。
                draw_text(ui, target, brush, &title_text, x0, 10.0, title_w, 46.0, &ui.h1, palette().text);
            } else {
                let subtitle_text = ellipsize(&subtitle, content_w, 13.5);
                draw_text(ui, target, brush, &title_text, x0, 26.0, title_w, 46.0, &ui.h1, palette().text);
                draw_text(ui, target, brush, &subtitle_text, x0, 76.0, content_w, 20.0, &ui.body, palette().muted);
            }

            let has_search = matches!(page, Page::Ledger | Page::Inspections | Page::Tenants);
            if let Some((bw, label, code)) = primary {
                let (bx, by, _, _) = primary_button_rect(page, cw).unwrap_or((cw - PAD - bw, 34.0, bw, 40.0));
                let busy = app.busy.is_some();
                let hot = !busy && (app.hover_btn == Some(code) || app.pressed_btn == Some(code));
                if busy {
                    fill_round(target, brush, bx, by, bw, 40.0, RADIUS_MD, palette().surface_alt);
                    stroke_round(target, brush, bx, by, bw, 40.0, RADIUS_MD, palette().border_soft, 1.0);
                    draw_text(ui, target, brush, label, bx, by, bw, 40.0, &ui.button, palette().subtle);
                } else {
                    fill_round(target, brush, bx, by, bw, 40.0, RADIUS_MD, if hot { palette().accent_dark } else { palette().accent });
                    draw_text(ui, target, brush, label, bx, by, bw, 40.0, &ui.button, palette().white);
                }
            }
            if page == Page::Ledger {
                let (qx, qy, qw, qh) = quarantine_button_rect(cw);
                let count = app.data.quarantine_rows.len();
                let busy = app.busy.is_some();
                let enabled = !busy && count > 0;
                let hot = enabled && (app.hover_btn == Some(60) || app.pressed_btn == Some(60));
                let (bg, border, fg) = if !enabled {
                    (palette().surface_alt, palette().border_soft, palette().subtle)
                } else if hot {
                    (palette().accent_soft, palette().accent, palette().accent_ink)
                } else {
                    (palette().surface, palette().warn, palette().text)
                };
                let label = format!("隔离待确认 ({count})");
                fill_round(target, brush, qx, qy, qw, qh, RADIUS_MD, bg);
                stroke_round(target, brush, qx, qy, qw, qh, RADIUS_MD, border, 1.0);
                draw_text(ui, target, brush, &label, qx, qy, qw, qh, &ui.button, fg);
            }
            if page == Page::Library {
                let tools = [("恢复内置", 80u8), ("备注常用语", 81), ("匹配规则", 82)];
                for (i, (label, code)) in tools.iter().enumerate() {
                    let (tx, ty, tw, th) = library_tool_rect(i, cw);
                    let hot = app.hover_btn == Some(*code) || app.pressed_btn == Some(*code);
                    let (bg, border, fg) = if hot {
                        (palette().accent_soft, palette().accent, palette().accent_ink)
                    } else {
                        (palette().surface, palette().border, palette().text)
                    };
                    fill_round(target, brush, tx, ty, tw, th, RADIUS_MD, bg);
                    stroke_round(target, brush, tx, ty, tw, th, RADIUS_MD, border, 1.0);
                    draw_text(ui, target, brush, label, tx, ty, tw, th, &ui.button, fg);
                }
            }
            if page == Page::Reports {
                let tools = [("回收站", 23u8), ("照片包", 24), ("运行日志", 25)];
                for (i, (label, code)) in tools.iter().enumerate() {
                    let (tx, ty, tw, th) = tools_button_rect(i, x0, content_w);
                    let hot = app.hover_btn == Some(*code) || app.pressed_btn == Some(*code);
                    let (bg, border, fg) = if hot {
                        (palette().accent_soft, palette().accent, palette().accent_ink)
                    } else {
                        (palette().surface, palette().border, palette().text)
                    };
                    fill_round(target, brush, tx, ty, tw, th, RADIUS_MD, bg);
                    stroke_round(target, brush, tx, ty, tw, th, RADIUS_MD, border, 1.0);
                    draw_text(ui, target, brush, label, tx, ty, tw, th, &ui.button, fg);
                }
            }
            if page == Page::Settings {
                let (sbx, sby, sbw, sbh) = sync_button_rect(x0, content_w);
                let busy = app.busy.is_some();
                let hot = !busy && (app.hover_btn == Some(50) || app.pressed_btn == Some(50));
                let (bg, border, fg, sync_label) = if busy {
                    // busy 也可能是备份/导出/装更新，直接显示实际任务名，不能一律写「正在同步…」。
                    let label = app.busy.unwrap_or("正在同步…");
                    (palette().surface_alt, palette().border_soft, palette().subtle, label)
                } else {
                    (
                        if hot { palette().accent_soft } else { palette().surface },
                        if hot { palette().accent } else { palette().border },
                        if hot { palette().accent_ink } else { palette().text },
                        "同步到另一台电脑",
                    )
                };
                fill_round(target, brush, sbx, sby, sbw, sbh, RADIUS_MD, bg);
                stroke_round(target, brush, sbx, sby, sbw, sbh, RADIUS_MD, border, 1.0);
                draw_text(ui, target, brush, sync_label, sbx, sby, sbw, sbh, &ui.button, fg);
            }
            if page == Page::Buildings {
                if let Some((ix, iy, iw, ih)) = project_info_rect(cw) {
                    let hovered = app.hover_btn == Some(68);
                    let (bg, border, fg) = if hovered {
                        (palette().accent_soft, palette().accent, palette().accent_ink)
                    } else {
                        (palette().surface, palette().border, palette().text)
                    };
                    fill_round(target, brush, ix, iy, iw, ih, RADIUS_MD, bg);
                    stroke_round(target, brush, ix, iy, iw, ih, RADIUS_MD, border, 1.0);
                    draw_text(ui, target, brush, "项目信息", ix, iy, iw, ih, &ui.chip, fg);
                }
                if let Some((tx, ty, tw, th)) = tenant_manage_rect(cw) {
                    let hovered = app.hover_btn == Some(63);
                    let (bg, border, fg) = if hovered {
                        (palette().accent_soft, palette().accent, palette().accent_ink)
                    } else {
                        (palette().surface, palette().border, palette().text)
                    };
                    fill_round(target, brush, tx, ty, tw, th, RADIUS_MD, bg);
                    stroke_round(target, brush, tx, ty, tw, th, RADIUS_MD, border, 1.0);
                    draw_text(ui, target, brush, "管理承租单位", tx, ty, tw, th, &ui.button, fg);
                }
            }
            if page == Page::Dashboard {
                if let Some((chip_x, chip_y, chip_w, _)) = project_chip_rect(cw) {
                    fill_round(target, brush, chip_x, chip_y, chip_w, 40.0, RADIUS_MD, palette().surface);
                    stroke_round(target, brush, chip_x, chip_y, chip_w, 40.0, RADIUS_MD, palette().border, 1.0);
                    fill_ellipse(target, brush, chip_x + 16.0, chip_y + 18.0, 6.0, 6.0, palette().success);
                    let chip_label = if app.data.project_name.trim().is_empty() {
                        "还没有项目 · 点击新建".to_string()
                    } else {
                        format!("当前项目 · {}", app.data.project_name)
                    };
                    let chip_text = ellipsize(&chip_label, (chip_w - 44.0).max(40.0), 11.5);
                    draw_text(ui, target, brush, &chip_text, chip_x + 28.0, chip_y, chip_w - 40.0, 40.0, &ui.chip, palette().text);
                }
            }
            if matches!(page, Page::Inspections | Page::Tenants) {
                if let Some((ix, iy, iw, ih)) = ignore_button_rect(cw, page) {
                    let hovered = app.hover_btn == Some(62);
                    let (bg, border, fg) = if hovered {
                        (palette().accent_soft, palette().accent, palette().accent_ink)
                    } else {
                        (palette().surface, palette().border, palette().text)
                    };
                    fill_round(target, brush, ix, iy, iw, ih, RADIUS_MD, bg);
                    stroke_round(target, brush, ix, iy, iw, ih, RADIUS_MD, border, 1.0);
                    draw_text(ui, target, brush, "忽略设置", ix, iy, iw, ih, &ui.chip, fg);
                }
            }
            if has_search {
                if let Some((mx, my, mw, mh)) = month_combo_rect(cw, page) {
                    let hovered = app.hover_btn == Some(61);
                    let label = if app.month_filter.is_empty() {
                        "全部月份".to_string()
                    } else {
                        app.month_filter.clone()
                    };
                    let bg = if hovered { palette().surface_alt } else { palette().surface };
                    let border = if hovered { palette().accent } else { palette().border };
                    fill_round(target, brush, mx, my, mw, mh, RADIUS_MD, bg);
                    stroke_round(target, brush, mx, my, mw, mh, RADIUS_MD, border, 1.0);
                    draw_text(ui, target, brush, &label, mx + 12.0, my, mw - 34.0, mh, &ui.chip, palette().text);
                    // 下拉指示箭头（两条短线画 V 形）
                    let cx = mx + mw - 16.0;
                    let cy = my + mh / 2.0 - 2.0;
                    stroke_line(target, brush, cx - 4.0, cy - 2.0, cx, cy + 2.0, palette().muted, 1.5);
                    stroke_line(target, brush, cx, cy + 2.0, cx + 4.0, cy - 2.0, palette().muted, 1.5);
                }
                if let Some((sx, sy, search_w, sh)) = search_rect(cw, page) {
                    let border = if app.search_focused {
                        palette().accent
                    } else if app.search_hover {
                        palette().subtle
                    } else {
                        palette().border
                    };
                    let icon = if app.search_focused {
                        palette().accent
                    } else if app.search_hover {
                        palette().muted
                    } else {
                        palette().subtle
                    };
                    fill_round(target, brush, sx, sy, search_w, sh, RADIUS_MD, palette().surface);
                    stroke_round(target, brush, sx, sy, search_w, sh, RADIUS_MD, border, 1.0);
                    stroke_ellipse(target, brush, sx + 16.0, sy + 13.0, 12.0, 12.0, icon, 1.5);
                    stroke_line(target, brush, sx + 26.0, sy + 23.0, sx + 30.0, sy + 27.0, icon, 1.5);
                }
            }

            let rev = data::rev();
            let cached = match app.rows_cache.take() {
                Some(cache)
                    if cache.page == page
                        && cache.filter == app.filter
                        && cache.month == app.month_filter
                        && cache.rev == rev =>
                {
                    cache
                }
                _ => {
                    let rows = match page {
                        Page::Dashboard => dashboard_rows(&app.data),
                        Page::Buildings => building_rows(&app.data),
                        Page::Inspections => inspection_rows(&app.data, &app.filter, &app.month_filter),
                        Page::Tenants => visit_rows(&app.data, &app.filter, &app.month_filter),
                        Page::Ledger => ledger_rows(&app.data, &app.filter, &app.month_filter),
                        Page::Library => library_rows(&app.data),
                        _ => Vec::new(),
                    };
                    RowCache {
                        page,
                        filter: app.filter.clone(),
                        month: app.month_filter.clone(),
                        rev,
                        rows,
                    }
                }
            };
            let hover_row = app.hover_row;
            let scroll_active = app.scrollbar_hover || app.scroll_dragging;
            let table_rows: &[Vec<Cell>] = cached.rows.as_slice();
            match page {
                Page::Dashboard => {
                    draw_stats(ui, target, brush, x0, content_w, &app.data.stats);
                    draw_dashboard_progress(ui, target, brush, x0, content_w, &app.data);
                    let table_y = DASH_TABLE_Y;
                    let table_h = (ch - table_y - 32.0).max(160.0);
                    let months = monthly_stats(&app.data);
                    draw_panel(ui, target, brush, x0, table_y, content_w, table_h, "各月明细 · 点某一行去补录", table_rows.len());
                    let headers = [("月份", 0.00, 0.20), ("已录楼栋", 0.20, 0.22), ("未录楼栋", 0.42, 0.20), ("异常条数", 0.62, 0.18), ("照片", 0.80, 0.20)];
                    let empty = if months.is_empty() {
                        empty_state(&app.data, "", 0, "巡检记录", "点击右上角「刷新数据」或到「巡检记录」页新增本月巡检")
                    } else {
                        empty_state(&app.data, "", months.len(), "各月明细", "点击右上角「刷新数据」")
                    };
                    app.scroll_max = draw_table(ui, target, brush, x0, table_y, content_w, table_h, &headers, table_rows, &mut app.scroll, hover_row, &empty, scroll_active, &[]);
                }
                Page::Buildings => {
                    draw_panel(ui, target, brush, x0, 126.0, content_w, ch - 158.0, "全部楼栋", table_rows.len());
                    let headers = [("楼栋", 0.00, 0.32), ("项目", 0.32, 0.26), ("系统", 0.58, 0.13), ("隐患", 0.71, 0.13), ("照片", 0.84, 0.16)];
                    let empty = empty_state(&app.data, "", app.data.buildings.len(), "楼栋数据", "可先到报告导出页恢复备份，或检查导入文件");
                    app.scroll_max = draw_table(ui, target, brush, x0, 126.0, content_w, ch - 158.0, &headers, table_rows, &mut app.scroll, hover_row, &empty, scroll_active, &[]);
                }
                Page::Inspections => {
                    draw_panel(ui, target, brush, x0, 126.0, content_w, ch - 158.0, "全部巡检", table_rows.len());
                    let headers = [("楼栋", 0.00, 0.18), ("月份", 0.18, 0.11), ("日期", 0.29, 0.15), ("系统", 0.44, 0.09), ("隐患", 0.53, 0.09), ("照片", 0.62, 0.09), ("处理情况", 0.71, 0.29)];
                    let empty = empty_state(&app.data, &app.filter, app.data.inspections.len(), "巡检记录", "点击右上角「＋ 新增巡检」记录本次检查");
                    app.scroll_max = draw_table(ui, target, brush, x0, 126.0, content_w, ch - 158.0, &headers, table_rows, &mut app.scroll, hover_row, &empty, scroll_active, &[]);
                }
                Page::Tenants => {
                    draw_panel(ui, target, brush, x0, 126.0, content_w, ch - 158.0, "全部走访记录", table_rows.len());
                    let headers = if content_w < 820.0 {
                        [("承租单位", 0.00, 0.15), ("月份", 0.15, 0.13), ("日期", 0.28, 0.15), ("状态", 0.43, 0.11), ("问题", 0.54, 0.09), ("整改建议", 0.63, 0.37)]
                    } else {
                        [("承租单位", 0.00, 0.14), ("月份", 0.14, 0.10), ("日期", 0.24, 0.13), ("状态", 0.37, 0.10), ("问题", 0.47, 0.09), ("整改建议", 0.56, 0.44)]
                    };
                    let empty = empty_state(&app.data, &app.filter, app.data.visits.len(), "承租走访", "点击右上角「＋ 新增走访」记录首次走访");
                    app.scroll_max = draw_table(ui, target, brush, x0, 126.0, content_w, ch - 158.0, &headers, table_rows, &mut app.scroll, hover_row, &empty, scroll_active, &[]);
                }
                Page::Ledger => {
                    draw_panel(ui, target, brush, x0, 126.0, content_w, ch - 158.0, "全部台账", table_rows.len());
                    let empty = empty_state(&app.data, &app.filter, app.data.ledger.len(), "台账记录", "点击右上角「＋ 新增台账」手工补录，或点某行查看/编辑");
                    let selected_idx: Vec<usize> = if app.ledger_selected.is_empty() {
                        Vec::new()
                    } else {
                        filter_ledger(&app.data, &app.filter, &app.month_filter)
                            .iter()
                            .enumerate()
                            .filter(|(_, row)| app.ledger_selected.contains(&row.source_key))
                            .map(|(i, _)| i)
                            .collect()
                    };
                    if content_w < 820.0 {
                        // 窄窗口只保留关键 6 列，其余列可点行查看详情；否则每列都会被挤成省略号。
                        let compact_rows: Vec<Vec<Cell>> = table_rows
                            .iter()
                            .map(|row| [0usize, 1, 2, 3, 7, 8].iter().filter_map(|&i| row.get(i).cloned()).collect())
                            .collect();
                        let headers = [
                            ("楼栋", 0.00, 0.12),
                            ("月份", 0.12, 0.11),
                            ("系统", 0.23, 0.16),
                            ("问题描述", 0.39, 0.30),
                            ("销号日期", 0.69, 0.17),
                            ("来源", 0.86, 0.14),
                        ];
                        app.scroll_max = draw_table(ui, target, brush, x0, 126.0, content_w, ch - 158.0, &headers, &compact_rows, &mut app.scroll, hover_row, &empty, scroll_active, &selected_idx);
                    } else {
                        let headers = [
                            ("楼栋", 0.00, 0.08),
                            ("月份", 0.08, 0.08),
                            ("系统", 0.16, 0.11),
                            ("问题描述", 0.27, 0.24),
                            ("发现日期", 0.51, 0.10),
                            ("备注", 0.61, 0.09),
                            ("整改人", 0.70, 0.11),
                            ("销号日期", 0.81, 0.11),
                            ("来源", 0.92, 0.08),
                        ];
                        app.scroll_max = draw_table(ui, target, brush, x0, 126.0, content_w, ch - 158.0, &headers, table_rows, &mut app.scroll, hover_row, &empty, scroll_active, &selected_idx);
                    }
                    draw_ledger_batch_buttons(ui, target, brush, cw, &app);
                }
                Page::Library => {
                    draw_panel(ui, target, brush, x0, 126.0, content_w, ch - 158.0, "高频短语与整改建议", table_rows.len());
                    let headers = [("短语", 0.00, 0.34), ("默认整改建议", 0.34, 0.54), ("", 0.88, 0.12)];
                    let empty = empty_state(&app.data, "", app.data.problem_library.len(), "规则库", "点击右上角「＋ 新增短语」添加常用问题与建议");
                    app.scroll_max = draw_table(ui, target, brush, x0, 126.0, content_w, ch - 158.0, &headers, table_rows, &mut app.scroll, hover_row, &empty, scroll_active, &[]);
                }
                Page::Reports => {
                    let max = page_scroll_max(page, ch);
                    app.scroll = app.scroll.clamp(0, max);
                    app.scroll_max = max;
                    let offset = app.scroll as f32;
                    let clip = D2D_RECT_F { left: 0.0, top: 96.0, right: cw, bottom: ch };
                    target.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
                    let transform = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: -offset };
                    target.SetTransform(&transform);
                    draw_reports(ui, target, brush, x0, content_w, &app.data, app.hover_btn, app.pressed_btn, app.busy);
                    let identity = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 };
                    target.SetTransform(&identity);
                    target.PopAxisAlignedClip();
                    draw_page_scrollbar(target, brush, cw, ch, app.scroll_max, app.scroll, page);
                }
                Page::Settings => {
                    let max = page_scroll_max(page, ch);
                    app.scroll = app.scroll.clamp(0, max);
                    app.scroll_max = max;
                    if app.diag.is_none() {
                        app.diag = Some(collect_diag(&app.data));
                    }
                    let offset = app.scroll as f32;
                    let clip = D2D_RECT_F { left: 0.0, top: 96.0, right: cw, bottom: ch };
                    target.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
                    let transform = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: -offset };
                    target.SetTransform(&transform);
                    if let Some(diag) = app.diag.as_ref() {
                        draw_settings(ui, target, brush, x0, content_w, diag, app.hover_btn, app.pressed_btn, app.theme_mode);
                    }
                    let identity = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 };
                    target.SetTransform(&identity);
                    target.PopAxisAlignedClip();
                    draw_page_scrollbar(target, brush, cw, ch, app.scroll_max, app.scroll, page);
                }
            }
            app.rows_cache = Some(cached);
            draw_focus_overlay(target, brush, &app, cw, ch);
            sync_a11y_snapshot(hwnd, &app, cw, ch);

            let mut status_lifted = false;
            if let Some(label) = app.busy {
                let (tx, ty, tw, th) = toast_rect(ch, x0, content_w, label, false);
                fill_round(target, brush, tx, ty, tw, th, RADIUS_MD, palette().accent_soft);
                stroke_round(target, brush, tx, ty, tw, th, RADIUS_MD, palette().accent, 1.0);
                fill_ellipse(target, brush, tx + 16.0, ty + 15.0, 6.0, 6.0, palette().accent);
                let text = ellipsize(label, tw - 44.0, 11.5);
                draw_text(ui, target, brush, &text, tx + 30.0, ty + 9.0, tw - 42.0, 18.0, &ui.small, palette().accent_ink);
                status_lifted = true;
            }
            if let Some((msg, ok)) = &app.status {
                let (tx, ty, tw, th) = toast_rect(ch, x0, content_w, msg, status_lifted);
                fill_round(target, brush, tx, ty, tw, th, RADIUS_MD, palette().surface);
                stroke_round(target, brush, tx, ty, tw, th, RADIUS_MD, palette().border, 1.0);
                fill_ellipse(target, brush, tx + 16.0, ty + 15.0, 6.0, 6.0, if *ok { palette().success } else { palette().danger });
                let text = ellipsize(msg, tw - 44.0, 11.5);
                draw_text(ui, target, brush, &text, tx + 30.0, ty + 9.0, tw - 42.0, 18.0, &ui.small, palette().text);
            }

        });
        if let Err(e) = target.EndDraw(None, None) {
            note_fmt!("enddraw failed: {e:?}");
            // 目标失效（显卡切换/远程桌面重连）后必须丢弃，让下一帧重建，否则窗口一直空白。
            ui.target = None;
            ui.dc_target = None;
            ui.brush = None;
        } else {
            note("paint done");
        }
        if !FIRST_TRIM_DONE.swap(true, Ordering::Relaxed) {
            trim_working_set();
        }
        // 停止交互 1.2 秒后回收工作集：空闲物理内存降到最低，下一次交互再按需换入。
        let _ = SetTimer(hwnd, 2, 1200, None);
    });
}

fn page_titles(page: Page, data: &Dataset) -> (&'static str, String) {
    if let Some(err) = &data.error {
        return ("无法读取数据", err.clone());
    }
    match page {
        Page::Dashboard => (
            "工作台",
            format!(
                "{} 个项目  ·  {} 栋楼  ·  {} 条隐患",
                data.stats.projects, data.stats.buildings, data.stats.findings
            ),
        ),
        Page::Buildings => ("项目与楼栋", format!("{} 个项目 · {} 栋楼", data.stats.projects, data.stats.buildings)),
        Page::Inspections => ("巡检记录", format!("{} 条月度巡检 · 按日期倒序", data.stats.inspections)),
        Page::Tenants => {
            let issues: usize = data.visits.iter().map(|v| v.issues.len()).sum();
            (
                "承租单位",
                format!(
                    "{} 家单位 · {} 条走访 · {} 条问题",
                    data.stats.tenants,
                    data.visits.len(),
                    issues
                ),
            )
        }
        Page::Ledger => (
            "隐患台账",
            format!("{} 行 · 隔离待确认 {} 行", data.stats.ledger, data.stats.quarantine),
        ),
        Page::Library => (
            "规则库",
            format!(
                "{} 条高频短语 · {} 条备注常用语（点击列表可编辑）",
                data.problem_library.len(),
                data.note_library.len()
            ),
        ),
        Page::Reports => ("报告导出", "导出报表与备份数据，文件保存在程序目录".to_string()),
        Page::Settings => ("设置", "数据、版本与存储位置".to_string()),
    }
}

#[derive(Clone, Default)]
struct MonthStat {
    month: String,
    total: usize,
    done: usize,
    /// 已配置但还没录入的楼栋名。
    missing: Vec<String>,
    abnormal: usize,
    findings: usize,
    photos: usize,
    /// 异常主要涉及的系统（数量从高到低）。
    top_systems: Vec<(String, usize)>,
}

/// 各月明细：按楼栋数、已录/未录、异常条数、照片数汇总（忽略名单只影响统计，不动记录）。
fn monthly_stats(data: &Dataset) -> Vec<MonthStat> {
    let mut months: Vec<String> = data
        .inspections
        .iter()
        .map(|r| r.month.clone())
        .filter(|m| !m.is_empty())
        .collect();
    months.sort();
    months.dedup();
    let mut out = Vec::new();
    for month in months {
        let active: Vec<(&str, &str)> = data
            .buildings
            .iter()
            .filter(|b| !data.ignored_contains_id(&month, &b.id, true))
            .map(|b| (b.id.as_str(), b.name.as_str()))
            .collect();
        let mut recorded: Vec<&str> = Vec::new();
        let mut abnormal = 0usize;
        let mut findings = 0usize;
        let mut photos = 0usize;
        let mut sys: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
        for row in data.inspections.iter().filter(|r| r.month == month) {
            if data.ignored_contains_id(&month, &row.building_id, true) {
                continue;
            }
            if active.iter().any(|(id, _)| *id == row.building_id)
                && !recorded.contains(&row.building_id.as_str())
            {
                recorded.push(row.building_id.as_str());
            }
            let count = row.finding_count();
            findings += count;
            if count > 0 {
                abnormal += 1;
            }
            photos += row.photos;
            for system in &row.systems {
                if !system.findings.is_empty() {
                    *sys.entry(system.name.clone()).or_insert(0) += system.findings.len();
                }
            }
        }
        let missing: Vec<String> = active
            .iter()
            .filter(|(id, _)| !recorded.contains(id))
            .map(|(_, name)| name.to_string())
            .collect();
        let mut top_systems: Vec<(String, usize)> = sys.into_iter().collect();
        top_systems.sort_by_cached_key(|a| (std::cmp::Reverse(a.1), crate::sort::natural(&a.0)));
        top_systems.truncate(3);
        out.push(MonthStat {
            month,
            total: active.len(),
            done: recorded.len(),
            missing,
            abnormal,
            findings,
            photos,
            top_systems,
        });
    }
    out
}

fn dashboard_rows(data: &Dataset) -> Vec<Vec<Cell>> {
    monthly_stats(data)
        .into_iter()
        .rev()
        .map(|m| {
            let mark = |x: &str| if x == "x" { Cell::muted("—") } else { Cell::text(x) };
            let _ = mark;
            vec![
                Cell::text(&m.month),
                Cell::muted(format!("{} / {}", m.done, m.total)),
                if m.missing.is_empty() {
                    Cell::muted("—")
                } else {
                    Cell::warn(format!("{}", m.missing.len()))
                },
                if m.findings > 0 {
                    Cell::bad(format!("{}", m.findings))
                } else {
                    Cell::muted("0")
                },
                Cell::muted(format!("{}", m.photos)),
            ]
        })
        .collect()
}

fn building_rows(data: &Dataset) -> Vec<Vec<Cell>> {
    data.buildings
        .iter()
        .map(|b| {
            vec![
                Cell::text(&b.name),
                Cell::muted(&b.project),
                Cell::muted(format!("{}", b.systems.len())),
                if b.findings > 0 { Cell::bad(format!("{}", b.findings)) } else { Cell::muted("0") },
                Cell::muted(format!("{}", b.photos)),
            ]
        })
        .collect()
}

fn inspection_rows(data: &Dataset, query: &str, month: &str) -> Vec<Vec<Cell>> {
    filter_inspections(data, query, month)
        .into_iter()
        .map(|r| {
            vec![
                Cell::text(&r.building),
                Cell::muted(&r.month),
                Cell::muted(&r.date),
                Cell::muted(format!("{}", r.systems.len())),
                if r.finding_count() > 0 { Cell::bad(format!("{} 项", r.finding_count())) } else { Cell::muted("0") },
                Cell::muted(format!("{}", r.photos)),
                Cell::muted(&r.handling),
            ]
        })
        .collect()
}

/// 承租列表行：已走访用真实记录；某月还没走访的单位补一条「未检查」占位行。
#[derive(Clone)]
struct TenantListRow {
    /// None = 该单位这个月还没有走访记录。
    visit_id: Option<String>,
    tenant: String,
    month: String,
    date: String,
    status: String,
    advice: String,
    issues: Vec<String>,
    photos: usize,
    custom: bool,
}

fn tenant_list_rows(data: &Dataset, month: &str) -> Vec<TenantListRow> {
    let mut out: Vec<TenantListRow> = Vec::new();
    let months: Vec<String> = if month.is_empty() {
        let mut set: Vec<String> = data.visits.iter().map(|v| v.month.clone()).collect();
        set.sort();
        set.dedup();
        set.reverse();
        set
    } else {
        vec![month.to_string()]
    };
    for m in &months {
        let mut visited: Vec<String> = Vec::new();
        for visit in data.visits.iter().filter(|v| &v.month == m) {
            visited.push(visit.tenant.clone());
            out.push(TenantListRow {
                visit_id: Some(visit.id.clone()),
                tenant: visit.tenant.clone(),
                month: visit.month.clone(),
                date: visit.date.clone(),
                status: visit.status.clone(),
                advice: visit.advice.clone(),
                issues: visit.issues.iter().map(|i| i.desc.clone()).collect(),
                photos: visit.photos,
                custom: visit.custom,
            });
        }
        for name in &data.tenant_names {
            if !visited.contains(name) {
                out.push(TenantListRow {
                    visit_id: None,
                    tenant: name.clone(),
                    month: m.clone(),
                    date: String::new(),
                    status: "未检查".to_string(),
                    advice: String::new(),
                    issues: Vec::new(),
                    photos: 0,
                    custom: false,
                });
            }
        }
    }
    let rank: std::collections::BTreeMap<&str, usize> = data
        .tenant_names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    out.sort_by(|a, b| {
        b.month.cmp(&a.month).then_with(|| {
            match (rank.get(a.tenant.as_str()), rank.get(b.tenant.as_str())) {
                (Some(ra), Some(rb)) => ra.cmp(rb),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => crate::sort::natural(&a.tenant).cmp(&crate::sort::natural(&b.tenant)),
            }
        })
    });
    out
}

fn filter_visits<'a>(data: &'a Dataset, query: &str, month: &str) -> Vec<&'a TenantVisitRow> {
    let query = query.trim().to_lowercase();
    data.visits
        .iter()
        .filter(|v| month.is_empty() || v.month == month)
        .filter(|v| {
            matches_query(&[&v.tenant, &v.month, &v.date, &v.status, &v.advice], &query)
                || v.issues.iter().any(|issue| issue.desc.to_lowercase().contains(&query))
        })
        .collect()
}

fn tenant_list_filtered(data: &Dataset, query: &str, month: &str) -> Vec<TenantListRow> {
    let query = query.trim().to_lowercase();
    tenant_list_rows(data, month)
        .into_iter()
        .filter(|row| {
            matches_query(
                &[&row.tenant, &row.month, &row.date, &row.status, &row.advice],
                &query,
            ) || row
                .issues
                .iter()
                .any(|issue| issue.to_lowercase().contains(&query))
        })
        .collect()
}

/// 表格单元格只显示单行：把多行整改建议压成一行，避免只看到第一行。
fn flatten_multiline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut sep = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str(if trimmed.starts_with(|c: char| c.is_ascii_digit()) { "  " } else { "；" });
        }
        out.push_str(trimmed);
        let _ = &sep;
    }
    out
}

fn visit_rows(data: &Dataset, query: &str, month: &str) -> Vec<Vec<Cell>> {
    tenant_list_filtered(data, query, month)
        .into_iter()
        .map(|v| {
            let status_text = if v.status.is_empty() { "未检查" } else { v.status.as_str() };
            let status_cell = match v.status.as_str() {
                "正常" => Cell::ok("正常"),
                "异常" => Cell::bad("异常"),
                _ => Cell::warn(status_text),
            };
            vec![
                Cell::text(&v.tenant),
                Cell::muted(&v.month),
                Cell::muted(if v.date.is_empty() { "—".into() } else { v.date.clone() }),
                status_cell,
                if v.issues.is_empty() {
                    Cell::muted("0")
                } else {
                    Cell::bad(format!("{}", v.issues.len()))
                },
                Cell::muted(&flatten_multiline(&v.advice)),
            ]
        })
        .collect()
}

fn library_rows(data: &Dataset) -> Vec<Vec<Cell>> {
    data.problem_library
        .iter()
        .map(|(phrase, advice)| {
            vec![
                Cell::text(phrase),
                Cell::muted(if advice.is_empty() { "—".into() } else { advice.clone() }),
                Cell::muted("编辑"),
            ]
        })
        .collect()
}

fn ledger_rows(data: &Dataset, query: &str, month: &str) -> Vec<Vec<Cell>> {
    filter_ledger(data, query, month)
        .into_iter()
        .map(|r| {
            vec![
                Cell::text(&r.building),
                Cell::muted(&r.month),
                Cell::muted(&r.system),
                Cell::text(&r.desc),
                Cell::muted(if r.found_date.is_empty() { "—".into() } else { r.found_date.clone() }),
                Cell::muted(if r.remark.is_empty() { "—".into() } else { r.remark.clone() }),
                Cell::muted(if r.repairer.is_empty() { "—".into() } else { r.repairer.clone() }),
                if r.close_date.is_empty() { Cell::warn("未销号") } else { Cell::ok(&r.close_date) },
                if r.source_deleted {
                    Cell::warn(match r.source_kind {
                        data::LedgerSource::Fire => "楼栋·已删",
                        data::LedgerSource::Tenant => "承租·已删",
                        data::LedgerSource::Manual => "手工",
                    })
                } else {
                    Cell::muted(r.source_kind.label())
                },
            ]
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
/// 首页「本月录入进度」：进度条 + 未录楼栋 + 异常主要涉及系统。
unsafe fn draw_dashboard_progress(
    ui: &Ui,
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x0: f32,
    content_w: f32,
    data: &Dataset,
) {
    let y = 266.0;
    let h = 88.0;
    fill_round(target, brush, x0, y, content_w, h, RADIUS_LG, palette().surface);
    stroke_round(target, brush, x0, y, content_w, h, RADIUS_LG, palette().border_soft, 1.0);
    let stats = monthly_stats(data);
    let Some(latest) = stats.last() else {
        let text = ellipsize("还没有巡检记录：到「巡检记录」页点「＋ 新增巡检」开始录入本月巡检。", (content_w - 48.0).max(80.0), 13.5);
        draw_text(ui, target, brush, &text, x0 + 24.0, y, content_w - 48.0, h, &ui.body, palette().muted);
        return;
    };
    let pct = if latest.total > 0 {
        ((latest.done.min(latest.total)) as f32 / latest.total as f32 * 100.0).round() as u32
    } else {
        0
    };
    let title = format!("{} 录入进度", latest.month);
    draw_text(ui, target, brush, &title, x0 + 24.0, y + 12.0, 200.0, 22.0, &ui.h2, palette().text);
    let count_text = format!("{} / {} 栋（{}%）", latest.done.min(latest.total), latest.total, pct);
    let count_w = 190.0;
    draw_text(ui, target, brush, &count_text, x0 + content_w - 24.0 - count_w, y + 12.0, count_w, 22.0, &ui.chip, palette().muted);
    // 进度条
    let bar_x = x0 + 24.0;
    let bar_y = y + 42.0;
    let bar_w = (content_w - 48.0).max(80.0);
    fill_round(target, brush, bar_x, bar_y, bar_w, 10.0, 5.0, palette().table_head);
    let fill_w = (bar_w * (pct.min(100) as f32 / 100.0)).max(if pct > 0 { 10.0 } else { 0.0 });
    if fill_w > 0.0 {
        fill_round(
            target,
            brush,
            bar_x,
            bar_y,
            fill_w.min(bar_w),
            10.0,
            5.0,
            if latest.missing.is_empty() { palette().success } else { palette().accent },
        );
    }
    // 底部说明：左「未录楼栋」右「异常主要涉及」
    let left_w = (content_w - 48.0) * 0.56;
    let note = if latest.total == 0 {
        "还没有楼栋基础信息：到「项目与楼栋」页新增楼栋".to_string()
    } else if latest.missing.is_empty() {
        format!("全部 {} 栋楼都已录入，可以到「报告导出」页导出 Word 报告了", latest.total)
    } else {
        let shown: Vec<&str> = latest.missing.iter().take(5).map(|n| n.as_str()).collect();
        if latest.missing.len() > shown.len() {
            format!(
                "还有 {} 栋未录入：{} 等",
                latest.missing.len(),
                shown.join("、")
            )
        } else {
            format!("还有 {} 栋未录入：{}", latest.missing.len(), shown.join("、"))
        }
    };
    let note_text = ellipsize(&note, left_w, 11.5);
    draw_text(
        ui,
        target,
        brush,
        &note_text,
        x0 + 24.0,
        y + 58.0,
        left_w,
        22.0,
        &ui.small,
        if latest.missing.is_empty() && latest.total > 0 { palette().muted } else { palette().muted },
    );
    let right_x = x0 + 24.0 + left_w + 16.0;
    let right_w = (x0 + content_w - 24.0 - right_x).max(60.0);
    let top_text = if latest.top_systems.is_empty() {
        "异常主要涉及：无".to_string()
    } else {
        format!(
            "异常主要涉及：{}",
            latest
                .top_systems
                .iter()
                .map(|(n, c)| format!("{n}({c})"))
                .collect::<Vec<_>>()
                .join("、")
        )
    };
    let top_ell = ellipsize(&top_text, right_w, 11.5);
    draw_text(ui, target, brush, &top_ell, right_x, y + 58.0, right_w, 22.0, &ui.small, palette().warn);
}

unsafe fn draw_table(
    ui: &Ui,
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    headers: &[(&str, f32, f32)],
    rows: &[Vec<Cell>],
    scroll: &mut i32,
    hover_row: Option<usize>,
    empty: &EmptyState,
    scroll_active: bool,
    selected_rows: &[usize],
) -> i32 {
    let header_h = 34.0;
    let body_top = y + 54.0 + header_h;
    let body_h = (y + h - 14.0 - body_top).max(0.0);
    let total = rows.len() as f32 * ROW_H;
    let max = (total - body_h).max(0.0) as i32;
    let s = (*scroll).clamp(0, max);
    *scroll = s;

    let row_w = w - 40.0;
    let row_x = x + 20.0;
    let usable_w = (row_w - 28.0).max(40.0);
    fill_round(target, brush, row_x, y + 54.0, row_w, header_h, RADIUS_SM, palette().table_head);
    for (label, start, width) in headers {
        let col_x = row_x + 14.0 + usable_w * start;
        let col_w = (usable_w * width - 4.0).max(8.0);
        let head_text = ellipsize(label, col_w, 11.5);
        draw_text(ui, target, brush, &head_text, col_x, y + 54.0, col_w, header_h, &ui.table_head, palette().muted);
    }

    let clip = D2D_RECT_F { left: row_x, top: body_top, right: row_x + row_w, bottom: y + h - 14.0 };
    target.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
    if rows.is_empty() {
        let cx = row_x + row_w / 2.0;
        let area_h = (y + h - 14.0 - body_top).max(80.0);
        let cy = body_top + ((area_h - 112.0) / 2.0).max(8.0);
        fill_ellipse(target, brush, cx - 24.0, cy, 48.0, 48.0, palette().table_head);
        stroke_ellipse(target, brush, cx - 9.0, cy + 12.0, 14.0, 14.0, palette().subtle, 1.7);
        stroke_line(target, brush, cx + 3.0, cy + 24.0, cx + 10.0, cy + 31.0, palette().subtle, 1.7);
        let empty_title = ellipsize(&empty.title, (row_w - 80.0).max(40.0), 15.0);
        let empty_desc = ellipsize(&empty.desc, (row_w - 60.0).max(40.0), 11.5);
        draw_text(ui, target, brush, &empty_title, row_x, cy + 60.0, row_w, 24.0, &ui.empty_title, palette().muted);
        draw_text(ui, target, brush, &empty_desc, row_x + 20.0, cy + 86.0, (row_w - 40.0).max(40.0), 20.0, &ui.chip, palette().subtle);
    }
    let mut ry = body_top - s as f32;
    for (row_index, cells) in rows.iter().enumerate() {
        if ry + ROW_H < body_top {
            ry += ROW_H;
            continue;
        }
        if ry > y + h - 10.0 {
            break;
        }
        if hover_row == Some(row_index) {
            fill_round(target, brush, row_x + 4.0, ry + 2.0, row_w - 8.0, ROW_H - 4.0, RADIUS_SM, palette().table_row_hover);
            fill_round(target, brush, row_x + 4.0, ry + 9.0, 3.0, ROW_H - 18.0, 1.5, palette().accent);
        }
        if selected_rows.contains(&row_index) {
            fill_round(target, brush, row_x + 4.0, ry + 2.0, row_w - 8.0, ROW_H - 4.0, RADIUS_SM, palette().accent_soft);
            stroke_round(target, brush, row_x + 4.0, ry + 2.0, row_w - 8.0, ROW_H - 4.0, RADIUS_SM, palette().accent, 1.0);
            fill_round(target, brush, row_x + 4.0, ry + 9.0, 3.0, ROW_H - 18.0, 1.5, palette().accent);
        }
        for (index, cell) in cells.iter().enumerate() {
            let (_, start, width) = headers.get(index).copied().unwrap_or(("", 0.0, 1.0));
            let col_x = row_x + 14.0 + usable_w * start;
            let col_w = usable_w * width;
            match cell.kind {
                CellKind::Ok | CellKind::Bad | CellKind::Warn => {
                    let max_pill = (col_w - 4.0).max(24.0);
                    let min_pill = max_pill.min(54.0);
                    let pill_w = (cell.text.chars().count() as f32 * 11.0 + 38.0)
                        .clamp(min_pill, max_pill);
                    draw_pill(ui, target, brush, col_x, ry + 11.0, pill_w, 24.0, cell.kind, &cell.text);
                }
                CellKind::Muted | CellKind::Text => {
                    let cell_clip = D2D_RECT_F {
                        left: col_x,
                        top: ry,
                        right: (col_x + col_w - 6.0).max(col_x + 1.0),
                        bottom: ry + ROW_H,
                    };
                    target.PushAxisAlignedClip(&cell_clip, D2D1_ANTIALIAS_MODE_ALIASED);
                    let fg = if matches!(cell.kind, CellKind::Muted) { palette().muted } else { palette().text };
                    let text = ellipsize(&cell.text, col_w - 8.0, 13.5);
                    draw_text(ui, target, brush, &text, col_x, ry + 11.0, col_w, 24.0, &ui.body, fg);
                    target.PopAxisAlignedClip();
                }
            }
        }
        fill_rect(target, brush, row_x, ry + ROW_H - 1.0, row_w, 1.0, palette().border_soft);
        ry += ROW_H;
    }
    target.PopAxisAlignedClip();

    if max > 0 {
        let track_x = row_x + row_w - 6.0;
        let track_top = body_top + 4.0;
        let track_h = (body_h - 10.0).max(24.0);
        fill_round(target, brush, track_x, track_top, 6.0, track_h, 3.0, if scroll_active { palette().border } else { palette().border_soft });
        let ratio = body_h / total;
        let thumb_h = (track_h * ratio).clamp(14.0_f32.min(track_h), track_h);
        let progress = if max > 0 { s as f32 / max as f32 } else { 0.0 };
        let thumb_y = track_top + (track_h - thumb_h) * progress;
        fill_round(target, brush, track_x, thumb_y, 6.0, thumb_h, 3.0, if scroll_active { palette().accent } else { palette().scrollbar });
    }
    max
}

unsafe fn draw_panel(
    ui: &Ui,
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    title: &str,
    count: usize,
) {
    fill_round(target, brush, x, y, w, h, RADIUS_XL, palette().surface);
    stroke_round(target, brush, x, y, w, h, RADIUS_XL, palette().border_soft, 1.0);
    let badge = format!("{count} 条");
    let badge_w = text_width_estimate(&badge, 11.5) + 26.0;
    let title_w = (w - 24.0 - badge_w - 64.0).max(60.0);
    let title_text = ellipsize(title, title_w, 17.0);
    draw_text(ui, target, brush, &title_text, x + 24.0, y + 18.0, title_w, 26.0, &ui.h2, palette().text);
    fill_round(target, brush, x + w - 24.0 - badge_w, y + 18.0, badge_w, 24.0, RADIUS_LG, palette().table_head);
    draw_text(ui, target, brush, &badge, x + w - 24.0 - badge_w, y + 18.0, badge_w, 24.0, &ui.pill, palette().muted);
}

unsafe fn draw_stats(
    ui: &Ui,
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    content_w: f32,
    stats: &Stats,
) {
    let cards = [
        ("项目", stats.projects.to_string(), "在管项目".to_string(), 0usize, palette().accent_ink, palette().accent_soft),
        ("楼栋", stats.buildings.to_string(), "全部已建档".to_string(), 1, palette().blue, palette().blue_bg),
        ("隐患", stats.findings.to_string(), format!("来自 {} 次巡检", stats.inspections), 2, palette().accent_ink, palette().accent_soft),
        ("待确认", stats.quarantine.to_string(), "台账隔离待核".to_string(), 3, palette().warn, palette().warn_bg),
    ];
    let gap = SPACE_SM;
    let card_w = (content_w - gap * 3.0) / 4.0;
    for (i, (label, value, note, kind, fg, bg)) in cards.iter().enumerate() {
        let cx = x + i as f32 * (card_w + gap);
        fill_round(target, brush, cx, 126.0, card_w, 128.0, RADIUS_LG, palette().surface);
        stroke_round(target, brush, cx, 126.0, card_w, 128.0, RADIUS_LG, palette().border_soft, 1.0);
        let label_text = ellipsize(label, (card_w - 80.0).max(24.0), 11.5);
        draw_text(ui, target, brush, &label_text, cx + 20.0, 146.0, card_w - 80.0, 18.0, &ui.stat_label, palette().muted);
        fill_round(target, brush, cx + card_w - 54.0, 142.0, 34.0, 34.0, RADIUS_MD, *bg);
        draw_stat_icon(target, brush, *kind, cx + card_w - 45.0, 151.0, *fg);
        let value_text = ellipsize(value, (card_w - 40.0).max(20.0), 28.0);
        let note_text = ellipsize(note, (card_w - 40.0).max(20.0), 11.5);
        draw_text(ui, target, brush, &value_text, cx + 20.0, 168.0, card_w - 40.0, 48.0, &ui.stat, palette().text);
        draw_text(ui, target, brush, &note_text, cx + 20.0, 218.0, card_w - 40.0, 18.0, &ui.small, if *kind == 3 { palette().warn } else { palette().subtle });
    }
}


fn outputs_button_rect(x0: f32, content_w: f32) -> (f32, f32, f32, f32) {
    (x0 + content_w - 116.0, 1060.0, 116.0, 32.0)
}

/// 报告页标题右侧「工具」一排：回收站 / 照片包 / 运行日志（与导出区同级，不用滚动）。
fn tools_button_rect(index: usize, _x0: f32, content_w: f32) -> (f32, f32, f32, f32) {
    let cw = SIDEBAR_W + PAD * 2.0 + content_w;
    if header_narrow(Page::Reports, cw) {
        return narrow_row_rects(cw, &[104.0, 104.0, 104.0], 4.0)[index];
    }
    let w = 118.0;
    let gap = 8.0;
    let total = w * 3.0 + gap * 2.0;
    let start = SIDEBAR_W + PAD + content_w - total;
    (start + index as f32 * (w + gap), 34.0, w, 40.0)
}

fn collect_diag(data: &Dataset) -> DiagInfo {
    let issues: usize = data.visits.iter().map(|v| v.issues.len()).sum();
    let overview_rows = vec![
        (
            "项目 / 楼栋".to_string(),
            format!("{} / {}", data.stats.projects, data.stats.buildings),
        ),
        (
            "巡检 / 隐患".to_string(),
            format!("{} / {}", data.stats.inspections, data.stats.findings),
        ),
        (
            "台账 / 待确认".to_string(),
            format!("{} / {}", data.stats.ledger, data.stats.quarantine),
        ),
        (
            "承租走访 / 问题".to_string(),
            format!("{} / {}", data.visits.len(), issues),
        ),
        (
            "照片".to_string(),
            format!(
                "{} 张 · {:.1} MB",
                data.stats.photos,
                data.stats.photo_bytes as f64 / 1048576.0
            ),
        ),
    ];
    let db_path = data.dir.parent().unwrap_or(&data.dir).join("itm.db");
    let db_mb = fs::metadata(&db_path)
        .map(|m| m.len() as f64 / 1048576.0)
        .unwrap_or(0.0);
    let ops = data
        .store
        .as_ref()
        .and_then(|store| store.op_count().ok())
        .unwrap_or(0);
    let data_dir_display = std::fs::canonicalize(&data.dir)
        .map(|path| {
            let text = path.display().to_string();
            text.strip_prefix("\\")
                .and_then(|rest| rest.strip_prefix("\\?\\"))
                .map(|rest| rest.to_string())
                .unwrap_or(text)
        })
        .unwrap_or_else(|_| data.dir.display().to_string());
    let ops_text = match data.store.as_ref().and_then(|store| store.op_count().ok()) {
        Some(_) => format!("{ops} 条操作"),
        None => "—".to_string(),
    };
    let status_text = if let Some(err) = &data.store_error {
        format!("数据库异常：{err}")
    } else if let Some(err) = &data.error {
        format!("数据读取失败：{err}")
    } else if !data.warnings.is_empty() {
        format!("{} 条数据告警：{}", data.warnings.len(), data.warnings.join("；"))
    } else {
        "正常".to_string()
    };
    let storage_rows = vec![
        (
            "版本 / 存储".to_string(),
            format!("v{} · WAL · schema v{}", env!("CARGO_PKG_VERSION"), itm_store::SCHEMA_VERSION),
        ),
        ("数据目录".to_string(), data_dir_display),
        ("数据库".to_string(), format!("{db_mb:.1} MB · {ops_text}")),
        ("运行状态".to_string(), status_text),
        (
            "运行内存".to_string(),
            format!("WS {:.1} MB", working_set_mb()),
        ),
    ];
    DiagInfo {
        overview_rows,
        storage_rows,
        conflict_count: data.conflicts.len(),
    }
}

fn report_card_metrics(index: usize, x0: f32, content_w: f32) -> (f32, f32, f32, f32) {
    let gap = SPACE_SM;
    let card_w = (content_w - gap * 2.0) / 3.0;
    let row = index / 3;
    let col = index % 3;
    let cx = x0 + col as f32 * (card_w + gap);
    let cy = 126.0 + row as f32 * (192.0 + gap);
    (cx, cy, card_w, 192.0)
}

fn report_button_rect(index: usize, x0: f32, content_w: f32) -> (f32, f32, f32, f32) {
    let (cx, cy, card_w, card_h) = report_card_metrics(index, x0, content_w);
    let w = (card_w - 40.0).max(64.0);
    (cx + 20.0, cy + card_h - 46.0, w, 34.0)
}

fn backup_button_rect(index: usize, x0: f32, content_w: f32) -> (f32, f32, f32, f32) {
    let (w, gap) = if index == 0 { (150.0, 12.0) } else { (132.0, 0.0) };
    let right = x0 + content_w - 24.0;
    let primary_x = right - 132.0;
    if index == 0 {
        (primary_x - gap - w, 960.0, w, 40.0)
    } else {
        (primary_x, 960.0, w, 40.0)
    }
}

fn settings_button_rect(index: usize, x0: f32, content_w: f32) -> (f32, f32, f32, f32) {
    let widths = [132.0, 116.0, 116.0];
    let gap = 10.0;
    let total: f32 = widths.iter().sum::<f32>() + gap * 2.0;
    let mut x = x0 + content_w - 24.0 - total;
    for i in 0..index {
        x += widths[i] + gap;
    }
    (x, 600.0, widths[index], 40.0)
}

/// 设置页底部「数据体检与备份」卡片按钮：0 = 检查测试残留，1 = 备份另存为，2 = 冲突收件箱。
fn extra_button_rect(index: usize, x0: f32, content_w: f32) -> (f32, f32, f32, f32) {
    let right = x0 + content_w - 24.0;
    match index {
        0 => (right - 160.0, 844.0, 160.0, 40.0),
        1 => (right - 160.0 - 12.0 - 160.0, 844.0, 160.0, 40.0),
        _ => (right - 160.0 - 12.0 - 160.0 - 12.0 - 160.0, 844.0, 160.0, 40.0),
    }
}

fn update_button_rect(x0: f32, content_w: f32) -> (f32, f32, f32, f32) {
    (x0 + content_w - 24.0 - 150.0, 720.0, 150.0, 40.0)
}

fn online_update_button_rect(x0: f32, content_w: f32) -> (f32, f32, f32, f32) {
    (x0 + content_w - 24.0 - 150.0 - 12.0 - 150.0, 720.0, 150.0, 40.0)
}

fn find_update_package(root: &Path) -> Result<PathBuf, String> {
    let updates = root.join("updates");
    let entries = fs::read_dir(&updates)
        .map_err(|_| "找不到 updates 目录，请先把更新包文件夹放到程序目录 updates/ 下".to_string())?;
    let mut candidates: Vec<(Option<SystemTime>, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with('.') || name == "rollback" {
            continue;
        }
        if path.join("manifest.txt").is_file() && path.join("manifest.sig").is_file() {
            let modified = fs::metadata(&path).and_then(|m| m.modified()).ok();
            candidates.push((modified, path));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    candidates
        .pop()
        .map(|(_, path)| path)
        .ok_or_else(|| "updates/ 里没有找到更新包（需包含 manifest.txt 与 manifest.sig）".to_string())
}

fn working_set_mb() -> f64 {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    unsafe {
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        match GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) {
            Ok(()) => counters.WorkingSetSize as f64 / 1048576.0,
            Err(_) => 0.0,
        }
    }
}

fn sync_button_rect(x0: f32, content_w: f32) -> (f32, f32, f32, f32) {
    (x0 + content_w - 176.0, 34.0, 176.0, 40.0)
}

fn theme_button_rect(index: usize, x0: f32, content_w: f32) -> (f32, f32, f32, f32) {
    let widths = [104.0, 76.0, 76.0];
    let gap = 8.0;
    let total: f32 = widths.iter().sum::<f32>() + gap * 2.0;
    let mut x = x0 + content_w - 24.0 - total;
    for i in 0..index {
        x += widths[i] + gap;
    }
    (x, 482.0, widths[index], 36.0)
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_reports(
    ui: &Ui,
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x0: f32,
    content_w: f32,
    data: &Dataset,
    hover_btn: Option<u8>,
    pressed: Option<u8>,
    busy: Option<&'static str>,
) {
    let ledger_rows = data.ledger.len();
    let inspection_rows = data.inspections.len();
    let tenant_rows = data.visits.len();
    let tenant_abnormal = data.visits.iter().filter(|v| v.status == "异常").count();
    let tenant_ledger = data
        .visits
        .iter()
        .filter(|v| v.status == "异常")
        .map(|v| v.issues.len())
        .sum::<usize>();
    // 卡片顺序必须与 on_click / hit_test / hit_rect / focus_meta 的 10+index 编号一致。
    let cards = [
        ("XLSX", "隐患台账 Excel", "6 列 · 与导入模板一致", format!("{ledger_rows} 行")),
        ("DOCX", "巡检记录 Word", "逐栋系统与异常明细", format!("{inspection_rows} 栋次")),
        ("DOCX", "承租单位走访报告", "逐户状态 · 问题 · 建议", format!("{tenant_rows} 户")),
        ("DOCX", "承租隐患台账 Word", "12 列 · 横版 A4 · 仿宋", format!("{tenant_ledger} 条")),
        ("XLSX", "承租隐患台账 Excel", "12 列 · 横版 A4", format!("{tenant_ledger} 条")),
        ("CSV", "隐患台账 CSV", "完整台账 · 含销号", format!("{ledger_rows} 行")),
        ("CSV", "巡检记录 CSV", "月度巡检汇总", format!("{inspection_rows} 条")),
        ("DOCX", "Word 台账", "A4 表格 · 表头重复", format!("{ledger_rows} 行")),
    ];
    let disabled = busy.is_some();
    for (i, (ext, title, desc, count)) in cards.iter().enumerate() {
        let code = 10u8 + i as u8;
        let (cx, cy, card_w, card_h) = report_card_metrics(i, x0, content_w);
        fill_round(target, brush, cx, cy, card_w, card_h, RADIUS_LG, palette().surface);
        stroke_round(target, brush, cx, cy, card_w, card_h, RADIUS_LG, palette().border_soft, 1.0);
        fill_round(target, brush, cx + 20.0, cy + 18.0, 42.0, 42.0, RADIUS_MD, palette().accent_soft);
        draw_text(ui, target, brush, ext, cx + 20.0, cy + 18.0, 42.0, 42.0, &ui.pill, palette().accent_ink);
        let count_w = (card_w - 94.0).max(12.0);
        let count_text = ellipsize(count, count_w, 11.5);
        draw_text(ui, target, brush, &count_text, cx + 74.0, cy + 18.0, count_w, 42.0, &ui.pill, palette().subtle);
        let title_text = ellipsize(title, (card_w - 40.0).max(40.0), 17.0);
        let desc_text = ellipsize(desc, (card_w - 40.0).max(40.0), 11.5);
        draw_text(ui, target, brush, &title_text, cx + 20.0, cy + 72.0, card_w - 40.0, 26.0, &ui.h2, palette().text);
        draw_text(ui, target, brush, &desc_text, cx + 20.0, cy + 100.0, card_w - 40.0, 18.0, &ui.small, palette().muted);
        let (bx, by, bw, bh) = report_button_rect(i, x0, content_w);
        let hovered = hover_btn == Some(code);
        let down = pressed == Some(code);
        let (bg, border, fg) = if disabled {
            (palette().surface_alt, palette().border_soft, palette().subtle)
        } else if hovered || down {
            (
                if down { palette().accent_dark } else { palette().accent },
                palette().accent,
                palette().white,
            )
        } else {
            (palette().surface, palette().border, palette().accent_ink)
        };
        fill_round(target, brush, bx, by, bw, bh, RADIUS_MD, bg);
        stroke_round(target, brush, bx, by, bw, bh, RADIUS_MD, border, 1.0);
        draw_text(ui, target, brush, "导出  →", bx, by, bw, bh, &ui.button, fg);
    }

    fill_round(target, brush, x0, 912.0, content_w, 142.0, RADIUS_LG, palette().surface);
    stroke_round(target, brush, x0, 912.0, content_w, 142.0, RADIUS_LG, palette().border_soft, 1.0);
    fill_round(target, brush, x0 + 24.0, 932.0, 42.0, 42.0, RADIUS_MD, palette().success_bg);
    stroke_ellipse(target, brush, x0 + 36.0, 944.0, 18.0, 18.0, palette().success, 1.6);
    stroke_line(target, brush, x0 + 40.0, 953.0, x0 + 44.0, 957.0, palette().success, 1.6);
    stroke_line(target, brush, x0 + 44.0, 957.0, x0 + 51.0, 948.0, palette().success, 1.6);
    let btn_left = backup_button_rect(0, x0, content_w).0;
    let text_w = (btn_left - (x0 + 82.0) - 16.0).max(80.0);
    let backup_title = ellipsize("数据备份", (content_w - 330.0).max(120.0), 17.0);
    draw_text(ui, target, brush, &backup_title, x0 + 82.0, 930.0, (content_w - 330.0).max(120.0), 26.0, &ui.h2, palette().text);
    let backup_note = ellipsize("数据库、导入数据、照片（不含设备身份），保存在 backups/", text_w, 11.5);
    draw_text(ui, target, brush, &backup_note, x0 + 82.0, 960.0, text_w, 20.0, &ui.small, palette().muted);
    let backup_note2 = ellipsize("恢复会覆盖数据库、导入文件、照片；不覆盖本机设备身份，会二次确认", text_w, 11.5);
    draw_text(ui, target, brush, &backup_note2, x0 + 82.0, 984.0, text_w, 20.0, &ui.small, palette().subtle);

    let (rx, ry, rw, rh) = backup_button_rect(0, x0, content_w);
    let restore_hot = hover_btn == Some(21) || pressed == Some(21);
    fill_round(target, brush, rx, ry, rw, rh, RADIUS_MD, if disabled { palette().surface_alt } else if restore_hot { palette().surface_alt } else { palette().surface });
    stroke_round(target, brush, rx, ry, rw, rh, RADIUS_MD, if disabled { palette().border_soft } else if restore_hot { palette().accent } else { palette().border }, 1.0);
    draw_text(ui, target, brush, "恢复最近备份", rx, ry, rw, rh, &ui.button, if disabled { palette().subtle } else { palette().text });
    let (bx, by, bw, bh) = backup_button_rect(1, x0, content_w);
    let backup_hot = hover_btn == Some(20) || pressed == Some(20);
    let down = pressed == Some(20);
    let (bg, fg) = if disabled {
        (palette().surface_alt, palette().subtle)
    } else if down {
        (palette().accent_dark, palette().white)
    } else if backup_hot {
        (palette().accent_dark, palette().white)
    } else {
        (palette().accent, palette().white)
    };
    fill_round(target, brush, bx, by, bw, bh, RADIUS_MD, bg);
    draw_text(ui, target, brush, "立即备份", bx, by, bw, bh, &ui.button, fg);

    let info_y = 1108.0;
    let note_y = 1066.0;
    draw_text(ui, target, brush, "导出位置   程序目录 / outputs", x0, note_y + 6.0, 300.0, 20.0, &ui.small, palette().subtle);
    let (ox, oy, ow, oh) = outputs_button_rect(x0, content_w);
    let oy = oy + 0.0;
    let out_hot = hover_btn == Some(22) || pressed == Some(22);
    fill_round(target, brush, ox, oy, ow, oh, RADIUS_SM, if out_hot { palette().accent_soft } else { palette().surface });
    stroke_round(target, brush, ox, oy, ow, oh, RADIUS_SM, if out_hot { palette().accent } else { palette().border }, 1.0);
    draw_text(ui, target, brush, "打开输出目录", ox, oy, ow, oh, &ui.chip, if out_hot { palette().accent } else { palette().muted });

    fill_round(target, brush, x0, info_y, content_w, 140.0, RADIUS_LG, palette().surface_alt);
    stroke_round(target, brush, x0, info_y, content_w, 140.0, RADIUS_LG, palette().border_soft, 1.0);
    draw_text(ui, target, brush, "导出说明", x0 + SPACE_MD, info_y + 16.0, 240.0, 24.0, &ui.h2, palette().text);
    let tips = [
        "文件名自动带时间戳（毫秒），不会覆盖历史导出",
        "CSV 为 UTF-8 BOM，Excel / WPS 打开不乱码",
        "Word 报告为 A4 版式；承租隐患台账为横版 A4、仿宋",
        "隐患台账 Excel 为 6 列：发现日期、楼栋名称、问题描述、销号日期、整改人、备注",
    ];
    for (index, tip) in tips.iter().enumerate() {
        let ty = info_y + 48.0 + index as f32 * 17.0;
        fill_ellipse(target, brush, x0 + 26.0, ty + 6.0, 4.5, 4.5, palette().accent);
        let tip_text = ellipsize(tip, (content_w - 64.0).max(40.0), 11.5);
        draw_text(ui, target, brush, &tip_text, x0 + 40.0, ty, content_w - 64.0, 17.0, &ui.small, palette().muted);
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_settings(
    ui: &Ui,
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x0: f32,
    content_w: f32,
    diag: &DiagInfo,
    hover_btn: Option<u8>,
    pressed: Option<u8>,
    theme_mode: ThemeMode,
) {
    let gap = SPACE_SM;
    let left_w = (content_w - gap) * 0.58;
    let right_w = content_w - gap - left_w;
    let card_h = 306.0;

    fill_round(target, brush, x0, 126.0, left_w, card_h, RADIUS_LG, palette().surface);
    stroke_round(target, brush, x0, 126.0, left_w, card_h, RADIUS_LG, palette().border_soft, 1.0);
    draw_text(ui, target, brush, "数据概览", x0 + 24.0, 146.0, 260.0, 26.0, &ui.h2, palette().text);
    let mut y = 188.0;
    for (label, value) in &diag.overview_rows {
        draw_text(ui, target, brush, label, x0 + 24.0, y, 88.0, 20.0, &ui.small, palette().muted);
        let value_text = ellipsize(value, (left_w - 136.0).max(60.0), 13.5);
        draw_text(ui, target, brush, &value_text, x0 + 112.0, y, left_w - 136.0, 20.0, &ui.body, palette().text);
        fill_rect(target, brush, x0 + 24.0, y + 34.0, left_w - 48.0, 1.0, palette().border_soft);
        y += 48.0;
    }

    let rx = x0 + left_w + gap;
    fill_round(target, brush, rx, 126.0, right_w, card_h, RADIUS_LG, palette().surface);
    stroke_round(target, brush, rx, 126.0, right_w, card_h, RADIUS_LG, palette().border_soft, 1.0);
    draw_text(ui, target, brush, "版本与存储", rx + 24.0, 146.0, right_w - 48.0, 26.0, &ui.h2, palette().text);
    let mut y = 188.0;
    for (label, value) in &diag.storage_rows {
        let label_text = ellipsize(label, 88.0, 11.5);
        draw_text(ui, target, brush, &label_text, rx + 24.0, y, 88.0, 20.0, &ui.small, palette().muted);
        let value_text = ellipsize(value, (right_w - 130.0).max(60.0), 13.5);
        draw_text(ui, target, brush, &value_text, rx + 112.0, y, right_w - 130.0, 20.0, &ui.body, palette().text);
        fill_rect(target, brush, rx + 24.0, y + 34.0, right_w - 48.0, 1.0, palette().border_soft);
        y += 48.0;
    }

    fill_round(target, brush, x0, 450.0, content_w, 104.0, RADIUS_LG, palette().surface);
    stroke_round(target, brush, x0, 450.0, content_w, 104.0, RADIUS_LG, palette().border_soft, 1.0);
    draw_text(ui, target, brush, "外观", x0 + 24.0, 468.0, 220.0, 24.0, &ui.h2, palette().text);
    let theme_note_w = (theme_button_rect(0, x0, content_w).0 - x0 - 36.0).max(120.0);
    let theme_note_text = if system_high_contrast() {
        "系统已开启高对比度，当前自动使用高对比度配色"
    } else {
        "默认跟随系统；也可以固定为浅色或深色"
    };
    let theme_note = ellipsize(theme_note_text, theme_note_w, 11.5);
    draw_text(ui, target, brush, &theme_note, x0 + 24.0, 498.0, theme_note_w, 18.0, &ui.small, palette().muted);
    let modes = [("跟随系统", ThemeMode::System), ("浅色", ThemeMode::Light), ("深色", ThemeMode::Dark)];
    for (index, (label, mode)) in modes.iter().enumerate() {
        let (bx, by, bw, bh) = theme_button_rect(index, x0, content_w);
        let selected = *mode == theme_mode;
        let hot = hover_btn == Some(40 + index as u8) || pressed == Some(40 + index as u8);
        let down = pressed == Some(40 + index as u8);
        let (bg, border, fg) = if selected {
            (
                if hot || down { palette().accent_dark } else { palette().accent },
                palette().accent,
                palette().white,
            )
        } else if hot {
            (palette().accent_soft, palette().accent, palette().accent_ink)
        } else {
            (palette().surface_alt, palette().border, palette().text)
        };
        fill_round(target, brush, bx, by, bw, bh, RADIUS_SM, bg);
        stroke_round(target, brush, bx, by, bw, bh, RADIUS_SM, border, 1.0);
        draw_text(ui, target, brush, label, bx, by, bw, bh, &ui.button, fg);
    }

    fill_round(target, brush, x0, 572.0, content_w, 100.0, RADIUS_LG, palette().surface);
    stroke_round(target, brush, x0, 572.0, content_w, 100.0, RADIUS_LG, palette().border_soft, 1.0);
    draw_text(ui, target, brush, "快捷操作", x0 + 24.0, 590.0, 220.0, 24.0, &ui.h2, palette().text);
    let quick_note_w = (settings_button_rect(0, x0, content_w).0 - x0 - 36.0).max(120.0);
    let quick_note = ellipsize("数据都在程序目录，随时可以自己打开查看", quick_note_w, 11.5);
    draw_text(ui, target, brush, &quick_note, x0 + 24.0, 620.0, quick_note_w, 18.0, &ui.small, palette().muted);
    let labels = ["打开数据目录", "打开输出目录", "打开备份目录"];
    for (index, label) in labels.iter().enumerate() {
        let (bx, by, bw, bh) = settings_button_rect(index, x0, content_w);
        let hot = hover_btn == Some(30 + index as u8) || pressed == Some(30 + index as u8);
        let down = pressed == Some(30 + index as u8);
        fill_round(target, brush, bx, by, bw, bh, RADIUS_MD, if hot { palette().accent_soft } else { palette().surface });
        stroke_round(target, brush, bx, by, bw, bh, RADIUS_MD, if hot { palette().accent } else { palette().border }, 1.0);
        draw_text(ui, target, brush, label, bx, by, bw, bh, &ui.button, if down || hot { palette().accent_ink } else { palette().text });
    }

    fill_round(target, brush, x0, 690.0, content_w, 100.0, RADIUS_LG, palette().surface);
    stroke_round(target, brush, x0, 690.0, content_w, 100.0, RADIUS_LG, palette().border_soft, 1.0);
    draw_text(ui, target, brush, "软件更新", x0 + 24.0, 708.0, 220.0, 24.0, &ui.h2, palette().text);
    let (ubx, uby, ubw, ubh) = update_button_rect(x0, content_w);
    let (ox, oy, ow, oh) = online_update_button_rect(x0, content_w);
    let update_note_w = (ox - x0 - 36.0).max(120.0);
    let update_note = ellipsize(
        "把更新包放到 updates/ 或在线下载后点「安装更新包」；重启生效，新版本起不来会自动回滚",
        update_note_w,
        11.5,
    );
    draw_text(ui, target, brush, &update_note, x0 + 24.0, 738.0, update_note_w, 18.0, &ui.small, palette().muted);
    for (code, bx, by, bw, bh, label) in [
        (72u8, ox, oy, ow, oh, "在线检查更新"),
        (70u8, ubx, uby, ubw, ubh, "安装更新包"),
    ] {
        let hot = hover_btn == Some(code) || pressed == Some(code);
        let down = pressed == Some(code);
        fill_round(target, brush, bx, by, bw, bh, RADIUS_MD, if hot { palette().accent_soft } else { palette().surface });
        stroke_round(target, brush, bx, by, bw, bh, RADIUS_MD, if hot { palette().accent } else { palette().border }, 1.0);
        draw_text(ui, target, brush, label, bx, by, bw, bh, &ui.button, if down || hot { palette().accent_ink } else { palette().text });
    }

    fill_round(target, brush, x0, 802.0, content_w, 110.0, RADIUS_LG, palette().surface);
    stroke_round(target, brush, x0, 802.0, content_w, 110.0, RADIUS_LG, palette().border_soft, 1.0);
    draw_text(ui, target, brush, "数据体检与备份", x0 + 24.0, 820.0, 260.0, 24.0, &ui.h2, palette().text);
    let (b0x, _, _, _) = extra_button_rect(2, x0, content_w);
    let extra_note_w = (b0x - x0 - 36.0).max(120.0);
    let extra_note1 = ellipsize("数据体检：列出测试残留项目（只列不删，确认后移入回收站）", extra_note_w, 11.5);
    let extra_note2 = ellipsize("备份另存为：数据库、导入数据、照片（不含设备身份）存成 zip", extra_note_w, 11.5);
    draw_text(ui, target, brush, &extra_note1, x0 + 24.0, 852.0, extra_note_w, 18.0, &ui.small, palette().muted);
    draw_text(ui, target, brush, &extra_note2, x0 + 24.0, 872.0, extra_note_w, 18.0, &ui.small, palette().muted);
    let conflict_label = if diag.conflict_count > 0 {
        format!("冲突收件箱 ({})", diag.conflict_count)
    } else {
        "冲突收件箱".to_string()
    };
    for (index, label, code) in [
        (0usize, "检查测试残留".to_string(), 73u8),
        (1usize, "备份另存为…".to_string(), 74u8),
        (2usize, conflict_label, 75u8),
    ] {
        let (bx, by, bw, bh) = extra_button_rect(index, x0, content_w);
        let hot = hover_btn == Some(code) || pressed == Some(code);
        let is_primary = index == 1;
        let (bg, border, fg) = if hot {
            (palette().accent_soft, palette().accent, palette().accent_ink)
        } else if index == 2 && diag.conflict_count > 0 {
            (palette().surface_alt, palette().accent, palette().accent_ink)
        } else if is_primary {
            (palette().accent, palette().accent, palette().white)
        } else {
            (palette().surface, palette().border, palette().text)
        };
        fill_round(target, brush, bx, by, bw, bh, RADIUS_MD, bg);
        stroke_round(target, brush, bx, by, bw, bh, RADIUS_MD, border, 1.0);
        draw_text(ui, target, brush, &label, bx, by, bw, bh, &ui.button, fg);
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("写入失败：{e}"))?;
    let file = fs::OpenOptions::new()
        .write(true)
        .open(&tmp)
        .map_err(|e| format!("打开临时文件失败：{e}"))?;
    file.sync_all().map_err(|e| format!("同步失败：{e}"))?;
    drop(file);
    fs::rename(&tmp, path).map_err(|e| format!("替换失败：{e}"))
}

fn csv_escape(s: &str) -> String {
    // 防止 Excel/WPS 把以公式符号开头的单元格当公式执行。
    let body = if s.starts_with(['=', '+', '-', '@']) {
        format!("'{s}")
    } else {
        s.to_string()
    };
    if body.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", body.replace('"', "\"\""))
    } else {
        body
    }
}

fn output_path(name: &str, ext: &str) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("找不到程序目录")?.join("outputs");
    fs::create_dir_all(&dir).map_err(|e| format!("创建输出目录失败：{e}"))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    Ok(dir.join(format!("{name}_{stamp}.{ext}")))
}

enum ExportKind {
    LedgerCsv,
    InspectionsCsv,
    /// 旧版 6 列台账（发现日期、楼栋名称、问题描述、销号日期、整改人、备注）。
    LedgerXlsx6,
    LedgerWord,
    /// 楼栋巡检记录 Word（全套 / 仅汇总 / 仅明细）。
    InspectionWord,
    InspectionWordSummary,
    InspectionWordDetail,
    /// 承租单位月检查报告 Word。
    TenantReportWord,
    /// 承租单位隐患台账（12 列）Word / Excel。
    TenantLedgerWord,
    TenantLedgerXlsx,
}

struct ExportSnapshot {
    project_name: String,
    /// 当前导出月份（月份筛选选中值，空则取最近有记录的月份）。
    month: String,
    ledger: Vec<LedgerExportRow>,
    inspections: Vec<InspectionRow>,
    visits: Vec<TenantVisitRow>,
    /// 导出需要的上下文（照片目录、项目封面、忽略名单）。
    context: ExportContext,
}

#[derive(Clone)]
struct ExportContext {
    photos_root: PathBuf,
    data_dir: PathBuf,
    maint_unit: String,
    maint_people: String,
    tech_lead: String,
    problem_library: Vec<(String, String)>,
    ignored: Vec<(String, String, String)>,
    /// 当前项目基础信息里仍在册的承租单位名称（用于标注已移除单位）。
    configured_tenants: Vec<String>,
}

impl ExportContext {
    fn ignored_contains(&self, month: &str, id: &str, building: bool) -> bool {
        let prefix = format!("{}|{}", if building { "B" } else { "T" }, id);
        self.ignored
            .iter()
            .any(|(key, m, _)| key == &prefix && m == month)
    }

    fn inspection_photo_dir(&self, row: &InspectionRow) -> PathBuf {
        self.photos_root
            .join(safe_name(&row.project_key))
            .join(safe_name(&row.month))
            .join(safe_name(&row.building_id))
    }

    fn tenant_photo_dir(&self, row: &TenantVisitRow) -> PathBuf {
        self.photos_root
            .join(safe_name(&row.project_key))
            .join(safe_name(&row.month))
            .join(safe_name(&row.tenant_id))
    }
}

enum BgJob {
    Export(ExportKind, ExportSnapshot),
    /// 照片包：在后台线程压缩，避免大目录卡住界面（无进度条也可，至少不冻结）。
    PhotoPack {
        photos_root: PathBuf,
        project_key: String,
        project_name: String,
        month: String,
        kind: &'static str,
        buildings: Vec<(String, String)>,
        tenants: Vec<(String, String)>,
    },
    Backup { db_path: PathBuf, data_dir: PathBuf },
    BackupTo { db_path: PathBuf, data_dir: PathBuf, target: PathBuf },
    Restore { zip: PathBuf, root: PathBuf, dir: PathBuf },
    Refresh { dir: PathBuf },
    InstallUpdate { root: PathBuf, pkg: PathBuf },
    OnlineUpdate { root: PathBuf, url: String, current: String },
}

enum TaskResult {
    Message {
        ok: bool,
        message: String,
        reload_dir: Option<PathBuf>,
    },
    Reloaded(Dataset),
    Restored {
        ok: bool,
        message: String,
        dataset: Dataset,
    },
}

fn export_snapshot(data: &Dataset) -> ExportSnapshot {
    let ledger = data
        .ledger
        .iter()
        .map(|r| LedgerExportRow {
            building: r.building.clone(),
            month: r.month.clone(),
            system: r.system.clone(),
            desc: r.desc.clone(),
            found_date: r.found_date.clone(),
            remark: r.remark.clone(),
            repairer: r.repairer.clone(),
            close_date: r.close_date.clone(),
            source: r.source_kind.label().to_string(),
        })
        .collect();
    let month = {
        let from_app = APP.with(|slot| slot.borrow().month_filter.clone());
        if !from_app.is_empty() {
            from_app
        } else {
            data.inspections
                .iter()
                .map(|r| r.month.clone())
                .chain(data.visits.iter().map(|v| v.month.clone()))
                .max()
                .unwrap_or_default()
        }
    };
    let mut visits = data.visits.clone();
    sort_visits_in_tenant_order(&mut visits, &data.tenant_names);
    ExportSnapshot {
        project_name: data.project_name.clone(),
        month,
        ledger,
        inspections: data.inspections.clone(),
        visits,
        context: ExportContext {
            photos_root: data.photos_root.clone(),
            data_dir: data.dir.clone(),
            maint_unit: data.maint_unit.clone(),
            maint_people: data.maint_people.clone(),
            tech_lead: data.tech_lead.clone(),
            problem_library: data.problem_library.clone(),
            ignored: data
                .ignored
                .iter()
                .flat_map(|(key, months)| {
                    months.iter().map(move |m| (key.clone(), m.clone(), String::new()))
                })
                .collect(),
            configured_tenants: data.tenant_names.clone(),
        },
    }
}

/// 导出快照里的承租走访按「管理承租单位」保存的自定义顺序排列（同月内），
/// 与承租单位页一致；不在名册里的历史单位排在名册之后，按名称自然序兜底。
fn sort_visits_in_tenant_order(visits: &mut [TenantVisitRow], tenant_names: &[String]) {
    let rank: std::collections::BTreeMap<&str, usize> = tenant_names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    visits.sort_by(|a, b| {
        b.month.cmp(&a.month).then_with(|| {
            match (rank.get(a.tenant.as_str()), rank.get(b.tenant.as_str())) {
                (Some(ra), Some(rb)) => ra.cmp(rb),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => crate::sort::natural(&a.tenant).cmp(&crate::sort::natural(&b.tenant)),
            }
        })
    });
}

/// 台账导出范围：按当前筛选（月份 + 搜索词）收窄快照里的台账行。
fn retain_ledger_export_scope(snap: &mut ExportSnapshot, filter: &str, month: &str) {
    let query = filter.trim().to_lowercase();
    snap.ledger.retain(|r| {
        (month.is_empty() || r.month == month)
            && matches_query(
                &[
                    &r.building,
                    &r.month,
                    &r.system,
                    &r.desc,
                    &r.found_date,
                    &r.remark,
                    &r.repairer,
                    &r.close_date,
                    &r.source,
                ],
                &query,
            )
    });
}

fn export_ledger_csv_snapshot(snap: &ExportSnapshot) -> Result<PathBuf, String> {
    let path = output_path("隐患台账", "csv")?;
    let mut out = String::from("\u{feff}楼栋,月份,系统,问题描述,发现日期,备注,整改人,销号日期,来源\n");
    for r in &snap.ledger {
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{},{}\n",
            csv_escape(&r.building),
            csv_escape(&r.month),
            csv_escape(&r.system),
            csv_escape(&r.desc),
            csv_escape(&r.found_date),
            csv_escape(&r.remark),
            csv_escape(&r.repairer),
            csv_escape(&r.close_date),
            csv_escape(&r.source)
        ));
    }
    write_atomic(&path, out.as_bytes())?;
    Ok(path)
}

fn export_inspections_csv_snapshot(snap: &ExportSnapshot) -> Result<PathBuf, String> {
    let path = output_path("巡检记录", "csv")?;
    let mut out = String::from("\u{feff}楼栋,月份,巡检日期,处理情况,系统数,隐患数,照片数\n");
    for r in &snap.inspections {
        out.push_str(&format!(
            "{},{},{},{},{},{},{}\n",
            csv_escape(&r.building),
            csv_escape(&r.month),
            csv_escape(&r.date),
            csv_escape(&r.handling),
            r.systems.len(),
            r.finding_count(),
            r.photos
        ));
    }
    write_atomic(&path, out.as_bytes())?;
    Ok(path)
}

fn export_ledger_xlsx6_snapshot(snap: &ExportSnapshot) -> Result<PathBuf, String> {
    let path = output_path("隐患台账", "xlsx")?;
    let rows: Vec<Ledger6Row> = snap
        .ledger
        .iter()
        .map(|r| Ledger6Row {
            found_date: r.found_date.clone(),
            building: r.building.clone(),
            desc: r.desc.clone(),
            close_date: r.close_date.clone(),
            repairer: r.repairer.clone(),
            remark: r.remark.clone(),
        })
        .collect();
    write_ledger_xlsx_6col(&path, &rows)?;
    Ok(path)
}

fn export_inspection_word_snapshot(snap: &ExportSnapshot) -> Result<PathBuf, String> {
    export_inspection_word_snapshot_with(snap, itm_docs::legacy_report::ReportSections::All)
}

/// 与旧版模板一致的楼栋名排序：Windows 资源管理器同款 `StrCmpLogicalW`。
fn explorer_name_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::os::windows::ffi::OsStrExt;
    let wa: Vec<u16> = std::ffi::OsStr::new(a)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let wb: Vec<u16> = std::ffi::OsStr::new(b)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let r = unsafe {
        windows::Win32::UI::Shell::StrCmpLogicalW(PCWSTR(wa.as_ptr()), PCWSTR(wb.as_ptr()))
    };
    r.cmp(&0)
}

fn export_inspection_word_snapshot_with(
    snap: &ExportSnapshot,
    sections: itm_docs::legacy_report::ReportSections,
) -> Result<PathBuf, String> {
    let data = &snap.context;
    let file_name = match sections {
        itm_docs::legacy_report::ReportSections::All => "巡检记录",
        itm_docs::legacy_report::ReportSections::SummaryOnly => "巡检记录_仅汇总",
        itm_docs::legacy_report::ReportSections::DetailOnly => "巡检记录_仅明细",
    };
    let path = output_path(file_name, "docx")?;
    let (year, month) = split_month(&snap.month);
    let month_label = format!("{year}年{month}月");
    let meta = itm_docs::legacy_report::ReportMeta {
        title: "消 防 设 施 维 保 实 测 记 录".to_string(),
        month_label: month_label.clone(),
        subtitle: "建筑消防设施月度检查".to_string(),
        cover_rows: vec![
            ("项目名称".to_string(), snap.project_name.clone()),
            ("维保单位".to_string(), data.maint_unit.clone()),
            ("维保人员".to_string(), data.maint_people.clone()),
            ("项目负责人".to_string(), data.tech_lead.clone()),
        ],
    };
    let mut buildings: Vec<itm_docs::legacy_report::ReportBuilding> = Vec::new();
    for row in snap.inspections.iter().filter(|r| r.month == snap.month) {
        if data.ignored_contains(&snap.month, &row.building_id, true) {
            continue;
        }
        let systems = row
            .systems
            .iter()
            .map(|sys| itm_docs::legacy_report::ReportSystem {
                name: sys.name.clone(),
                ok: sys.ok,
                findings: sys.findings.iter().map(|f| f.desc.clone()).collect(),
            })
            .collect();
        buildings.push(itm_docs::legacy_report::ReportBuilding {
            name: row.building.clone(),
            date: row.date.clone(),
            date_note: itm_docs::legacy_report::format_date_note(&row.date, &row.extra_dates),
            systems,
            handling: row.handling.clone(),
            photo_dir: data.inspection_photo_dir(row),
        });
    }
    // 与旧版模板一致：按楼栋名册顺序（资源管理器自然序）排，不按日期倒序。
    buildings.sort_by(|a, b| explorer_name_cmp(&a.name, &b.name));
    if buildings.is_empty() {
        return Err(format!("{} 没有可导出的巡检记录", snap.month));
    }
    itm_docs::legacy_report::write_fire_report_sections(&path, &meta, &buildings, sections)?;
    Ok(path)
}

/// 解析旧版承租报告模板 JSON（字段与 1.x `tenant_docgen.rs` 一致）。
fn tenant_template_from_value(v: &serde_json::Value) -> itm_docs::legacy_report::TenantReportOptions {
    use itm_docs::legacy_report::TenantReportOptions;
    let raw = |key: &str, max: usize| -> Option<String> {
        v.get(key)
            .and_then(|x| x.as_str())
            .map(|s| s.trim().chars().take(max).collect::<String>())
    };
    let d = TenantReportOptions::default();
    TenantReportOptions {
        title: raw("报告标题", 100)
            .filter(|s| !s.is_empty())
            .unwrap_or(d.title),
        unit: raw("检查单位", 100).unwrap_or_default(),
        staff: raw("检查人员", 100).unwrap_or_default(),
        intro: raw("报告说明", 2000).unwrap_or_default(),
        default_advice: raw("默认整改建议", 1000).unwrap_or_default(),
        closing: raw("结尾说明", 500).unwrap_or(d.closing),
        include_photos: v
            .get("附现场照片")
            .and_then(|x| x.as_bool())
            .unwrap_or(true),
    }
}

/// 读取旧版报告模板：优先项目级 `tenant_report_templates/<项目>.json`，
/// 其次旧全局 `tenant_report_template.json`，都没有则用默认模板。
fn load_tenant_report_options(
    data_dir: &Path,
    project_name: &str,
) -> Result<itm_docs::legacy_report::TenantReportOptions, String> {
    use itm_docs::legacy_report::TenantReportOptions;
    let project_file = data_dir
        .join("tenant_report_templates")
        .join(format!("{}.json", safe_name(project_name)));
    let legacy_file = data_dir.join("tenant_report_template.json");
    let path = if project_file.is_file() {
        Some(project_file)
    } else if legacy_file.is_file() {
        Some(legacy_file)
    } else {
        None
    };
    let Some(path) = path else {
        return Ok(TenantReportOptions::default());
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("读取报告模板失败（{}）：{e}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("报告模板文件损坏（{}）：{e}", path.display()))?;
    Ok(tenant_template_from_value(&value))
}

fn export_tenant_report_snapshot(snap: &ExportSnapshot) -> Result<PathBuf, String> {
    let data = &snap.context;
    let path = output_path("承租单位月检查", "docx")?;
    let options = load_tenant_report_options(&snap.context.data_dir, &snap.project_name)?;
    let (year, month) = split_month(&snap.month);
    let month_label = format!("{year}年{month}月");
    let mut tenants: Vec<itm_docs::legacy_report::ReportTenant> = Vec::new();
    for row in snap.visits.iter().filter(|v| v.month == snap.month) {
        if data.ignored_contains(&snap.month, &row.tenant_id, false) {
            continue;
        }
        let problems: Vec<String> = row.issues.iter().map(|i| i.desc.clone()).collect();
        // 自动建议与旧版一致：每次导出按当前词库/规则重算，而不是沿用保存时的旧文本。
        let advice = tenant_report_advice(row, &data.problem_library, &options.default_advice);
        tenants.push(itm_docs::legacy_report::ReportTenant {
            name: row.tenant.clone(),
            date: row.date.clone(),
            status: row.status.clone(),
            problems,
            advice,
            photo_dir: data.tenant_photo_dir(row),
            removed: !snap.context.configured_tenants.iter().any(|n| n == &row.tenant),
        });
    }
    if tenants.is_empty() {
        return Err(format!("{} 没有可导出的承租单位走访记录", snap.month));
    }
    let removed_count = tenants.iter().filter(|t| t.removed).count();
    let subtitle = if removed_count > 0 {
        format!("共 {} 家承租单位（含 {} 家已移除）", tenants.len(), removed_count)
    } else {
        format!("共 {} 家承租单位", tenants.len())
    };
    let meta = itm_docs::legacy_report::ReportMeta {
        title: "承租单位消防安全月检查汇总报告".to_string(),
        month_label: month_label.clone(),
        subtitle,
        cover_rows: vec![
            ("项目名称".to_string(), snap.project_name.clone()),
            ("检查单位".to_string(), data.maint_unit.clone()),
            ("检查人员".to_string(), data.maint_people.clone()),
            ("检查月份".to_string(), month_label),
        ],
    };
    itm_docs::legacy_report::write_tenant_report_with_options(&path, &meta, &tenants, &options)?;
    Ok(path)
}

fn split_month(month: &str) -> (String, u32) {
    let year = month.get(0..4).unwrap_or("").to_string();
    let m = month
        .get(5..7)
        .and_then(|m| m.parse::<u32>().ok())
        .unwrap_or(1);
    (year, m)
}

/// 承租单位隐患台账：一户多问题按行连排，隐患等级/整改时限按内容自动判定。
fn tenant_ledger_rows(snap: &ExportSnapshot) -> Vec<TenantLedgerRow> {
    let mut out = Vec::new();
    let mut seq = 0usize;
    for visit in &snap.visits {
        if visit.month != snap.month {
            continue;
        }
        if snap.context.ignored_contains(&snap.month, &visit.tenant_id, false) {
            continue;
        }
        if visit.status != "异常" || visit.issues.is_empty() {
            continue;
        }
        let advice_lines: Vec<String> = visit
            .advice
            .lines()
            .map(|line| {
                let trimmed = line.trim();
                let stripped = trimmed
                    .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == '、')
                    .trim();
                if stripped.is_empty() { trimmed.to_string() } else { stripped.to_string() }
            })
            .filter(|line| !line.is_empty())
            .collect();
        for (index, issue) in visit.issues.iter().enumerate() {
            seq += 1;
            let measure = if advice_lines.len() == visit.issues.len() {
                advice_lines.get(index).cloned().unwrap_or_default()
            } else if advice_lines.len() == 1 {
                advice_lines[0].clone()
            } else {
                advice_lines
                    .get(index)
                    .or_else(|| advice_lines.first())
                    .cloned()
                    .unwrap_or_default()
            };
            let (level, deadline) = hazard_level_deadline(&issue.desc);
            out.push(TenantLedgerRow {
                seq,
                tenant: visit.tenant.clone(),
                dept: visit.tenant.clone(),
                date: visit.date.clone(),
                item: "承租单位月检查".to_string(),
                hazard: format!("{}：{}", visit.tenant, issue.desc),
                level: level.to_string(),
                measure,
                deadline: deadline.to_string(),
                owner: String::new(),
                result: String::new(),
                close_date: String::new(),
                remark: String::new(),
            });
        }
    }
    out
}

/// 隐患等级与整改时限的简易判定（与旧版一致：高/中/低、1日/7日/30日）。
fn hazard_level_deadline(desc: &str) -> (&'static str, &'static str) {
    let high_words = [
        "疏散通道", "安全出口锁闭", "封闭", "堵塞", "停用", "私拉乱接", "违规住人",
        "易燃易爆", "燃气泄漏", "火灾探测器", "防火卷帘", "消防泵", "消火栓无水",
    ];
    let low_words = ["标识", "标志", "状态卡", "记录", "遮挡", "堆放杂物"];
    if high_words.iter().any(|w| desc.contains(w)) {
        return ("高", "1日");
    }
    if desc.contains("灭火器") || desc.contains("应急灯") || desc.contains("疏散指示") {
        return ("中", "7日");
    }
    if low_words.iter().any(|w| desc.contains(w)) {
        return ("低", "7日");
    }
    ("中", "30日")
}

fn export_tenant_ledger_word_snapshot(snap: &ExportSnapshot) -> Result<PathBuf, String> {
    let path = output_path("承租隐患台账", "docx")?;
    let (_, today) = today_strings();
    let rows = tenant_ledger_rows(snap);
    let latest = rows
        .iter()
        .map(|r| r.date.as_str())
        .filter(|d| !d.is_empty())
        .max()
        .unwrap_or(today.as_str());
    let subtitle = format!(
        "单位：{}　　月份：{}　　日期：{}",
        snap.project_name, snap.month, latest
    );
    let project = snap.project_name.trim();
    let title = if project.is_empty() {
        "安全隐患排查整改台账".to_string()
    } else {
        format!("{project}安全隐患排查整改台账")
    };
    write_tenant_ledger_docx(
        &path,
        &title,
        &subtitle,
        &rows,
    )?;
    Ok(path)
}

fn export_tenant_ledger_xlsx_snapshot(snap: &ExportSnapshot) -> Result<PathBuf, String> {
    let path = output_path("承租隐患台账", "xlsx")?;
    let rows = tenant_ledger_rows(snap);
    write_tenant_ledger_xlsx(&path, &rows)?;
    Ok(path)
}

fn export_ledger_word_snapshot(snap: &ExportSnapshot) -> Result<PathBuf, String> {
    let path = output_path("隐患台账", "docx")?;
    let (_, today) = today_strings();
    let subtitle = format!("{} · 导出日期 {}", snap.project_name, today);
    write_ledger_docx(&path, "隐患台账", &subtitle, &snap.ledger)?;
    Ok(path)
}

fn latest_backup() -> Option<PathBuf> {
    let dir = exe_dir().join("backups");
    let entries = std::fs::read_dir(dir).ok()?;
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| {
            p.extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("zip"))
                .unwrap_or(false)
        })
        .max_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
}

fn export_backup_worker(db_path: &Path, data_dir: &Path) -> Result<PathBuf, String> {
    // 工作线程自己开一个只用于快照的连接，不和界面连接抢同一份 Connection。
    let store = Store::open(db_path)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let base = exe_dir();
    let tmp = base.join("tmp").join(format!("snapshot_{stamp}.db"));
    let zip_path = base.join("backups").join(format!("backup_{stamp}.zip"));
    store.backup_snapshot(&tmp)?;
    let result = write_backup_zip(&zip_path, &tmp, data_dir);
    let _ = std::fs::remove_file(&tmp);
    result?;
    Ok(zip_path)
}

fn export_backup_to(db_path: &Path, data_dir: &Path, target: &Path) -> Result<PathBuf, String> {
    let store = Store::open(db_path)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let tmp_dir = exe_dir().join("tmp");
    fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建临时目录失败：{e}"))?;
    let tmp = tmp_dir.join(format!("snapshot_{stamp}.db"));
    store.backup_snapshot(&tmp)?;
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let result = write_backup_zip(target, &tmp, data_dir);
    let _ = fs::remove_file(&tmp);
    result?;
    Ok(target.to_path_buf())
}

// ---- 后台任务进度窗口 ----
static PROGRESS_PCT: AtomicU32 = AtomicU32::new(0);
static PROGRESS_STAGE: Mutex<String> = Mutex::new(String::new());
static PROGRESS_START: Mutex<Option<Instant>> = Mutex::new(None);
static PROGRESS_HWND: Mutex<isize> = Mutex::new(0);
/// 当前任务是否支持取消（只有可安全中断的长任务标 true，如照片包导出）。
static PROGRESS_CANCELABLE: AtomicBool = AtomicBool::new(false);
/// 用户是否已点「取消」。
static PROGRESS_CANCELLED: AtomicBool = AtomicBool::new(false);
/// 取消按钮的鼠标悬停/按下状态，仅用于自绘。
static PROGRESS_CANCEL_HOVER: AtomicBool = AtomicBool::new(false);
/// 本次鼠标按下是否落在取消按钮内；松开时也要在按钮内才算取消。
static PROGRESS_CANCEL_PRESSED: AtomicBool = AtomicBool::new(false);
/// 最近一次成功导出的文件路径（成功通知后才弹结果窗口）。
static LAST_EXPORT: Mutex<Option<PathBuf>> = Mutex::new(None);

fn progress_set(pct: u32, stage: &str) {
    PROGRESS_PCT.store(pct.min(100), Ordering::Relaxed);
    if let Ok(mut slot) = PROGRESS_STAGE.lock() {
        *slot = stage.to_string();
    }
}

/// 任务内部轮询用：用户在进度窗口点了取消。
fn progress_cancelled() -> bool {
    PROGRESS_CANCELLED.load(Ordering::Relaxed)
}

/// 进度窗口取消按钮的客户区矩形（右下角，按 DPI 缩放）。
fn progress_cancel_rect(client: RECT, scale: f32) -> RECT {
    let w = (88.0 * scale) as i32;
    let h = (32.0 * scale) as i32;
    let margin = (24.0 * scale) as i32;
    RECT {
        left: client.right - margin - w,
        top: client.bottom - margin - h,
        right: client.right - margin,
        bottom: client.bottom - margin,
    }
}

fn reset_progress_cancel(cancelable: bool) {
    PROGRESS_CANCELABLE.store(cancelable, Ordering::Relaxed);
    PROGRESS_CANCELLED.store(false, Ordering::Relaxed);
    PROGRESS_CANCEL_HOVER.store(false, Ordering::Relaxed);
    PROGRESS_CANCEL_PRESSED.store(false, Ordering::Relaxed);
}

/// 取消按钮命中判定：按下和松开都必须命中才算取消，拖到按钮上松开不触发。
fn progress_cancel_hit(x: i32, y: i32, client: RECT, scale: f32) -> bool {
    let btn = progress_cancel_rect(client, scale);
    x >= btn.left && x < btn.right && y >= btn.top && y < btn.bottom
}

unsafe fn open_progress_window(parent: HWND, title: &str) {
    if let Ok(slot) = PROGRESS_HWND.lock() {
        if *slot != 0 && IsWindow(HWND(*slot)).as_bool() {
            return;
        }
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
    let cancelable = PROGRESS_CANCELABLE.load(Ordering::Relaxed);
    let w = (440.0 * scale) as i32;
    // 可取消任务多留一行按钮位置。
    let h = ((if cancelable { 218.0 } else { 172.0 }) * scale) as i32;
    let mut rc = RECT::default();
    let _ = GetWindowRect(parent, &mut rc);
    let x = rc.left + ((rc.right - rc.left) - w) / 2;
    let y = rc.top + ((rc.bottom - rc.top) - h) / 2;
    let hwnd = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmProgressDialog"),
        &HSTRING::from(title),
        // 补 WS_SYSMENU：右上角关闭按钮可点，WM_CLOSE 里的「取消」分支才走得到。
        WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if hwnd.0 == 0 {
        return;
    }
    apply_frame_style(hwnd);
    if let Ok(mut slot) = PROGRESS_HWND.lock() {
        *slot = hwnd.0 as isize;
    }
    if let Ok(mut slot) = PROGRESS_START.lock() {
        *slot = Some(Instant::now());
    }
    let _ = SetTimer(hwnd, 1, 100, None);
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    let _ = UpdateWindow(hwnd);
}

unsafe fn close_progress_window() {
    let h = PROGRESS_HWND
        .lock()
        .ok()
        .map(|mut slot| std::mem::replace(&mut *slot, 0))
        .unwrap_or(0);
    if h != 0 && IsWindow(HWND(h)).as_bool() {
        let _ = KillTimer(HWND(h), 1);
        let _ = DestroyWindow(HWND(h));
    }
}

unsafe extern "system" fn progress_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER => {
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let pal = palette();
            let dpi = GetDpiForWindow(hwnd) as f32;
            let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
            let sx = |v: f32| (v * scale) as i32;
            let bg = CreateSolidBrush(COLORREF(rgb_to_colorref(pal.surface)));
            FillRect(hdc, &rc, bg);
            let _ = DeleteObject(HGDIOBJ(bg.0));
            let font = CreateWindowFont(scale);
            let old_font = SelectObject(hdc, HGDIOBJ(font.0));
            let _ = SetBkMode(hdc, TRANSPARENT);
            let stage = PROGRESS_STAGE.lock().ok().map(|s| s.clone()).unwrap_or_default();
            let pct = PROGRESS_PCT.load(Ordering::Relaxed);
            let elapsed = PROGRESS_START
                .lock()
                .ok()
                .and_then(|slot| *slot)
                .map(|t| t.elapsed().as_secs())
                .unwrap_or(0);
            // 阶段文字
            let stage_w: Vec<u16> = stage.encode_utf16().collect();
            let mut stage_rc = RECT { left: sx(24.0), top: sx(20.0), right: rc.right - sx(24.0), bottom: sx(48.0) };
            SetTextColor(hdc, COLORREF(rgb_to_colorref(pal.text)));
            if !stage_w.is_empty() {
                let mut stage_buf = stage_w.clone();
                DrawTextW(hdc, &mut stage_buf, &mut stage_rc, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
            }
            // 进度条
            let bar_left = sx(24.0);
            let bar_top = sx(84.0);
            let bar_w = (rc.right - sx(48.0)).max(10);
            let bar_h = sx(14.0);
            let track = RECT { left: bar_left, top: bar_top, right: bar_left + bar_w, bottom: bar_top + bar_h };
            let track_brush = CreateSolidBrush(COLORREF(rgb_to_colorref(pal.table_head)));
            FillRect(hdc, &track, track_brush);
            let _ = DeleteObject(HGDIOBJ(track_brush.0));
            let fill_w = (bar_w as f32 * pct.min(100) as f32 / 100.0) as i32;
            if fill_w > 0 {
                let fill_rect = RECT { left: bar_left, top: bar_top, right: bar_left + fill_w.min(bar_w), bottom: bar_top + bar_h };
                let fill_brush = CreateSolidBrush(COLORREF(rgb_to_colorref(pal.accent)));
                FillRect(hdc, &fill_rect, fill_brush);
                let _ = DeleteObject(HGDIOBJ(fill_brush.0));
            }
            // 底部：百分比 + 已用时
            let footer = format!("已完成 {pct}%  ·  已用时 {elapsed} 秒");
            let mut footer_w: Vec<u16> = footer.encode_utf16().collect();
            let mut footer_rc = RECT { left: sx(24.0), top: sx(112.0), right: rc.right - sx(24.0), bottom: sx(144.0) };
            SetTextColor(hdc, COLORREF(rgb_to_colorref(pal.muted)));
            DrawTextW(hdc, &mut footer_w, &mut footer_rc, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
            // 取消按钮（仅可取消任务）：右下角，与主界面圆角按钮同风格。
            if PROGRESS_CANCELABLE.load(Ordering::Relaxed) {
                let cancelled = PROGRESS_CANCELLED.load(Ordering::Relaxed);
                let hover = PROGRESS_CANCEL_HOVER.load(Ordering::Relaxed);
                let (bg, fg, border) = if cancelled {
                    (pal.surface_alt, pal.subtle, pal.border_soft)
                } else if hover {
                    (pal.danger_bg, pal.danger, pal.danger)
                } else {
                    (pal.surface, pal.text, pal.border)
                };
                let btn = progress_cancel_rect(rc, scale);
                let radius = ((RADIUS_MD * scale).round() as i32).max(4);
                let brush = CreateSolidBrush(COLORREF(rgb_to_colorref(bg)));
                let pen = CreatePen(PS_SOLID, 1, COLORREF(rgb_to_colorref(border)));
                let old_brush = SelectObject(hdc, HGDIOBJ(brush.0));
                let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
                let _ = RoundRect(hdc, btn.left + 1, btn.top + 1, btn.right - 1, btn.bottom - 1, radius, radius);
                SelectObject(hdc, old_brush);
                SelectObject(hdc, old_pen);
                let _ = DeleteObject(HGDIOBJ(brush.0));
                let _ = DeleteObject(HGDIOBJ(pen.0));
                let label = if cancelled { "正在取消…" } else { "取消" };
                let mut label_w: Vec<u16> = label.encode_utf16().collect();
                let mut label_rc = btn;
                SetTextColor(hdc, COLORREF(rgb_to_colorref(fg)));
                DrawTextW(hdc, &mut label_w, &mut label_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
            SelectObject(hdc, old_font);
            let _ = DeleteObject(HGDIOBJ(font.0));
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CLOSE => {
            // 可取消任务点右上角关闭 = 请求取消；不可取消任务忽略关闭，避免误以为任务已停止。
            if PROGRESS_CANCELABLE.load(Ordering::Relaxed) {
                PROGRESS_CANCELLED.store(true, Ordering::Relaxed);
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE if PROGRESS_CANCELABLE.load(Ordering::Relaxed) => {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let dpi = GetDpiForWindow(hwnd) as f32;
            let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
            let btn = progress_cancel_rect(rc, scale);
            let x = (lparam.0 & 0xffff) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            let hover = x >= btn.left && x < btn.right && y >= btn.top && y < btn.bottom
                && !PROGRESS_CANCELLED.load(Ordering::Relaxed);
            if PROGRESS_CANCEL_HOVER.swap(hover, Ordering::Relaxed) != hover {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN if PROGRESS_CANCELABLE.load(Ordering::Relaxed) => {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let dpi = GetDpiForWindow(hwnd) as f32;
            let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
            let x = (lparam.0 & 0xffff) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            // 只记录按下位置；真正取消要等松开时仍在按钮内。
            PROGRESS_CANCEL_PRESSED.store(progress_cancel_hit(x, y, rc, scale), Ordering::Relaxed);
            LRESULT(0)
        }
        WM_LBUTTONUP if PROGRESS_CANCELABLE.load(Ordering::Relaxed) => {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let dpi = GetDpiForWindow(hwnd) as f32;
            let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
            let x = (lparam.0 & 0xffff) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            let pressed = PROGRESS_CANCEL_PRESSED.swap(false, Ordering::Relaxed);
            if pressed && progress_cancel_hit(x, y, rc, scale) {
                PROGRESS_CANCELLED.store(true, Ordering::Relaxed);
                PROGRESS_CANCEL_HOVER.store(false, Ordering::Relaxed);
                progress_set(PROGRESS_PCT.load(Ordering::Relaxed), "正在取消…");
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Ok(mut slot) = PROGRESS_HWND.lock() {
                if *slot == hwnd.0 as isize {
                    *slot = 0;
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// ---- 导出完成结果窗口（打开位置 / 另存为副本） ----

struct ExportResultCtx {
    parent: HWND,
    path: PathBuf,
    font: HFONT,
}

thread_local! {
    static EXPORT_RESULT: RefCell<Option<ExportResultCtx>> = const { RefCell::new(None) };
}

unsafe fn choose_save_path(parent: HWND, default_name: &str, filter: &str) -> Option<PathBuf> {
    use windows::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_EXPLORER, OFN_HIDEREADONLY, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST,
        OPENFILENAMEW,
    };
    let mut buf: Vec<u16> = default_name.encode_utf16().collect();
    buf.push(0);
    buf.resize(1024, 0);
    let filter_w: Vec<u16> = filter.encode_utf16().collect();
    let title_w: Vec<u16> = "选择保存位置".encode_utf16().collect();
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: parent,
        lpstrFilter: PCWSTR(filter_w.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title_w.as_ptr()),
        Flags: OFN_EXPLORER | OFN_HIDEREADONLY | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST,
        ..Default::default()
    };
    if !GetSaveFileNameW(&mut ofn).as_bool() {
        return None;
    }
    let len = buf.iter().position(|c| *c == 0).unwrap_or(0);
    if len == 0 {
        None
    } else {
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    }
}

unsafe fn reveal_in_explorer(parent: HWND, path: &Path) {
    let params = HSTRING::from(format!("/select,\"{}\"", path.to_string_lossy()));
    let _ = ShellExecuteW(
        parent,
        w!("open"),
        w!("explorer.exe"),
        &params,
        PCWSTR::null(),
        SW_SHOWNORMAL,
    );
}

unsafe fn open_export_result_dialog(parent: HWND, path: PathBuf) {
    if EXPORT_RESULT.with(|slot| slot.borrow().is_some()) {
        return;
    }
    let Ok(instance) = GetModuleHandleW(None) else {
        return;
    };
    let dpi = GetDpiForWindow(parent) as f32;
    let base_scale = (if dpi > 0.0 { dpi / 96.0 } else { 1.0 }) * zoom_factor();
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let (x, y, w, h, scale) = dialog_layout(parent, style, WS_EX_DLGMODALFRAME, 680.0, 330.0, base_scale, dpi);
    let dialog = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        w!("ItmExportResultDialog"),
        w!("导出完成"),
        style,
        x,
        y,
        w,
        h,
        parent,
        None,
        instance,
        None,
    );
    if dialog.0 == 0 {
        return;
    }
    apply_frame_style(dialog);
    let font = CreateWindowFont(scale);
    let sx = |v: f32| (v * scale) as i32;
    let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let body = format!(
        "文件：{name}\r\n大小：{}\r\n保存位置：{}\r\n\r\n点「打开文件位置」可在资源管理器中定位；点「另存为副本」可复制到你选择的文件夹。",
        human_size(size),
        path.to_string_lossy()
    );
    let view = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WINDOW_STYLE(
            WS_CHILD.0
                | WS_VISIBLE.0
                | WS_VSCROLL.0
                | ES_MULTILINE as u32
                | ES_READONLY as u32
                | ES_AUTOVSCROLL as u32,
        ),
        sx(24.0),
        sx(22.0),
        sx(632.0),
        sx(190.0),
        dialog,
        HMENU(902),
        instance,
        None,
    );
    let _ = SetWindowTextW(view, &HSTRING::from(crlf(&body)));
    let mk = |label: PCWSTR, id: usize, left: f32, width: f32| -> HWND {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            label,
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
            sx(left),
            sx(232.0),
            sx(width),
            sx(38.0),
            dialog,
            HMENU(id as isize),
            instance,
            None,
        )
    };
    let reveal = mk(w!("打开文件位置"), 1, 24.0, 134.0);
    let copy = mk(w!("另存为副本"), 2, 170.0, 122.0);
    let close = mk(w!("关闭"), 4, 554.0, 102.0);
    for handle in [view, reveal, copy, close] {
        SendMessageW(handle, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    }
    style_dialog_controls(dialog);
    EXPORT_RESULT.with(|slot| {
        *slot.borrow_mut() = Some(ExportResultCtx { parent, path, font });
    });
    let _ = EnableWindow(parent, false);
    let _ = ShowWindow(dialog, SW_SHOW);
    let _ = SetFocus(reveal);
    let mut msg = MSG::default();
    while IsWindow(dialog).as_bool() && !EXITING.load(Ordering::Relaxed) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            break;
        }
        dialog_pump(dialog, &mut msg);
    }
    let _ = EnableWindow(parent, true);
    let _ = SetForegroundWindow(parent);
    let _ = SetFocus(parent);
    let _ = InvalidateRect(parent, None, false);
}

unsafe extern "system" fn export_result_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = dialog_common_message(hwnd, msg, wparam, lparam) {
        return result;
    }
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as u16;
            if id == 1 {
                let data = EXPORT_RESULT.with(|slot| {
                    slot.borrow().as_ref().map(|ctx| (ctx.parent, ctx.path.clone()))
                });
                if let Some((parent, path)) = data {
                    let _ = DestroyWindow(hwnd);
                    reveal_in_explorer(parent, &path);
                }
            } else if id == 2 {
                let data = EXPORT_RESULT.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|ctx| (ctx.parent, ctx.path.clone()))
                });
                if let Some((parent, path)) = data {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let ext = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_ascii_lowercase())
                        .unwrap_or_default();
                    let filter = format!("文件 (*.{ext})\0*.{ext}\0所有文件 (*.*)\0*.*\0\0");
                    if let Some(target) = choose_save_path(hwnd, &name, &filter) {
                        if target != path {
                            // 先写同目录 .tmp 再改名：中途拔盘不会留下半个文件覆盖旧文件。
                            let tmp = target.with_file_name(format!(
                                ".{}.itm-tmp",
                                target
                                    .file_name()
                                    .map(|n| n.to_string_lossy().to_string())
                                    .unwrap_or_default()
                            ));
                            let copied = fs::copy(&path, &tmp)
                                .map_err(|e| format!("写入临时文件失败：{e}"))
                                .and_then(|_| {
                                    let file = fs::OpenOptions::new()
                                        .write(true)
                                        .open(&tmp)
                                        .map_err(|e| format!("打开临时文件失败：{e}"))?;
                                    file.sync_all().map_err(|e| format!("同步失败：{e}"))?;
                                    drop(file);
                                    fs::rename(&tmp, &target).map_err(|e| format!("替换失败：{e}"))
                                });
                            match copied {
                                Ok(_) => {
                                    APP.with(|slot| {
                                        slot.borrow_mut().status = Some((
                                            format!("副本已保存：{}", target.to_string_lossy()),
                                            true,
                                        ));
                                    });
                                    op_log(&format!("另存副本：{}", target.to_string_lossy()));
                                    let _ = DestroyWindow(hwnd);
                                }
                                Err(e) => {
                                    let _ = fs::remove_file(&tmp);
                                    message_box(
                                        hwnd,
                                        &HSTRING::from(format!("另存副本失败：{e}")),
                                        w!("保存失败"),
                                        MB_OK | MB_ICONERROR,
                                    );
                                }
                            }
                        }
                        let _ = parent;
                    }
                }
            } else if id == 4 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            EXPORT_RESULT.with(|slot| {
                let taken = slot.borrow_mut().take();
                if let Some(ctx) = taken {
                    let _ = DeleteObject(ctx.font);
                    let _ = EnableWindow(ctx.parent, true);
                    let _ = SetForegroundWindow(ctx.parent);
                    let _ = InvalidateRect(ctx.parent, None, false);
                    let _ = SetFocus(ctx.parent);
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 备份另存为的公共闸门：同步中或已有后台任务都拦，报告页与设置页共用同一判断。
fn backup_saveas_gate(app_busy: bool) -> Result<(), &'static str> {
    if SYNC_RUNNING.lock().map(|running| *running).unwrap_or(false) {
        return Err("正在同步，等同步完成后再备份");
    }
    if app_busy {
        return Err("后台任务进行中，等它完成后再备份");
    }
    Ok(())
}

fn run_job(job: BgJob) -> TaskResult {
    progress_set(30, "正在处理…");
    match job {
        BgJob::Export(kind, snap) => {
            progress_set(45, "正在生成文件…");
            let (label, result) = match kind {
                ExportKind::LedgerCsv => ("隐患台账 CSV", export_ledger_csv_snapshot(&snap)),
                ExportKind::InspectionsCsv => {
                    ("巡检记录 CSV", export_inspections_csv_snapshot(&snap))
                }
                ExportKind::LedgerXlsx6 => ("Excel 台账", export_ledger_xlsx6_snapshot(&snap)),
                ExportKind::InspectionWord => {
                    ("巡检记录 Word", export_inspection_word_snapshot(&snap))
                }
                ExportKind::InspectionWordSummary => (
                    "巡检记录 Word（仅汇总）",
                    export_inspection_word_snapshot_with(
                        &snap,
                        itm_docs::legacy_report::ReportSections::SummaryOnly,
                    ),
                ),
                ExportKind::InspectionWordDetail => (
                    "巡检记录 Word（仅明细）",
                    export_inspection_word_snapshot_with(
                        &snap,
                        itm_docs::legacy_report::ReportSections::DetailOnly,
                    ),
                ),
                ExportKind::TenantReportWord => {
                    ("承租单位走访报告 Word", export_tenant_report_snapshot(&snap))
                }
                ExportKind::TenantLedgerWord => {
                    ("承租隐患台账 Word", export_tenant_ledger_word_snapshot(&snap))
                }
                ExportKind::TenantLedgerXlsx => {
                    ("承租隐患台账 Excel", export_tenant_ledger_xlsx_snapshot(&snap))
                }
                ExportKind::LedgerWord => ("Word 台账", export_ledger_word_snapshot(&snap)),
            };
            match result {
                Ok(path) => {
                    progress_set(95, "正在完成…");
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    if let Ok(mut slot) = LAST_EXPORT.lock() {
                        *slot = Some(path.clone());
                    }
                    op_log(&format!("导出{label}：{name}"));
                    TaskResult::Message {
                        ok: true,
                        message: format!("已导出{label}：outputs/{name}"),
                        reload_dir: None,
                    }
                }
                Err(e) => TaskResult::Message {
                    ok: false,
                    message: format!("导出失败：{e}"),
                    reload_dir: None,
                },
            }
        }
        BgJob::PhotoPack {
            photos_root,
            project_key,
            project_name,
            month,
            kind,
            buildings,
            tenants,
        } => match export_photo_pack_with_progress(
            &photos_root,
            &project_key,
            &project_name,
            &month,
            kind,
            &buildings,
            &tenants,
            &|done, total| {
                let pct = if total > 0 {
                    10 + ((done as u32 * 80) / total.max(1) as u32)
                } else {
                    20
                };
                progress_set(pct.min(90), &format!("正在打包照片 {done}/{total}…"));
            },
            &progress_cancelled,
        ) {
            Ok(path) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                op_log(&format!("导出照片包：{name}"));
                TaskResult::Message {
                    ok: true,
                    message: format!("已导出照片包：outputs/{name}"),
                    reload_dir: None,
                }
            }
            Err(e) if e == "已取消" => {
                op_log("导出照片包：用户取消");
                TaskResult::Message {
                    ok: false,
                    message: "已取消照片包导出".to_string(),
                    reload_dir: None,
                }
            }
            Err(e) => TaskResult::Message {
                ok: false,
                message: format!("导出照片包失败：{e}"),
                reload_dir: None,
            },
        },
        BgJob::Backup { db_path, data_dir } => match export_backup_worker(&db_path, &data_dir) {
            Ok(path) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                op_log(&format!("生成备份 {name}"));
                TaskResult::Message {
                    ok: true,
                    message: format!("已备份：backups/{name}"),
                    reload_dir: None,
                }
            }
            Err(e) => TaskResult::Message {
                ok: false,
                message: format!("备份失败：{e}"),
                reload_dir: None,
            },
        },
        BgJob::BackupTo { db_path, data_dir, target } => {
            match export_backup_to(&db_path, &data_dir, &target) {
                Ok(path) => {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    op_log(&format!("备份另存为 {name}"));
                    TaskResult::Message {
                        ok: true,
                        message: format!("备份已保存：{}", path.to_string_lossy()),
                        reload_dir: None,
                    }
                }
                Err(e) => TaskResult::Message {
                    ok: false,
                    message: format!("备份另存失败：{e}"),
                    reload_dir: None,
                },
            }
        }
        BgJob::Restore { zip, root, dir } => {
            progress_set(35, "正在解压备份…");
            let Some(_lease) = acquire_restore_lease(Duration::from_secs(10)) else {
                return TaskResult::Restored {
                    ok: false,
                    message: "正在同步，等同步完成后再恢复备份".to_string(),
                    dataset: Dataset::load(dir),
                };
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                restore_backup_zip(&zip, &root)
            }));
            // 几 GB 照片恢复要几分钟：解压/校验/替换三段都要切换文字，不能一直停在 30%。
            progress_set(75, "正在校验备份…");
            let (ok, message) = match result {
                Ok(Ok(n)) => (true, restore_success_message(n)),
                Ok(Err(e)) => (false, format!("恢复失败：{e}")),
                Err(_) => (false, "恢复失败：恢复过程异常中断，请检查数据目录后重试".to_string()),
            };
            progress_set(90, "正在替换数据并重新读取…");
            TaskResult::Restored {
                ok,
                message,
                dataset: Dataset::load(dir),
            }
        }
        BgJob::Refresh { dir } => TaskResult::Reloaded(Dataset::load(dir)),
        BgJob::OnlineUpdate { root, url, current } => {
            match itm_sync::update::download_update(
                &root,
                &url,
                &itm_sync::update::RELEASE_PUBLIC_KEY,
                &current,
            ) {
                Ok(Some(found)) => TaskResult::Message {
                    ok: true,
                    message: format!(
                        "已下载更新 v{}，点「安装更新包」即可安装（重启生效）",
                        found.version
                    ),
                    reload_dir: None,
                },
                Ok(None) => TaskResult::Message {
                    ok: true,
                    message: format!("当前已是最新的 v{current}"),
                    reload_dir: None,
                },
                Err(e) => TaskResult::Message {
                    ok: false,
                    message: format!("在线更新失败：{e}"),
                    reload_dir: None,
                },
            }
        }
        BgJob::InstallUpdate { root, pkg } => {
            match itm_sync::update::install_update(&root, &pkg, &itm_sync::update::RELEASE_PUBLIC_KEY) {
                Ok(report) => TaskResult::Message {
                    ok: true,
                    message: format!(
                        "已安装更新 v{}（{} 个文件），请关闭并重新启动程序生效",
                        report.version, report.files
                    ),
                    reload_dir: None,
                },
                Err(e) => TaskResult::Message {
                    ok: false,
                    message: format!("安装更新失败：{e}"),
                    reload_dir: None,
                },
            }
        }
    }
}

fn spawn_job(hwnd: HWND, job: BgJob, label: &'static str) -> bool {
    // 只有照片包导出支持安全取消（逐文件检查取消标记）；其余任务不可中途打断。
    let cancelable = matches!(job, BgJob::PhotoPack { .. });
    if let Ok(mut running) = TASK_RUNNING.lock() {
        if *running {
            return false;
        }
        *running = true;
    }
    reset_progress_cancel(cancelable);
    APP.with(|slot| slot.borrow_mut().busy = Some(label));
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
        open_progress_window(hwnd, label);
    }
    progress_set(5, "正在准备…");
    let hwnd_val = hwnd.0;
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_job(job)))
            .unwrap_or_else(|_| TaskResult::Message {
                ok: false,
                message: "后台任务异常退出，请重试".to_string(),
                reload_dir: None,
            });
        progress_set(100, "已完成");
        if let Ok(mut slot) = TASK_RESULT.lock() {
            *slot = Some(result);
        }
        // TASK_RUNNING 交给主窗 WM_TASK_DONE 处理完再清：
        // 否则用户恰在「置空闲」与「投递完成消息」之间开新任务，会复用旧进度窗。
        unsafe {
            if IsWindow(HWND(hwnd_val)).as_bool() {
                let _ = PostMessageW(HWND(hwnd_val), WM_TASK_DONE, WPARAM(0), LPARAM(0));
            }
        }
    });
    true
}

unsafe fn fill_rect(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    rgb: (f32, f32, f32),
) {
    brush.SetColor(&color(rgb));
    let rect = D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h };
    target.FillRectangle(&rect, brush);
}

unsafe fn fill_round(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    rgb: (f32, f32, f32),
) {
    brush.SetColor(&color(rgb));
    let rect = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h },
        radiusX: radius,
        radiusY: radius,
    };
    target.FillRoundedRectangle(&rect, brush);
}

unsafe fn stroke_round(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    rgb: (f32, f32, f32),
    width: f32,
) {
    brush.SetColor(&color(rgb));
    let rect = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h },
        radiusX: radius,
        radiusY: radius,
    };
    target.DrawRoundedRectangle(&rect, brush, width, None);
}

unsafe fn stroke_line(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    rgb: (f32, f32, f32),
    width: f32,
) {
    brush.SetColor(&color(rgb));
    target.DrawLine(
        D2D_POINT_2F { x: x1, y: y1 },
        D2D_POINT_2F { x: x2, y: y2 },
        brush,
        width,
        None,
    );
}

unsafe fn stroke_ellipse(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    rgb: (f32, f32, f32),
    width: f32,
) {
    brush.SetColor(&color(rgb));
    let ellipse = windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
        point: D2D_POINT_2F { x: x + w / 2.0, y: y + h / 2.0 },
        radiusX: w / 2.0,
        radiusY: h / 2.0,
    };
    target.DrawEllipse(&ellipse, brush, width, None);
}

unsafe fn fill_ellipse(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    rgb: (f32, f32, f32),
) {
    brush.SetColor(&color(rgb));
    let ellipse = windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
        point: D2D_POINT_2F { x: x + w / 2.0, y: y + h / 2.0 },
        radiusX: w / 2.0,
        radiusY: h / 2.0,
    };
    target.FillEllipse(&ellipse, brush);
}

fn char_width(ch: char, size: f32) -> f32 {
    match ch {
        ' ' => size * 0.30,
        'i' | 'l' | 'I' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' => size * 0.30,
        'm' | 'w' | 'M' | 'W' | '@' => size * 0.86,
        'A'..='Z' => size * 0.68,
        '0'..='9' => size * 0.58,
        c if (c as u32) < 128 => size * 0.56,
        _ => size * 1.0,
    }
}

fn text_width_estimate(text: &str, size: f32) -> f32 {
    text.chars().map(|ch| char_width(ch, size)).sum()
}

/// 粗略按字宽截断并补省略号；表格列宽固定时避免文字被硬切。
fn ellipsize(text: &str, max_w: f32, size: f32) -> String {
    if text_width_estimate(text, size) <= max_w {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0.0;
    let limit = (max_w - size).max(0.0);
    for ch in text.chars() {
        let w = char_width(ch, size);
        if used + w > limit {
            break;
        }
        used += w;
        out.push(ch);
    }
    out.push('…');
    out
}

unsafe fn draw_nav_icon(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    page: Page,
    x: f32,
    y: f32,
    rgb: (f32, f32, f32),
) {
    let s = 18.0;
    match page {
        Page::Dashboard => {
            for (dx, dy, w, h) in [(0.0, 0.0, 7.0, 7.0), (10.0, 0.0, 8.0, 7.0), (0.0, 10.0, 7.0, 8.0), (10.0, 10.0, 8.0, 8.0)] {
                fill_round(target, brush, x + dx, y + dy, w, h, 2.0, rgb);
            }
        }
        Page::Buildings => {
            fill_round(target, brush, x + 1.0, y + 8.0, 4.5, 10.0, 1.5, rgb);
            fill_round(target, brush, x + 7.0, y + 2.0, 4.5, 16.0, 1.5, rgb);
            fill_round(target, brush, x + 13.0, y + 6.0, 4.5, 12.0, 1.5, rgb);
        }
        Page::Inspections => {
            stroke_round(target, brush, x + 1.0, y + 1.0, s - 2.0, s - 2.0, 3.0, rgb, 1.5);
            stroke_line(target, brush, x + 4.5, y + 9.0, x + 8.0, y + 12.5, rgb, 1.7);
            stroke_line(target, brush, x + 8.0, y + 12.5, x + 13.5, y + 5.5, rgb, 1.7);
        }
        Page::Tenants => {
            fill_ellipse(target, brush, x + 5.0, y + 1.5, 8.0, 8.0, rgb);
            fill_round(target, brush, x + 1.5, y + 11.0, 15.0, 6.0, 3.0, rgb);
        }
        Page::Ledger => {
            stroke_round(target, brush, x + 1.5, y + 0.5, s - 3.0, s - 1.0, 2.5, rgb, 1.5);
            for dy in [5.0, 9.0, 13.0] {
                stroke_line(target, brush, x + 5.0, y + dy, x + 13.0, y + dy, rgb, 1.4);
            }
        }
        Page::Library => {
            for (dy, w) in [(2.0, 14.0), (7.5, 11.0), (13.0, 14.0)] {
                fill_round(target, brush, x + 2.0, y + dy, w, 2.6, 1.2, rgb);
            }
        }
        Page::Reports => {
            stroke_round(target, brush, x + 1.5, y + 1.0, s - 3.0, s - 2.0, 2.5, rgb, 1.5);
            fill_rect(target, brush, x + 5.0, y + 10.0, 2.2, 4.5, rgb);
            fill_rect(target, brush, x + 8.6, y + 7.0, 2.2, 7.5, rgb);
            fill_rect(target, brush, x + 12.2, y + 4.5, 2.2, 10.0, rgb);
        }
        Page::Settings => {
            for (dy, knob_x) in [(4.0, 12.5), (9.0, 6.0), (14.0, 11.0)] {
                stroke_line(target, brush, x + 1.0, y + dy, x + 17.0, y + dy, rgb, 1.4);
                fill_ellipse(target, brush, x + knob_x - 2.0, y + dy - 2.0, 4.5, 4.5, rgb);
            }
        }
    }
}

unsafe fn draw_stat_icon(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    kind: usize,
    x: f32,
    y: f32,
    rgb: (f32, f32, f32),
) {
    match kind {
        0 => {
            fill_round(target, brush, x + 1.0, y + 4.0, 7.0, 4.0, 1.5, rgb);
            fill_round(target, brush, x + 1.0, y + 7.0, 16.0, 9.0, 2.0, rgb);
        }
        1 => {
            fill_round(target, brush, x + 2.0, y + 7.0, 4.0, 10.0, 1.0, rgb);
            fill_round(target, brush, x + 7.5, y + 2.0, 4.0, 15.0, 1.0, rgb);
            fill_round(target, brush, x + 13.0, y + 5.0, 4.0, 12.0, 1.0, rgb);
        }
        2 => {
            fill_round(target, brush, x + 2.0, y + 2.0, 14.0, 15.0, 3.0, rgb);
            stroke_line(target, brush, x + 6.0, y + 7.0, x + 12.0, y + 7.0, palette().white, 1.5);
            stroke_line(target, brush, x + 6.0, y + 11.0, x + 12.0, y + 11.0, palette().white, 1.5);
        }
        _ => {
            fill_ellipse(target, brush, x + 2.0, y + 2.0, 14.0, 14.0, rgb);
            stroke_line(target, brush, x + 9.0, y + 6.0, x + 9.0, y + 10.0, palette().white, 1.7);
            fill_ellipse(target, brush, x + 7.9, y + 12.0, 2.2, 2.2, palette().white);
        }
    }
}

unsafe fn draw_pill(
    ui: &Ui,
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    kind: CellKind,
    text: &str,
) {
    let (bg, fg) = match kind {
        CellKind::Ok => (palette().success_bg, palette().success),
        CellKind::Bad => (palette().danger_bg, palette().danger),
        CellKind::Warn => (palette().warn_bg, palette().warn),
        _ => (palette().table_head, palette().muted),
    };
    fill_round(target, brush, x, y, w, h, h / 2.0, bg);
    fill_ellipse(target, brush, x + 9.0, y + h / 2.0 - 2.2, 4.4, 4.4, fg);
    let pill_text = ellipsize(text, (w - 22.0).max(1.0), 11.5);
    draw_text(ui, target, brush, &pill_text, x + 17.0, y, (w - 22.0).max(1.0), h, &ui.pill, fg);
}

struct LayoutCacheEntry {
    format: usize,
    text: String,
    w: u32,
    h: u32,
    layout: IDWriteTextLayout,
}

thread_local! {
    static LAYOUT_CACHE: RefCell<HashMap<u64, Vec<LayoutCacheEntry>>> = RefCell::new(HashMap::new());
}

fn fnv_bytes(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= b as u64;
        *hash = hash.wrapping_mul(0x100000001b3);
    }
}

fn layout_hash(format: usize, text: &str, w: u32, h: u32) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    fnv_bytes(&mut hash, &format.to_le_bytes());
    fnv_bytes(&mut hash, &w.to_le_bytes());
    fnv_bytes(&mut hash, &h.to_le_bytes());
    fnv_bytes(&mut hash, text.as_bytes());
    hash
}

unsafe fn draw_text(
    ui: &Ui,
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    text: &str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    format: &IDWriteTextFormat,
    rgb: (f32, f32, f32),
) {
    let format_ptr = format.as_raw() as usize;
    let wb = w.to_bits();
    let hb = h.to_bits();
    let hash = layout_hash(format_ptr, text, wb, hb);
    let layout = LAYOUT_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some(bucket) = map.get(&hash) {
            if let Some(entry) = bucket.iter().find(|e| {
                e.format == format_ptr && e.w == wb && e.h == hb && e.text == text
            }) {
                return Some(entry.layout.clone());
            }
        }
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let Ok(layout) = ui.dwrite.CreateTextLayout(&utf16, format, w, h) else {
            return None;
        };
        let total: usize = map.values().map(|v| v.len()).sum();
        if total >= 2048 {
            map.clear();
        }
        map.entry(hash).or_default().push(LayoutCacheEntry {
            format: format_ptr,
            text: text.to_string(),
            w: wb,
            h: hb,
            layout: layout.clone(),
        });
        Some(layout)
    });
    let Some(layout) = layout else {
        return;
    };
    brush.SetColor(&color(rgb));
    target.DrawTextLayout(
        D2D_POINT_2F { x, y },
        &layout,
        brush,
        windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_GATE_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn date_and_month_validation_is_strict() {
        assert!(valid_year_month("2026-12"));
        assert!(valid_year_month("2026-01"));
        assert!(!valid_year_month("2026-00"));
        assert!(!valid_year_month("2026-13"));
        assert!(!valid_year_month("2026-1"));
        assert!(!valid_year_month("26-12"));
        assert!(valid_date("2024-02-29"));
        assert!(!valid_date("2026-02-29"));
        assert!(valid_date("2026-12-31"));
        assert!(!valid_date("2026-04-31"));
        assert!(!valid_date("2026-00-10"));
        assert!(!valid_date("2026-1-05"));
        assert!(!valid_date("二〇二六-十二-〇五"));
    }

    #[test]
    fn date_key_normalizes_unpadded_dates() {
        assert_eq!(data::date_key("2026-1-5"), (2026, 1, 5));
        assert_eq!(data::date_key("2026-01-05"), (2026, 1, 5));
        assert!(data::date_key("2026-12-01") > data::date_key("2026-1-5"));
    }

    #[test]
    fn close_date_compare_handles_unpadded_found_dates() {
        let before = |close: &str, found: &str| data::date_key(close) < data::date_key(found);
        assert!(before("2026-1-4", "2026-01-05"));
        assert!(!before("2026-1-5", "2026-01-05"));
        assert!(before("2026-01-04", "2026-1-5"));
    }

    #[test]
    fn sync_address_syntax_is_checked_without_dns() {
        assert!(valid_sync_addr("192.168.1.20:7837"));
        assert!(valid_sync_addr("desktop.local:7837"));
        assert!(valid_sync_addr("[::1]:7837"));
        assert!(!valid_sync_addr(""));
        assert!(!valid_sync_addr("abc:def"));
        assert!(!valid_sync_addr("1.2.3.4:0"));
        assert!(!valid_sync_addr("1.2.3.4:70000"));
        assert!(!valid_sync_addr("bad host:7837"));
        assert!(!valid_sync_addr("no-port"));
    }

    #[test]
    fn high_contrast_palette_has_strong_contrast() {
        let hc = Theme::high_contrast();
        assert!(hc.bg.0 < 0.05 && hc.text.0 > 0.95);
        assert!(hc.accent.0 > 0.9 && hc.accent.1 > 0.8);
        assert!(hc.white.0 < 0.05, "高对比度下强调色上的文字应为黑色");
        assert!(hc.is_dark());
        assert!(hc.border.0 > 0.9);
    }

    #[test]
    fn theme_text_pairs_meet_wcag_aa_contrast() {
        fn lum(c: Rgb) -> f32 {
            let f = |v: f32| {
                if v <= 0.03928 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * f(c.0) + 0.7152 * f(c.1) + 0.0722 * f(c.2)
        }
        fn contrast(a: Rgb, b: Rgb) -> f32 {
            let (la, lb) = (lum(a), lum(b));
            (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
        }
        for theme in [Theme::light(), Theme::dark(), Theme::high_contrast()] {
            for (name, c) in [
                ("sidebar_text", theme.sidebar_text),
                ("sidebar_muted", theme.sidebar_muted),
                ("sidebar_text_bright", theme.sidebar_text_bright),
            ] {
                let ratio = contrast(c, theme.sidebar);
                assert!(ratio >= 4.5, "{name} 对比度不足：{ratio:.2}");
            }
            for (name, c) in [("text", theme.text), ("muted", theme.muted)] {
                let ratio = contrast(c, theme.surface);
                assert!(ratio >= 4.5, "{name} 对比度不足：{ratio:.2}");
            }
        }
    }

    #[test]
    fn focus_targets_cover_nav_and_settings_cards() {
        let app = App {
            page: Page::Settings,
            data: Dataset::empty(PathBuf::from("."), ""),
            scroll: 0,
            scroll_max: 0,
            last_h: 0.0,
            status: None,
            filter: String::new(),
            month_filter: String::new(),
            ledger_selected: Vec::new(),
            search_focused: false,
            theme_mode: ThemeMode::System,
            hover_nav: None,
            hover_row: None,
            hover_btn: None,
            pressed_btn: None,
            press_hit: None,
            search_hover: false,
            scroll_dragging: false,
            scrollbar_hover: false,
            busy: None,
            status_seen: None,
            status_deadline: None,
            diag: None,
            rows_cache: None,
            device_id: String::new(),
            focus: None,
            focus_row: 0,
        };
        let targets = focus_targets(&app, 1200.0, 800.0);
        assert!(targets.contains(&Hit::Nav(0)));
        assert!(targets.contains(&Hit::Nav(NAV.len())));
        assert!(targets.contains(&Hit::Button(50)));
        assert!(targets.contains(&Hit::Button(70)));
        assert!(targets.contains(&Hit::Button(72)));
        assert!(targets.contains(&Hit::Button(73)));
        assert!(targets.contains(&Hit::Button(74)));
        assert!(targets.contains(&Hit::Button(75)));
        for code in [50u8, 70, 72, 73, 74, 75] {
            let (_, _, _, _) = hit_rect(&app, 1200.0, 800.0, Hit::Button(code)).unwrap();
        }
    }

    fn test_app(page: Page) -> App {
        App {
            page,
            data: Dataset::empty(PathBuf::from("."), ""),
            scroll: 0,
            scroll_max: 0,
            last_h: 0.0,
            status: None,
            filter: String::new(),
            month_filter: String::new(),
            ledger_selected: Vec::new(),
            search_focused: false,
            theme_mode: ThemeMode::System,
            hover_nav: None,
            hover_row: None,
            hover_btn: None,
            pressed_btn: None,
            press_hit: None,
            search_hover: false,
            scroll_dragging: false,
            scrollbar_hover: false,
            busy: None,
            status_seen: None,
            status_deadline: None,
            diag: None,
            rows_cache: None,
            device_id: String::new(),
            focus: None,
            focus_row: 0,
        }
    }

    #[test]
    fn hit_rect_maps_backup_buttons_by_position() {
        let mut app = test_app(Page::Reports);
        for scroll in [0, 100] {
            app.scroll = scroll;
            let r21 = hit_rect(&app, 1200.0, 1000.0, Hit::Button(21)).unwrap();
            let r20 = hit_rect(&app, 1200.0, 1000.0, Hit::Button(20)).unwrap();
            let s = scroll as f32;
            let left = backup_button_rect(0, SIDEBAR_W + PAD, 1200.0 - SIDEBAR_W - 2.0 * PAD);
            let right = backup_button_rect(1, SIDEBAR_W + PAD, 1200.0 - SIDEBAR_W - 2.0 * PAD);
            assert_eq!(r21, (left.0, left.1 - s, left.2, left.3));
            assert_eq!(r20, (right.0, right.1 - s, right.2, right.3));
            assert!(r21.0 < r20.0, "恢复按钮在左、立即备份在右");
        }
    }

    #[test]
    fn focus_order_matches_visual_reading_order() {
        let pos = |app: &App, hit: Hit| focus_targets(app, 1200.0, 800.0).iter().position(|t| *t == hit).unwrap();
        let settings = test_app(Page::Settings);
        assert!(pos(&settings, Hit::Button(72)) < pos(&settings, Hit::Button(70)));
        assert!(pos(&settings, Hit::Button(75)) < pos(&settings, Hit::Button(74)));
        assert!(pos(&settings, Hit::Button(74)) < pos(&settings, Hit::Button(73)));
        let reports = test_app(Page::Reports);
        assert!(pos(&reports, Hit::Button(23)) < pos(&reports, Hit::Button(24)));
        assert!(pos(&reports, Hit::Button(24)) < pos(&reports, Hit::Button(25)));
        assert!(pos(&reports, Hit::Button(25)) < pos(&reports, Hit::Button(10)));
        let ledger = test_app(Page::Ledger);
        assert!(pos(&ledger, Hit::Button(65)) < pos(&ledger, Hit::Button(64)));
        let dashboard = test_app(Page::Dashboard);
        assert!(pos(&dashboard, Hit::Button(66)) < pos(&dashboard, Hit::Button(1)));
    }

    #[test]
    fn keyboard_focus_scrolls_targets_into_view() {
        // 报告页：滚到下方后顶部导出按钮不再算可见；ensure_hit_visible 能把屏外按钮滚回可见区。
        let mut app = test_app(Page::Reports);
        let (cw, ch) = (1200.0, 640.0);
        app.scroll = 622;
        assert!(!hit_visible(&app, cw, ch, Hit::Button(10)) || hit_rect(&app, cw, ch, Hit::Button(10)).map(|(_, y, _, _)| y >= 96.0).unwrap_or(false));
        for hit in [Hit::Button(10), Hit::Button(16), Hit::Button(22)] {
            ensure_hit_visible(&mut app, cw, ch, hit);
            assert!(hit_visible(&app, cw, ch, hit), "{hit:?} 应滚到可见区");
        }
        // 设置页：150% 缩放下已滚过的主题按钮不应算可见，滚动后恢复可见。
        let mut app = test_app(Page::Settings);
        app.scroll = 430;
        assert!(!visible_focus_targets(&app, 869.0, 427.0).contains(&Hit::Button(40)));
        ensure_hit_visible(&mut app, 869.0, 427.0, Hit::Button(40));
        assert!(hit_visible(&app, 869.0, 427.0, Hit::Button(40)));
        ensure_hit_visible(&mut app, 869.0, 427.0, Hit::Button(75));
        assert!(hit_visible(&app, 869.0, 427.0, Hit::Button(75)));
    }

    #[test]
    fn hit_disabled_matches_busy_and_selection_rules() {
        let mut app = test_app(Page::Ledger);
        assert!(hit_disabled(&app, Hit::Button(64)));
        assert!(hit_disabled(&app, Hit::Button(65)));
        app.ledger_selected.push("anomaly:x".to_string());
        assert!(!hit_disabled(&app, Hit::Button(64)));
        app.busy = Some("正在同步…");
        assert!(hit_disabled(&app, Hit::Button(64)));
        assert!(!hit_disabled(&app, Hit::Nav(0)));
        let mut settings = test_app(Page::Settings);
        settings.busy = Some("正在备份…");
        assert!(hit_disabled(&settings, Hit::Button(73)));
        assert!(hit_disabled(&settings, Hit::Button(74)));
        assert!(!hit_disabled(&settings, Hit::Button(75)));
        assert!(!hit_disabled(&settings, Hit::Button(50)));
    }

    #[test]
    fn status_should_announce_and_snapshot_include_status() {
        let a = "已同步".to_string();
        let b = "同步失败".to_string();
        assert!(status_should_announce(None, Some(&a)));
        assert!(!status_should_announce(Some(&a), Some(&a)));
        assert!(!status_should_announce(Some(&a), None));
        assert!(status_should_announce(Some(&a), Some(&b)));
        let mut app = test_app(Page::Dashboard);
        app.status = Some(("测试提示".to_string(), true));
        sync_a11y_snapshot(HWND(0), &app, 1200.0, 800.0);
        let snap = a11y::current_snapshot();
        assert!(snap.window_desc.contains("；提示：测试提示"), "{}", snap.window_desc);
    }

    #[test]
    fn csv_escape_handles_formula_and_newlines() {
        assert_eq!(csv_escape("=SUM(A1)"), "'=SUM(A1)");
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
        assert_eq!(csv_escape("a\rb"), "\"a\rb\"");
        assert_eq!(csv_escape("正常"), "正常");
    }

    #[test]
    fn floor_text_normalizes_like_legacy() {
        assert_eq!(normalize_floor_text("地下一层"), "B1");
        assert_eq!(normalize_floor_text("地下室二层"), "B2");
        assert_eq!(normalize_floor_text("负一层"), "B1");
        assert_eq!(normalize_floor_text("第2层"), "2F");
        assert_eq!(normalize_floor_text("二楼"), "2F");
        assert_eq!(normalize_floor_text("首层"), "1F");
        assert_eq!(normalize_floor_text("B1层"), "B1");
        assert_eq!(normalize_floor_text("2号楼"), "2号楼");
        assert_eq!(normalize_floor_text("两楼之间"), "两楼之间");
        assert_eq!(
            normalize_floor_text("一楼东侧应急灯不亮；二楼西侧灭火器过期"),
            "1F东侧应急灯不亮；2F西侧灭火器过期"
        );
    }

    #[test]
    fn pinyin_initials_match_search() {
        assert_eq!(pinyin_initials("电信"), "dx");
        assert_eq!(pinyin_initials("1#公寓"), "1gy");
        assert!(matches_query(&["亳州学院南湖校区"], "bzxy"));
        assert!(matches_query(&["创新楼"], "创新"));
        assert!(matches_query(&["创新楼", "消火栓系统"], "cx xhs"));
    }

    #[test]
    fn tenant_problem_split_normalizes_floor_and_dedups() {
        let items = split_tenant_problem_text("一楼东侧应急灯不亮、二楼西侧灭火器过期、一楼东侧应急灯不亮");
        assert_eq!(items, vec!["1F东侧应急灯不亮", "2F西侧灭火器过期"]);
    }

    #[test]
    fn advice_src_on_save_marks_manual_edit() {
        assert_eq!(advice_src_on_save("auto", "原文", Some("原文")), "auto");
        assert_eq!(advice_src_on_save("auto", "  原文  ", Some("原文")), "auto");
        assert_eq!(advice_src_on_save("auto", "手改了", Some("原文")), "");
        assert_eq!(advice_src_on_save("auto", "手改了", None), "");
        assert_eq!(advice_src_on_save("", "手填", Some("原文")), "");
    }

    #[test]
    fn tenant_advice_prefers_library_exact_match() {
        let library = vec![(
            "灭火器过期".to_string(),
            "库里的专属建议".to_string(),
        )];
        let out = tenant_advice_for(&["灭火器过期".to_string()], &library);
        assert_eq!(out, "1. 库里的专属建议");
    }

    #[test]
    fn tenant_advice_splits_clauses_and_dedups() {
        let out = tenant_advice_for(
            &["一楼应急照明不亮、二楼疏散通道堵塞".to_string(), "应急照明故障".to_string()],
            &[],
        );
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert!(lines[0].contains("应急照明"), "{out}");
        assert!(lines[1].contains("疏散通道"), "{out}");
    }

    #[test]
    fn tenant_advice_matches_water_hose_and_fallback_rules() {
        let out = tenant_advice_for(&["消火栓箱内水带水枪头缺失".to_string()], &[]);
        assert!(out.contains("消防水带"), "{out}");
        assert!(out.contains("水枪头"), "{out}");
        let out2 = tenant_advice_for(&["消防设施未保持完好".to_string()], &[]);
        assert!(out2.contains("限期整改"), "{out2}");
    }

    #[test]
    fn tenant_advice_uses_generic_advice_when_nothing_matches() {
        let out = tenant_advice_for(&["现场堆放杂物".to_string()], &[]);
        assert_eq!(
            out,
            "1. 建议限期整改，整改完成后由监督管理部门复查，并留存整改前后照片。"
        );
        assert_eq!(tenant_advice_for(&[], &[]), "");
        assert_eq!(tenant_advice_for(&["   ".to_string()], &[]), "");
    }

    #[test]
    fn tenant_advice_accepts_multiple_problems_and_skips_empty() {
        let out = tenant_advice_for(
            &["".to_string(), "灭火器过期".to_string(), "防火卷帘下方堆放杂物".to_string()],
            &[],
        );
        assert!(out.contains("灭火器"), "{out}");
        assert!(out.contains("防火卷帘"), "{out}");
        assert!(out.starts_with("1. "), "{out}");
    }

    #[test]
    fn tenant_advice_specific_rule_suppresses_generic_duplicate() {
        let out = tenant_advice_for(&["1F后厨北走道1具灭火器过期".to_string()], &[]);
        assert!(out.contains("立即更换、充装或补配灭火器"), "{out}");
        assert!(
            !out.contains("立即检查灭火器配置、压力和有效期"),
            "命中具体规则后不应再补同组泛建议：{out}"
        );
    }

    #[test]
    fn restore_block_reason_tracks_sync_flag_and_gate() {
        let guard = TEST_GATE_LOCK.lock().unwrap();
        if let Ok(mut running) = SYNC_RUNNING.lock() {
            *running = false;
        }
        assert_eq!(restore_block_reason(), None);
        if let Ok(mut running) = SYNC_RUNNING.lock() {
            *running = true;
        }
        assert_eq!(
            restore_block_reason(),
            Some("正在同步，等同步完成后再恢复备份")
        );
        if let Ok(mut running) = SYNC_RUNNING.lock() {
            *running = false;
        }
        let lease = acquire_sync_lease(Duration::from_millis(50)).expect("应取得同步租约");
        assert!(acquire_restore_lease(Duration::from_millis(20)).is_none());
        assert!(restore_block_reason().is_some());
        drop(lease);
        assert!(!sync_or_restore_active());
        drop(guard);
    }

    #[test]
    fn restore_lease_waits_for_sync_and_times_out_cleanly() {
        let guard = TEST_GATE_LOCK.lock().unwrap();
        let lease = acquire_sync_lease(Duration::from_millis(50)).expect("应取得同步租约");
        assert!(acquire_restore_lease(Duration::from_millis(30)).is_none());
        // 超时后必须把 restoring 复位，否则后续同步和恢复都会被永久卡死。
        let sync_after = acquire_sync_lease(Duration::from_millis(50));
        assert!(sync_after.is_ok(), "超时不应留下 restoring 标志");
        drop(sync_after);
        drop(lease);
        let restore = acquire_restore_lease(Duration::from_millis(50));
        assert!(restore.is_some());
        // 恢复独占期间，新同步必须被拒。
        assert!(acquire_sync_lease(Duration::from_millis(20)).is_err());
        drop(restore);
        assert!(acquire_sync_lease(Duration::from_millis(50)).is_ok());
        drop(guard);
    }

    fn tenant_visit_for_test(
        tenant: &str,
        month: &str,
        date: &str,
        status: &str,
        advice: &str,
        advice_src: &str,
        problems: &[&str],
    ) -> TenantVisitRow {
        TenantVisitRow {
            id: format!("visit-{tenant}-{month}"),
            custom: true,
            tenant_id: format!("tenant-{tenant}"),
            tenant: tenant.to_string(),
            project: "测试项目".to_string(),
            project_key: "project-test".to_string(),
            month: month.to_string(),
            date: date.to_string(),
            status: status.to_string(),
            advice: advice.to_string(),
            advice_src: advice_src.to_string(),
            issues: problems
                .iter()
                .enumerate()
                .map(|(i, desc)| data::IssueItem {
                    id: format!("issue-{i}"),
                    desc: desc.to_string(),
                    base: false,
                })
                .collect(),
            photos: 0,
        }
    }

    #[test]
    fn tenant_template_value_reads_legacy_fields_with_defaults() {
        use itm_docs::legacy_report::{
            TENANT_REPORT_DEFAULT_CLOSING, TENANT_REPORT_DEFAULT_TITLE,
        };
        let empty = tenant_template_from_value(&serde_json::json!({}));
        assert_eq!(empty.title, TENANT_REPORT_DEFAULT_TITLE);
        assert!(empty.unit.is_empty());
        assert!(empty.staff.is_empty());
        assert!(empty.intro.is_empty());
        assert!(empty.default_advice.is_empty());
        assert_eq!(empty.closing, TENANT_REPORT_DEFAULT_CLOSING);
        assert!(empty.include_photos);

        let custom = tenant_template_from_value(&serde_json::json!({
            "报告标题": "  自定义标题  ",
            "检查单位": " 模板单位 ",
            "检查人员": " 张三 ",
            "报告说明": "说明{项目名称}",
            "默认整改建议": " 请立即整改 ",
            "结尾说明": "",
            "附现场照片": false
        }));
        assert_eq!(custom.title, "自定义标题");
        assert_eq!(custom.unit, "模板单位");
        assert_eq!(custom.staff, "张三");
        assert_eq!(custom.intro, "说明{项目名称}");
        assert_eq!(custom.default_advice, "请立即整改");
        assert_eq!(custom.closing, "", "显式空结尾说明应可关闭结尾段");
        assert!(!custom.include_photos);
        // 标题为空/纯空格时回落到默认标题（旧版 raw_field 行为）。
        let blank = tenant_template_from_value(&serde_json::json!({ "报告标题": "   " }));
        assert_eq!(blank.title, TENANT_REPORT_DEFAULT_TITLE);
    }

    #[test]
    fn tenant_template_files_project_override_global_and_corrupt_is_reported() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("tenant-template-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(dir.join("tenant_report_templates")).unwrap();
        // 只有旧全局模板时，所有项目都回退读取它。
        std::fs::write(
            dir.join("tenant_report_template.json"),
            r#"{"报告标题":"全局模板","检查单位":"全局单位"}"#,
        )
        .unwrap();
        let from_global = load_tenant_report_options(&dir, "甲项目").unwrap();
        assert_eq!(from_global.title, "全局模板");
        assert_eq!(from_global.unit, "全局单位");
        // 项目级模板优先于旧全局模板，且按项目名隔离。
        std::fs::write(
            dir.join("tenant_report_templates").join("甲项目.json"),
            r#"{"报告标题":"甲项目模板","附现场照片":false}"#,
        )
        .unwrap();
        let jia = load_tenant_report_options(&dir, "甲项目").unwrap();
        assert_eq!(jia.title, "甲项目模板");
        assert!(!jia.include_photos);
        let yi = load_tenant_report_options(&dir, "乙项目").unwrap();
        assert_eq!(yi.title, "全局模板");
        assert!(yi.include_photos);
        // 损坏模板要明确报错，不静默退回默认。
        std::fs::write(
            dir.join("tenant_report_templates").join("甲项目.json"),
            "{ not json",
        )
        .unwrap();
        let err = load_tenant_report_options(&dir, "甲项目").unwrap_err();
        assert!(err.contains("报告模板文件损坏"), "错误应指明模板损坏：{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tenant_report_advice_recomputes_auto_and_falls_back_to_template_default() {
        let library = vec![("灭火器过期".to_string(), "更换灭火器".to_string())];
        let auto = tenant_visit_for_test(
            "甲",
            "2026-12",
            "2026-12-01",
            "异常",
            "1. 保存时的旧建议",
            "auto",
            &["灭火器过期"],
        );
        assert_eq!(
            tenant_report_advice(&auto, &library, "模板默认建议"),
            "1. 更换灭火器",
            "自动来源应按当前词库重算"
        );
        let manual = tenant_visit_for_test(
            "甲",
            "2026-12",
            "2026-12-01",
            "异常",
            "人工填写建议",
            "manual",
            &["灭火器过期"],
        );
        assert_eq!(
            tenant_report_advice(&manual, &library, "模板默认建议"),
            "人工填写建议",
            "手填建议不得被自动规则覆盖"
        );
        let empty_manual = tenant_visit_for_test(
            "甲",
            "2026-12",
            "2026-12-01",
            "异常",
            "",
            "manual",
            &["现场堆放杂物"],
        );
        assert_eq!(
            tenant_report_advice(&empty_manual, &library, "模板默认建议"),
            "",
            "手填清空且有实际问题时应尊重用户清空"
        );
        let no_problem = tenant_visit_for_test(
            "甲",
            "2026-12",
            "2026-12-01",
            "异常",
            "",
            "manual",
            &[],
        );
        assert_eq!(
            tenant_report_advice(&no_problem, &library, "模板默认建议"),
            "模板默认建议",
            "没有发现问题时应回落到模板默认整改建议"
        );
    }

    #[test]
    fn export_visits_follow_saved_tenant_order() {
        let mut visits = vec![
            tenant_visit_for_test("乙", "2026-12", "2026-12-03", "正常", "", "", &[]),
            tenant_visit_for_test("名册外", "2026-12", "2026-12-02", "正常", "", "", &[]),
            tenant_visit_for_test("甲", "2026-12", "2026-12-01", "正常", "", "", &[]),
            tenant_visit_for_test("丙", "2026-12", "2026-12-05", "正常", "", "", &[]),
            tenant_visit_for_test("甲", "2026-11", "2026-11-01", "正常", "", "", &[]),
        ];
        let names = vec!["丙".to_string(), "甲".to_string(), "乙".to_string()];
        sort_visits_in_tenant_order(&mut visits, &names);
        let order: Vec<(&str, &str)> = visits
            .iter()
            .map(|v| (v.month.as_str(), v.tenant.as_str()))
            .collect();
        assert_eq!(
            order,
            vec![
                ("2026-12", "丙"),
                ("2026-12", "甲"),
                ("2026-12", "乙"),
                ("2026-12", "名册外"),
                ("2026-11", "甲"),
            ]
        );
    }

    #[test]
    fn restore_messages_include_resync_hint() {
        let confirm = restore_confirm_message("backup_1.zip");
        assert!(confirm.contains("保留本机设备身份"));
        assert!(confirm.contains("先同步一次"));
        assert!(confirm.ends_with("确定继续？"));
        let done = restore_success_message(42);
        assert!(done.contains("42 个条目"));
        assert!(done.contains("先同步一次"), "恢复成功提示也必须提醒重新同步：{done}");
        // 两个恢复入口共用同一份确认文案（设置页与回收站）。
        let recycled = restore_confirm_message("备份 2026-12-18");
        assert!(recycled.contains("保留本机设备身份") && recycled.contains("先同步一次"));
    }

    #[test]
    fn edit_snapshot_detects_concurrent_row_change() {
        let systems = vec![data::SystemRow {
            name: "消火栓".into(),
            ok: true,
            findings: vec![data::FindingItem {
                id: "f1".into(),
                system: "消火栓".into(),
                desc: "水带丢失".into(),
                base: true,
            }],
        }];
        let a = inspection_snapshot_from("2026-12-01", &[], "处理", &systems);
        assert_eq!(a, inspection_snapshot_from("2026-12-01", &[], "处理", &systems));
        assert_ne!(a, inspection_snapshot_from("2026-12-02", &[], "处理", &systems));
        let mut changed = systems.clone();
        changed[0].findings[0].desc = "水带破损".into();
        assert_ne!(a, inspection_snapshot_from("2026-12-01", &[], "处理", &changed));
        let issues = vec![data::IssueItem { id: "i1".into(), desc: "问题".into(), base: false }];
        let v = visit_snapshot_from("2026-12-01", "异常", "建议", "auto", &issues);
        assert_ne!(v, visit_snapshot_from("2026-12-01", "异常", "改过", "auto", &issues));
    }

    #[test]
    fn pairing_prompt_is_throttled_per_device() {
        let now = Instant::now();
        let device = [1u8; 16];
        let other = [2u8; 16];
        let gap = Duration::from_secs(60);
        assert!(pair_prompt_due(None, device, now, gap));
        assert!(!pair_prompt_due(Some((device, now - Duration::from_secs(5))), device, now, gap));
        assert!(pair_prompt_due(Some((device, now - Duration::from_secs(61))), device, now, gap));
        assert!(pair_prompt_due(Some((other, now)), device, now, gap));
        assert_eq!(accept_backoff(0), Duration::from_millis(200));
        assert_eq!(accept_backoff(1), Duration::from_millis(400));
        assert_eq!(accept_backoff(20), Duration::from_secs(5));
    }

    #[test]
    fn sync_done_message_only_mentions_code_on_first_pair() {
        let first = sync_done_message(3, 2, "，接收照片 1 张", true, "ABC123");
        assert!(first.contains("对端校验码 ABC123"), "{first}");
        let paired = sync_done_message(3, 2, "", false, "ABC123");
        assert!(!paired.contains("校验码"), "{paired}");
        assert!(paired.contains("拉取 3 条、推送 2 条"), "{paired}");
    }

    #[test]
    fn batch_failure_list_shows_each_item_and_reason() {
        let text = batch_failure_list(&[
            ("水带丢失".into(), "已存在相同台账记录，请勿重复新增".into()),
            ("灭火器过期".into(), "问题描述不能为空".into()),
        ]);
        assert!(text.contains("1. 水带丢失 —— 已存在相同台账记录"), "{text}");
        assert!(text.contains("2. 灭火器过期 —— 问题描述不能为空"), "{text}");
    }

    #[test]
    fn parse_hex16_rejects_multibyte_without_panicking() {
        assert!(parse_hex16("00112233445566778899aabbccddeeff").is_some());
        // 30 个 ASCII + 1 个双字节字符 = 32 字节，旧实现按字节切片会 panic。
        let mixed = format!("{}é", "a".repeat(30));
        assert_eq!(mixed.len(), 32);
        assert_eq!(parse_hex16(&mixed), None);
        assert_eq!(parse_hex16("00112233445566778899aabbccddeef"), None);
    }

    #[test]
    fn system_ok_after_save_follows_findings() {
        // 补录异常后当场必须显示异常，不能等重启重算。
        assert!(!system_ok_after_save(Some(true), 1));
        assert!(!system_ok_after_save(Some(false), 2));
        // 没有异常项才沿用原状态；新系统无异常按正常显示。
        assert!(system_ok_after_save(None, 0));
        assert!(system_ok_after_save(Some(true), 0));
        assert!(!system_ok_after_save(Some(false), 0));
    }

    #[test]
    fn progress_cancel_hit_requires_pointer_on_button() {
        let client = RECT { left: 0, top: 0, right: 400, bottom: 220 };
        let btn = progress_cancel_rect(client, 1.0);
        let cx = (btn.left + btn.right) / 2;
        let cy = (btn.top + btn.bottom) / 2;
        assert!(progress_cancel_hit(cx, cy, client, 1.0));
        assert!(!progress_cancel_hit(btn.left - 10, cy, client, 1.0));
        // 在进度条上按下（不在按钮内）时，即便松开落在按钮内也不该取消。
        assert!(!progress_cancel_hit(20, 20, client, 1.0));
    }

    #[test]
    fn backup_saveas_gate_blocks_busy_and_sync() {
        if let Ok(mut running) = SYNC_RUNNING.lock() {
            *running = false;
        }
        assert_eq!(backup_saveas_gate(false), Ok(()));
        assert_eq!(
            backup_saveas_gate(true),
            Err("后台任务进行中，等它完成后再备份")
        );
        if let Ok(mut running) = SYNC_RUNNING.lock() {
            *running = true;
        }
        assert_eq!(
            backup_saveas_gate(false),
            Err("正在同步，等同步完成后再备份")
        );
        if let Ok(mut running) = SYNC_RUNNING.lock() {
            *running = false;
        }
    }

    #[test]
    fn inspection_edit_head_shows_abnormal_without_description() {
        assert_eq!(inspection_system_head("消火栓", true, 0), "消火栓  ·  正常");
        // 状态异常但没登记描述：不能显示成正常，要提示待补充描述。
        assert_eq!(
            inspection_system_head("消火栓", false, 0),
            "消火栓  ·  异常（待补充描述）"
        );
        assert_eq!(inspection_system_head("消火栓", false, 2), "消火栓  ·  异常 2 项");
        assert_eq!(inspection_system_head("消火栓", true, 2), "消火栓  ·  异常 2 项");
    }

    #[test]
    fn system_rename_keeps_findings_and_removed_system_is_reported() {
        let finding = |id: &str, system: &str| EditFinding {
            id: id.to_string(),
            system: system.to_string(),
            desc: format!("问题{id}"),
            base: true,
            deleted: false,
            original_system: system.to_string(),
            original_desc: format!("问题{id}"),
        };
        let old = vec![
            EditSystem { name: "消火栓".into(), findings: vec![finding("f1", "消火栓")] },
            EditSystem { name: "灭火器".into(), findings: vec![finding("f2", "灭火器")] },
            EditSystem { name: "其他".into(), findings: Vec::new() },
        ];
        let renamed = merge_system_names(&old, &["消火栓系统".into(), "灭火器".into()]);
        assert_eq!(renamed.renames.len(), 1);
        assert_eq!(renamed.renames[0].0, "消火栓");
        assert_eq!(renamed.renames[0].1, "消火栓系统");
        assert!(renamed.removed.is_empty());
        let sys = renamed.systems.iter().find(|s| s.name == "消火栓系统").unwrap();
        assert_eq!(sys.findings.len(), 1, "改名不能把异常项全标成删除");
        assert_eq!(sys.findings[0].system, "消火栓系统");
        let removed = merge_system_names(&old, &["灭火器".into()]);
        assert_eq!(removed.removed, vec![("消火栓".to_string(), 1)]);
        let other = removed.systems.last().unwrap();
        assert_eq!(other.name, "其他");
        assert!(other.findings.iter().any(|f| f.deleted && f.desc == "问题f1"));
    }

    #[test]
    fn clamp_window_position_keeps_secondary_monitor_coordinates() {
        let secondary = RECT { left: 1920, top: 0, right: 3520, bottom: 1080 };
        assert_eq!(
            clamp_window_position(2100, 120, 1320, 860, secondary),
            (2100, 120),
            "副屏坐标不该被主屏工作区夹回去"
        );
        assert_eq!(
            clamp_window_position(100, 100, 1320, 860, secondary),
            (1920, 100),
            "超出左边界时夹到副屏左边"
        );
        let tiny = RECT { left: 100, top: 100, right: 500, bottom: 400 };
        assert_eq!(clamp_window_position(0, 0, 1320, 860, tiny), (100, 100));
    }

    #[test]
    fn ui_scale_matches_logical_to_physical_direction() {
        assert!((ui_scale(96.0, 100) - 1.0).abs() < 1e-6);
        assert!((ui_scale(144.0, 100) - 1.5).abs() < 1e-6);
        assert!((ui_scale(96.0, 150) - 1.5).abs() < 1e-6);
        assert_eq!(ui_scale(0.0, 100), 1.0);
    }

    #[test]
    fn photo_pack_folder_disambiguates_same_name() {
        assert_eq!(photo_pack_folder("食堂", "b1", "楼栋", false), "食堂");
        let a = photo_pack_folder("食堂", "1234abcd-0000", "楼栋", true);
        let b = photo_pack_folder("食堂", "5678ef01-0000", "单位", true);
        assert_ne!(a, b);
        assert!(a.starts_with("食堂（楼栋-") && a.ends_with("）"), "{a}");
        assert!(b.starts_with("食堂（单位-") && b.ends_with("）"), "{b}");
    }

    #[test]
    fn photo_pack_keeps_same_named_owners_and_skips_non_images() {
        let (photos, out) = photo_pack_fixture("collide");
        let month_dir = photos.join("proj").join("2026-12");
        let _ = fs::remove_dir_all(&month_dir);
        for (owner, files) in [
            ("b1", vec![("IMG_0001.jpg", &b"fire"[..]), ("junk.tmp", &b"x"[..]), ("note.txt", &b"x"[..])]),
            ("t1", vec![("IMG_0001.jpg", &b"tenant"[..]), ("scratch.tmp", &b"x"[..])]),
        ] {
            let dir = month_dir.join(owner);
            fs::create_dir_all(&dir).unwrap();
            for (name, bytes) in files {
                fs::write(dir.join(name), bytes).unwrap();
            }
        }
        let path = export_photo_pack_to_output(
            &photos,
            "proj",
            "测试项目",
            "2026-12",
            "all",
            &[("b1".into(), "食堂".into())],
            &[("t1".into(), "食堂".into())],
            &out,
            &|_done, _total| {},
            &|| false,
        )
        .unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        assert_eq!(zip.len(), 2, "同名主体的两张照片不能静默丢一张");
        let mut names: Vec<String> = (0..zip.len())
            .map(|i| zip.by_index(i).unwrap().name().to_string())
            .collect();
        names.sort();
        assert!(names.iter().any(|n| n.contains("食堂（楼栋-")), "{names:?}");
        assert!(names.iter().any(|n| n.contains("食堂（单位-")), "{names:?}");
        assert!(names.iter().all(|n| n.ends_with(".jpg")), "杂文件不能被打包：{names:?}");
        let _ = fs::remove_dir_all(out.parent().unwrap());
    }

    fn photo_pack_fixture(tag: &str) -> (PathBuf, PathBuf) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("photo-pack-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let photos = root.join("photos");
        let month_dir = photos.join("proj").join("2026-12");
        for (owner, files) in [("b1", vec!["a.jpg", "b.jpg"]), ("b2", vec!["c.jpg", "d.jpg"])] {
            let dir = month_dir.join(owner);
            fs::create_dir_all(&dir).unwrap();
            for name in files {
                fs::write(dir.join(name), b"fake-jpeg-bytes").unwrap();
            }
        }
        let out = root.join("out");
        (photos, out)
    }

    #[test]
    fn photo_pack_reports_progress_and_packs_all_files() {
        let (photos, out) = photo_pack_fixture("ok");
        let totals = std::sync::Mutex::new(Vec::<(usize, usize)>::new());
        let path = export_photo_pack_to_output(
            &photos,
            "proj",
            "测试项目",
            "2026-12",
            "all",
            &[("b1".into(), "一号楼".into()), ("b2".into(), "二号楼".into())],
            &[],
            &out,
            &|done, total| totals.lock().unwrap().push((done, total)),
            &|| false,
        )
        .unwrap();
        assert!(path.is_file());
        let seen = totals.lock().unwrap().clone();
        assert_eq!(seen.first(), Some(&(0, 4)), "应先报总数：{seen:?}");
        assert_eq!(seen.last(), Some(&(4, 4)), "最后应报完成：{seen:?}");
        assert!(seen.windows(2).all(|w| w[0].0 <= w[1].0), "进度不能倒退：{seen:?}");
        // 包里应有 4 个文件。
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        assert_eq!(zip.len(), 4);
        let _ = fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn photo_pack_cancel_stops_early_and_leaves_no_zip() {
        let (photos, out) = photo_pack_fixture("cancel");
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let err = export_photo_pack_to_output(
            &photos,
            "proj",
            "测试项目",
            "2026-12",
            "all",
            &[("b1".into(), "一号楼".into()), ("b2".into(), "二号楼".into())],
            &[],
            &out,
            &|_done, _total| {},
            &|| calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1,
        )
        .unwrap_err();
        assert_eq!(err, "已取消");
        let leftovers: Vec<_> = fs::read_dir(&out)
            .map(|it| it.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        assert!(leftovers.is_empty(), "取消后不应留下半成品：{leftovers:?}");
        let _ = fs::remove_dir_all(out.parent().unwrap());
    }

    /// 人工验收用：用真实 dist 数据 + 真实照片，走真实导出路径生成两份 Word 报告。
    ///
    /// 手动运行：
    /// `cargo test --offline -p itm-ui manual_report_acceptance -- --ignored --nocapture`
    ///
    /// 输出到 `dist/outputs/`，文件名带 `验收_` 前缀，便于和正常导出区分。
    #[test]
    #[ignore]
    fn manual_report_acceptance() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("dist");
        let data_dir = root.join("data").join("import");
        let data = Dataset::load(data_dir.clone());
        let photos_root = root.join("data").join("photos");
        assert!(data.error.is_none(), "dist 数据加载失败：{:?}", data.error);
        let out_dir = root.join("outputs");
        fs::create_dir_all(&out_dir).unwrap();

        // 两类报告各自取「有数据的最近月份」，避免巡检与承租走访月份不一致时出现空报告。
        let insp_month = data
            .inspections
            .iter()
            .map(|r| r.month.clone())
            .filter(|m| !m.is_empty())
            .max()
            .expect("dist 没有巡检记录");
        let visit_month = data
            .visits
            .iter()
            .map(|v| v.month.clone())
            .filter(|m| !m.is_empty())
            .max()
            .expect("dist 没有承租走访记录");
        println!("巡检月份：{insp_month}，承租走访月份：{visit_month}");

        let ignored: Vec<(String, String, String)> = data
            .ignored
            .iter()
            .flat_map(|(key, months)| {
                months.iter().map(move |m| (key.clone(), m.clone(), String::new()))
            })
            .collect();
        let context = ExportContext {
            photos_root: photos_root.clone(),
            data_dir: data_dir.clone(),
            maint_unit: data.maint_unit.clone(),
            maint_people: data.maint_people.clone(),
            tech_lead: data.tech_lead.clone(),
            problem_library: data.problem_library.clone(),
            ignored,
            configured_tenants: data.tenant_names.clone(),
        };

        // 1) 巡检记录 Word：走真实导出函数（含忽略名单过滤、自然序排序、模板 meta）。
        let fire_snap = ExportSnapshot {
            project_name: data.project_name.clone(),
            month: insp_month.clone(),
            ledger: Vec::new(),
            inspections: data.inspections.clone(),
            visits: Vec::new(),
            context: context.clone(),
        };
        let fire_tmp = export_inspection_word_snapshot_with(
            &fire_snap,
            itm_docs::legacy_report::ReportSections::All,
        )
        .unwrap();
        let fire = out_dir.join(format!("验收_巡检记录_{insp_month}.docx"));
        fs::copy(&fire_tmp, &fire).unwrap();
        let fire_size = fs::metadata(&fire).unwrap().len();

        // 2) 承租单位走访报告 Word：走真实导出函数（承租顺序排序、建议重算、模板 options）。
        let mut visits = data.visits.clone();
        sort_visits_in_tenant_order(&mut visits, &data.tenant_names);
        let tenant_snap = ExportSnapshot {
            project_name: data.project_name.clone(),
            month: visit_month.clone(),
            ledger: Vec::new(),
            inspections: Vec::new(),
            visits,
            context: context.clone(),
        };
        let tenant_tmp = export_tenant_report_snapshot(&tenant_snap).unwrap();
        let tenant_path = out_dir.join(format!("验收_承租单位走访报告_{visit_month}.docx"));
        fs::copy(&tenant_tmp, &tenant_path).unwrap();
        let tenant_size = fs::metadata(&tenant_path).unwrap().len();

        let mut count_media = |path: &Path| -> usize {
            use std::io::Read as _;
            let file = fs::File::open(path).unwrap();
            let mut zip = zip::ZipArchive::new(file).unwrap();
            let mut n = 0usize;
            for i in 0..zip.len() {
                let name = zip.by_index(i).unwrap().name().to_string();
                if name.starts_with("word/media/") {
                    n += 1;
                }
            }
            let mut xml = String::new();
            zip.by_name("word/document.xml").unwrap().read_to_string(&mut xml).unwrap();
            let _ = xml;
            n
        };
        let fire_imgs = count_media(&fire);
        let tenant_imgs = count_media(&tenant_path);

        // 验收要点：承租封面标签必须是正确的四项，且按名册顺序排列（平价超市在移动营业厅前）。
        let mut check_xml = String::new();
        {
            use std::io::Read as _;
            let mut zip = zip::ZipArchive::new(fs::File::open(&tenant_path).unwrap()).unwrap();
            zip.by_name("word/document.xml").unwrap().read_to_string(&mut check_xml).unwrap();
        }
        assert!(check_xml.contains("检查单位："), "承租封面应含「检查单位」");
        assert!(!check_xml.contains("维保单位："), "承租封面不应出现「维保单位」");
        let pos_ping = check_xml.find("平价超市").unwrap_or(usize::MAX);
        let pos_yidong = check_xml.find("移动营业厅").unwrap_or(usize::MAX);
        assert!(pos_ping < pos_yidong, "承租报告应按名册自然序排（平价超市在移动营业厅前）");

        println!("巡检报告：{}（{} 字节，{} 张图）", fire.display(), fire_size, fire_imgs);
        println!("承租报告：{}（{} 字节，{} 张图）", tenant_path.display(), tenant_size, tenant_imgs);
        assert!(fire_size > 100_000, "巡检报告太小，可能没有嵌入照片");
        assert!(tenant_size > 10_000, "承租报告太小");
        assert!(fire_imgs > 0, "巡检报告没有嵌入照片");
        assert!(tenant_imgs > 0, "承租报告没有嵌入照片");
    }

    #[test]
    fn default_update_url_is_valid_and_points_to_latest_release() {
        assert!(
            itm_sync::update::validate_update_url(DEFAULT_UPDATE_URL).is_ok(),
            "内置更新源必须通过地址校验"
        );
        assert!(DEFAULT_UPDATE_URL.contains("/releases/latest/download/"));
        assert!(!DEFAULT_UPDATE_URL.contains("1.0.0"), "不能用写死的版本号");
    }
}
