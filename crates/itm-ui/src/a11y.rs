//! 屏幕阅读器支持：把自绘主界面的可交互项发布为 MSAA `IAccessible` 树。
//!
//! 主线程在绘制/交互后更新一次快照；读屏软件（NVDA/讲述人）通过
//! `WM_GETOBJECT` 拿到提供者，读取名称、角色、状态、屏幕位置并可执行默认动作。

use std::sync::Mutex;

use windows::core::{implement, BSTR, Error, Result as WResult, VARIANT};
use windows::Win32::Foundation::{
    HWND, POINT, RECT, E_INVALIDARG, E_NOTIMPL,
};
use windows::Win32::System::Com::{
    IDispatch, IDispatch_Impl, DISPATCH_FLAGS, DISPPARAMS, EXCEPINFO,
};
use windows::Win32::UI::Accessibility::{IAccessible, IAccessible_Impl};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, OBJID_CLIENT, WM_APP};

use windows::Win32::UI::Accessibility::NotifyWinEvent;

pub const WM_A11Y_ACTIVATE: u32 = WM_APP + 19;
pub const WM_A11Y_FOCUS: u32 = WM_APP + 20;
pub const EVENT_OBJECT_FOCUS: u32 = 0x0000_8005;
pub const EVENT_OBJECT_NAMECHANGE: u32 = 0x0000_800C;
pub const EVENT_SYSTEM_ALERT: u32 = 0x0002;

pub const ROLE_WINDOW: i32 = 10; // ROLE_SYSTEM_CLIENT
pub const ROLE_BUTTON: i32 = 43; // ROLE_SYSTEM_PUSHBUTTON
pub const ROLE_TEXT: i32 = 42; // ROLE_SYSTEM_TEXT
pub const ROLE_LINK: i32 = 30; // ROLE_SYSTEM_LINK
pub const ROLE_LISTITEM: i32 = 34; // ROLE_SYSTEM_LISTITEM
pub const ROLE_PANE: i32 = 16;

pub const STATE_FOCUSED: u32 = 0x4;
pub const STATE_FOCUSABLE: u32 = 0x10_0000;
pub const STATE_SELECTABLE: u32 = 0x20_0000;
pub const STATE_UNAVAILABLE: u32 = 0x1;
pub const STATE_SELECTED: u32 = 0x2;
pub const STATE_READONLY: u32 = 0x40;

#[derive(Clone, Debug, Default)]
pub struct A11yItem {
    pub name: String,
    pub desc: String,
    pub role: i32,
    pub state: u32,
    pub default_action: String,
    /// 逻辑客户区坐标（用于默认动作换算点击位置）。
    pub rect_logical: (f32, f32, f32, f32),
    /// 物理屏幕坐标（MSAA accLocation 使用）。
    pub rect_screen: (i32, i32, i32, i32),
}

#[derive(Clone, Debug, Default)]
pub struct A11ySnapshot {
    pub hwnd: isize,
    pub window_name: String,
    pub window_desc: String,
    pub window_rect: (i32, i32, i32, i32),
    pub items: Vec<A11yItem>,
    pub focus_child: Option<usize>,
}

static SNAPSHOT: Mutex<Option<A11ySnapshot>> = Mutex::new(None);

pub fn update_snapshot(snapshot: A11ySnapshot) {
    if let Ok(mut slot) = SNAPSHOT.lock() {
        *slot = Some(snapshot);
    }
}

pub fn current_snapshot() -> A11ySnapshot {
    SNAPSHOT
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .unwrap_or_default()
}

pub fn notify_focus(child: Option<usize>) {
    let snap = current_snapshot();
    if snap.hwnd == 0 {
        return;
    }
    let hwnd = HWND(snap.hwnd);
    let child_id = child.map(|i| (i + 1) as i32).unwrap_or(0);
    unsafe { NotifyWinEvent(EVENT_OBJECT_FOCUS, hwnd, OBJID_CLIENT.0, child_id) };
}

pub fn notify_name_change() {
    let snap = current_snapshot();
    if snap.hwnd == 0 {
        return;
    }
    let hwnd = HWND(snap.hwnd);
    unsafe { NotifyWinEvent(EVENT_OBJECT_NAMECHANGE, hwnd, OBJID_CLIENT.0, 0) };
}

pub fn notify_alert() {
    let snap = current_snapshot();
    if snap.hwnd == 0 {
        return;
    }
    let hwnd = HWND(snap.hwnd);
    unsafe { NotifyWinEvent(EVENT_SYSTEM_ALERT, hwnd, OBJID_CLIENT.0, 0) };
}

fn e_notimpl<T>() -> WResult<T> {
    Err(Error::from(E_NOTIMPL))
}

fn e_invalid<T>() -> WResult<T> {
    Err(Error::from(E_INVALIDARG))
}

/// 把 VARIANT 子项（0=自身，1..=n=子项）解析成下标。
fn child_index(var: &VARIANT) -> Option<usize> {
    if var.is_empty() {
        return Some(0);
    }
    let value: i32 = var.try_into().ok()?;
    if value == 0 {
        Some(0)
    } else if value > 0 {
        Some(value as usize)
    } else {
        None
    }
}

fn item_for<'a>(snap: &'a A11ySnapshot, var: &VARIANT) -> Option<&'a A11yItem> {
    let idx = child_index(var)?;
    if idx == 0 {
        None
    } else {
        snap.items.get(idx - 1)
    }
}

#[implement(IAccessible)]
struct A11yProvider {
    hwnd: isize,
}

impl IDispatch_Impl for A11yProvider {
    fn GetTypeInfoCount(&self) -> WResult<u32> {
        Ok(0)
    }
    fn GetTypeInfo(&self, _itinfo: u32, _lcid: u32) -> WResult<windows::Win32::System::Com::ITypeInfo> {
        e_notimpl()
    }
    fn GetIDsOfNames(
        &self,
        _riid: *const windows::core::GUID,
        _rgsznames: *const windows::core::PCWSTR,
        _cnames: u32,
        _lcid: u32,
        _rgdispid: *mut i32,
    ) -> WResult<()> {
        e_notimpl()
    }
    fn Invoke(
        &self,
        _dispidmember: i32,
        _riid: *const windows::core::GUID,
        _lcid: u32,
        _wflags: DISPATCH_FLAGS,
        _pdispparams: *const DISPPARAMS,
        _pvarresult: *mut VARIANT,
        _pexcepinfo: *mut EXCEPINFO,
        _puargerr: *mut u32,
    ) -> WResult<()> {
        e_notimpl()
    }
}

impl IAccessible_Impl for A11yProvider {
    fn accParent(&self) -> WResult<IDispatch> {
        e_notimpl()
    }

    fn accChildCount(&self) -> WResult<i32> {
        Ok(current_snapshot().items.len() as i32)
    }

    fn get_accChild(&self, _varchild: &VARIANT) -> WResult<IDispatch> {
        e_notimpl()
    }

    fn get_accName(&self, varchild: &VARIANT) -> WResult<BSTR> {
        let snap = current_snapshot();
        let idx = match child_index(varchild) {
            Some(0) => return Ok(BSTR::from(snap.window_name.as_str())),
            Some(idx) if idx <= snap.items.len() => idx,
            _ => return e_invalid(),
        };
        Ok(BSTR::from(snap.items[idx - 1].name.as_str()))
    }

    fn get_accValue(&self, _varchild: &VARIANT) -> WResult<BSTR> {
        Ok(BSTR::new())
    }

    fn get_accDescription(&self, varchild: &VARIANT) -> WResult<BSTR> {
        let snap = current_snapshot();
        if let Some(item) = item_for(&snap, varchild) {
            return Ok(BSTR::from(item.desc.as_str()));
        }
        if child_index(varchild) == Some(0) {
            return Ok(BSTR::from(snap.window_desc.as_str()));
        }
        Ok(BSTR::new())
    }

    fn get_accRole(&self, varchild: &VARIANT) -> WResult<VARIANT> {
        let snap = current_snapshot();
        if let Some(item) = item_for(&snap, varchild) {
            return Ok(VARIANT::from(item.role));
        }
        if child_index(varchild) == Some(0) {
            return Ok(VARIANT::from(ROLE_WINDOW));
        }
        Ok(VARIANT::from(0))
    }

    fn get_accState(&self, varchild: &VARIANT) -> WResult<VARIANT> {
        let snap = current_snapshot();
        if let Some(item) = item_for(&snap, varchild) {
            return Ok(VARIANT::from(item.state as i32));
        }
        if child_index(varchild) == Some(0) {
            return Ok(VARIANT::from((STATE_FOCUSABLE) as i32));
        }
        Ok(VARIANT::from(0))
    }

    fn get_accHelp(&self, _varchild: &VARIANT) -> WResult<BSTR> {
        Ok(BSTR::new())
    }

    fn get_accHelpTopic(
        &self,
        _pszhelpfile: *mut BSTR,
        _varchild: &VARIANT,
    ) -> WResult<i32> {
        e_notimpl()
    }

    fn get_accKeyboardShortcut(&self, varchild: &VARIANT) -> WResult<BSTR> {
        let snap = current_snapshot();
        if let Some(item) = item_for(&snap, varchild) {
            if let Some(keys) = keyboard_shortcut_of(&item.desc) {
                return Ok(BSTR::from(keys));
            }
        }
        Ok(BSTR::new())
    }

    fn accFocus(&self) -> WResult<VARIANT> {
        let snap = current_snapshot();
        let id = snap.focus_child.map(|i| (i + 1) as i32).unwrap_or(0);
        Ok(VARIANT::from(id))
    }

    fn accSelection(&self) -> WResult<VARIANT> {
        self.accFocus()
    }

    fn get_accDefaultAction(&self, varchild: &VARIANT) -> WResult<BSTR> {
        let snap = current_snapshot();
        if let Some(item) = item_for(&snap, varchild) {
            return Ok(BSTR::from(item.default_action.as_str()));
        }
        Ok(BSTR::new())
    }

    fn accSelect(&self, flagsselect: i32, varchild: &VARIANT) -> WResult<()> {
        let snap = current_snapshot();
        let idx = match child_index(varchild) {
            Some(idx) if idx > 0 && idx <= snap.items.len() => idx,
            _ => return Ok(()),
        };
        if flagsselect & 0x3 != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(self.hwnd),
                    WM_A11Y_FOCUS,
                    windows::Win32::Foundation::WPARAM(idx),
                    windows::Win32::Foundation::LPARAM(0),
                );
            }
        }
        Ok(())
    }

    fn accLocation(
        &self,
        pxleft: *mut i32,
        pytop: *mut i32,
        pcxwidth: *mut i32,
        pcyheight: *mut i32,
        varchild: &VARIANT,
    ) -> WResult<()> {
        let snap = current_snapshot();
        let rect = if let Some(item) = item_for(&snap, varchild) {
            item.rect_screen
        } else if child_index(varchild) == Some(0) {
            snap.window_rect
        } else {
            return e_invalid();
        };
        unsafe {
            if !pxleft.is_null() {
                *pxleft = rect.0;
            }
            if !pytop.is_null() {
                *pytop = rect.1;
            }
            if !pcxwidth.is_null() {
                *pcxwidth = rect.2;
            }
            if !pcyheight.is_null() {
                *pcyheight = rect.3;
            }
        }
        Ok(())
    }

    fn accNavigate(&self, _navdir: i32, _varstart: &VARIANT) -> WResult<VARIANT> {
        Ok(VARIANT::new())
    }

    fn accHitTest(&self, xleft: i32, ytop: i32) -> WResult<VARIANT> {
        let snap = current_snapshot();
        for (index, item) in snap.items.iter().enumerate() {
            let (x, y, w, h) = item.rect_screen;
            if xleft >= x && xleft < x + w && ytop >= y && ytop < y + h {
                return Ok(VARIANT::from((index + 1) as i32));
            }
        }
        Ok(VARIANT::from(0))
    }

    fn accDoDefaultAction(&self, varchild: &VARIANT) -> WResult<()> {
        let snap = current_snapshot();
        let idx = match child_index(varchild) {
            Some(idx) if idx > 0 && idx <= snap.items.len() => idx,
            _ => return Ok(()),
        };
        unsafe {
            let _ = PostMessageW(
                HWND(self.hwnd),
                WM_A11Y_ACTIVATE,
                windows::Win32::Foundation::WPARAM(idx),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
        Ok(())
    }

    fn put_accName(&self, _varchild: &VARIANT, _szname: &BSTR) -> WResult<()> {
        e_notimpl()
    }

    fn put_accValue(&self, _varchild: &VARIANT, _szvalue: &BSTR) -> WResult<()> {
        e_notimpl()
    }
}

/// 创建 IAccessible 提供者（用于 WM_GETOBJECT 响应）。
pub fn create_provider(hwnd: HWND) -> IAccessible {
    A11yProvider { hwnd: hwnd.0 }.into()
}

/// 把逻辑客户区矩形换算为物理屏幕矩形。
pub fn logical_to_screen(hwnd: HWND, logical: (f32, f32, f32, f32), scale: f32) -> (i32, i32, i32, i32) {
    unsafe {
        let mut origin = POINT { x: 0, y: 0 };
        if !windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut origin).as_bool() {
            origin = POINT { x: 0, y: 0 };
        }
        let x = origin.x + (logical.0 * scale).round() as i32;
        let y = origin.y + (logical.1 * scale).round() as i32;
        let w = (logical.2 * scale).round().max(1.0) as i32;
        let h = (logical.3 * scale).round().max(1.0) as i32;
        (x, y, w, h)
    }
}

pub fn window_screen_rect(hwnd: HWND) -> (i32, i32, i32, i32) {
    let mut rc = RECT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rc);
    }
    (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top)
}

/// 从无障碍描述里提取快捷键文本：兼容全角/半角冒号与「快捷键 Ctrl+1」「快捷键：Ctrl+1」两种写法。
pub fn keyboard_shortcut_of(desc: &str) -> Option<String> {
    let pos = desc.find("快捷键")?;
    let rest = desc[pos + "快捷键".len()..].trim_start();
    let rest = rest
        .strip_prefix('：')
        .or_else(|| rest.strip_prefix(':'))
        .or_else(|| rest.strip_prefix('，'))
        .or_else(|| rest.strip_prefix(','))
        .unwrap_or(rest)
        .trim_start();
    let keys = rest.split(['；', ';']).next().unwrap_or(rest).trim();
    if keys.is_empty() {
        return None;
    }
    // 只接受像快捷键的文本（Ctrl/Alt/Shift/F1…），避免把「快捷键说明」里的普通词当快捷键。
    let normalized = keys.replace([' ', '＋'], "");
    let looks_like_keys = normalized.contains("Ctrl")
        || normalized.contains("Alt")
        || normalized.contains("Shift")
        || normalized.starts_with('F') && normalized[1..].chars().all(|c| c.is_ascii_digit());
    if looks_like_keys {
        Some(keys.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::keyboard_shortcut_of;

    #[test]
    fn keyboard_shortcut_parses_common_description_forms() {
        assert_eq!(
            keyboard_shortcut_of("页面导航，快捷键 Ctrl+1").as_deref(),
            Some("Ctrl+1")
        );
        assert_eq!(
            keyboard_shortcut_of("页面导航，快捷键：Ctrl+7").as_deref(),
            Some("Ctrl+7")
        );
        assert_eq!(
            keyboard_shortcut_of("刷新数据，快捷键: F5；也可点按钮").as_deref(),
            Some("F5")
        );
        assert_eq!(keyboard_shortcut_of("没有快捷键说明"), None);
        assert_eq!(keyboard_shortcut_of("快捷键"), None);
    }
}
