//! Local-only single-point UIA probes for full-screen Drive verification.
//!
//! Strictly local and bounded:
//! - Calls only `ElementFromPointBuildCache` (clicks) or
//!   `GetFocusedElementBuildCache` (type precheck/readback) with
//!   `TreeScope_Element` on one dedicated MTA COM worker thread.
//! - Never enumerates the desktop tree, never sends accessibility actions, and
//!   never reads `ValuePattern`/`TextPattern` from password controls.

use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationTextPattern, IUIAutomationValuePattern,
    TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, TextUnit_Character, TreeScope_Element,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId,
    UIA_ClassNamePropertyId, UIA_ComboBoxControlTypeId, UIA_ControlTypePropertyId, UIA_CustomControlTypeId,
    UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_ExpandCollapseExpandCollapseStatePropertyId,
    UIA_HasKeyboardFocusPropertyId, UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId, UIA_IsEnabledPropertyId,
    UIA_IsPasswordPropertyId, UIA_MenuItemControlTypeId, UIA_NativeWindowHandlePropertyId, UIA_PaneControlTypeId,
    UIA_ProcessIdPropertyId, UIA_RadioButtonControlTypeId, UIA_ScrollBarControlTypeId,
    UIA_SelectionItemIsSelectedPropertyId, UIA_SliderControlTypeId, UIA_StatusBarControlTypeId, UIA_TextPatternId,
    UIA_TitleBarControlTypeId, UIA_ToggleToggleStatePropertyId, UIA_ToolBarControlTypeId,
    UIA_ValueIsReadOnlyPropertyId, UIA_ValuePatternId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetWindowLongPtrW, SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW,
};

use crate::drive_verify::{
    CARET_WINDOW_RADIUS, CaretWindow, ClickSnapshot, FocusKind, FocusedTextProbe, MAX_DOC_FULL_CHARS,
    MAX_READBACK_BYTES, TextFieldSnapshot, looks_like_address_bar,
};

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum State {
    Disabled,
    Enabled,
    Focused,
}

enum Req {
    Point {
        point: POINT,
        pid: u32,
        fg_hwnd: isize,
        deadline: Instant,
        reply: SyncSender<Option<ClickSnapshot>>,
    },
    FocusedText {
        pid: u32,
        deadline: Instant,
        reply: SyncSender<FocusedTextProbe>,
    },
}

#[derive(Default)]
pub(super) struct Probe(Option<SyncSender<Req>>);

impl Probe {
    fn ensure_worker(&mut self) -> Option<&SyncSender<Req>> {
        if self.0.is_none() {
            let (tx, rx) = mpsc::sync_channel::<Req>(1);
            std::thread::Builder::new()
                .name("point-uia".into())
                .spawn(move || {
                    let Ok(_com) = super::initialize_com() else { return };
                    let Ok((uia, point_cache, focus_cache)) = open() else {
                        return;
                    };
                    for req in rx {
                        match req {
                            Req::Point {
                                point,
                                pid,
                                fg_hwnd,
                                deadline,
                                reply,
                            } => {
                                if Instant::now() < deadline {
                                    let _ = reply.send(read_point(&uia, &point_cache, point, pid, fg_hwnd));
                                }
                            }
                            Req::FocusedText { pid, deadline, reply } => {
                                if Instant::now() < deadline {
                                    let _ = reply.send(read_focused_text(&uia, &focus_cache, pid, deadline));
                                }
                            }
                        }
                    }
                })
                .ok()?;
            self.0 = Some(tx);
        }
        self.0.as_ref()
    }

    // Preserved legacy helper used by existing tests.
    #[cfg(test)]
    pub(super) fn at(&mut self, point: POINT, pid: u32) -> Option<State> {
        let snap = self.click_snapshot(point, pid, 0)?;
        if snap.disabled {
            Some(State::Disabled)
        } else if !snap.hit_uia {
            None
        } else if snap.focused {
            Some(State::Focused)
        } else {
            Some(State::Enabled)
        }
    }

    /// Bounded (<= 90 ms) single-point UIA snapshot under `(point, pid)`.
    pub(super) fn click_snapshot(&mut self, point: POINT, pid: u32, fg_hwnd: isize) -> Option<ClickSnapshot> {
        let tx = self.ensure_worker()?;
        let (reply, result) = mpsc::sync_channel(1);
        let wait = Duration::from_millis(90);
        tx.try_send(Req::Point {
            point,
            pid,
            fg_hwnd,
            deadline: Instant::now() + wait,
            reply,
        })
        .ok()?;
        result.recv_timeout(wait).ok().flatten()
    }

    /// Bounded (<= 60 ms) single-element UIA query on the current keyboard
    /// focus for foreground Drive `type` precheck and post-type readback.
    pub(super) fn focused_text_snapshot(&mut self, pid: u32) -> FocusedTextProbe {
        let Some(tx) = self.ensure_worker() else {
            return FocusedTextProbe::Unknown;
        };
        let (reply, result) = mpsc::sync_channel(1);
        let wait = Duration::from_millis(60);
        if tx
            .try_send(Req::FocusedText {
                pid,
                deadline: Instant::now() + wait,
                reply,
            })
            .is_err()
        {
            return FocusedTextProbe::Unknown;
        }
        result.recv_timeout(wait).unwrap_or(FocusedTextProbe::Unknown)
    }
}

fn open() -> windows::core::Result<(IUIAutomation, IUIAutomationCacheRequest, IUIAutomationCacheRequest)> {
    // SAFETY: worker owns an MTA COM apartment.
    unsafe {
        let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;

        let point_cache = uia.CreateCacheRequest()?;
        point_cache.SetTreeScope(TreeScope_Element)?;
        for property in [
            UIA_ProcessIdPropertyId,
            UIA_ControlTypePropertyId,
            UIA_IsPasswordPropertyId,
            UIA_IsEnabledPropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_HasKeyboardFocusPropertyId,
            UIA_ToggleToggleStatePropertyId,
            UIA_SelectionItemIsSelectedPropertyId,
            UIA_ExpandCollapseExpandCollapseStatePropertyId,
        ] {
            point_cache.AddProperty(property)?;
        }

        let focus_cache = uia.CreateCacheRequest()?;
        focus_cache.SetTreeScope(TreeScope_Element)?;
        for property in [
            UIA_ProcessIdPropertyId,
            UIA_ControlTypePropertyId,
            UIA_IsPasswordPropertyId,
            UIA_IsEnabledPropertyId,
            UIA_AutomationIdPropertyId,
            UIA_ClassNamePropertyId,
            UIA_ValueIsReadOnlyPropertyId,
            UIA_NativeWindowHandlePropertyId,
        ] {
            focus_cache.AddProperty(property)?;
        }

        Ok((uia, point_cache, focus_cache))
    }
}

fn read_point(
    uia: &IUIAutomation,
    cache: &IUIAutomationCacheRequest,
    point: POINT,
    pid: u32,
    fg_hwnd: isize,
) -> Option<ClickSnapshot> {
    // SAFETY: same COM thread, cached properties of only the hit element.
    unsafe {
        let e = uia.ElementFromPointBuildCache(point, cache).ok()?;
        let r = e.CachedBoundingRectangle().ok()?;
        if e.CachedProcessId().ok()? as u32 != pid
            || e.CachedIsPassword().ok()?.as_bool()
            || !(r.left..r.right).contains(&point.x)
            || !(r.top..r.bottom).contains(&point.y)
        {
            return Some(ClickSnapshot {
                foreground_hwnd: fg_hwnd,
                hit_uia: false,
                disabled: false,
                focused: false,
                toggle_state: None,
                selected: None,
                expand_state: None,
            });
        }
        let disabled = !e.CachedIsEnabled().ok()?.as_bool();
        if disabled {
            return Some(ClickSnapshot {
                foreground_hwnd: fg_hwnd,
                hit_uia: true,
                disabled: true,
                focused: false,
                toggle_state: None,
                selected: None,
                expand_state: None,
            });
        }
        let ct = e.CachedControlType().ok()?;
        let is_generic_container =
            [UIA_WindowControlTypeId, UIA_PaneControlTypeId, UIA_CustomControlTypeId].contains(&ct);
        if is_generic_container {
            return Some(ClickSnapshot {
                foreground_hwnd: fg_hwnd,
                hit_uia: false,
                disabled: false,
                focused: false,
                toggle_state: None,
                selected: None,
                expand_state: None,
            });
        }
        let focused = e.CachedHasKeyboardFocus().ok().is_some_and(|b| b.as_bool());
        let toggle_state = e
            .GetCachedPropertyValue(UIA_ToggleToggleStatePropertyId)
            .ok()
            .and_then(|v| i32::try_from(&v).ok());
        let selected = e
            .GetCachedPropertyValue(UIA_SelectionItemIsSelectedPropertyId)
            .ok()
            .and_then(|v| bool::try_from(&v).ok());
        let expand_state = e
            .GetCachedPropertyValue(UIA_ExpandCollapseExpandCollapseStatePropertyId)
            .ok()
            .and_then(|v| i32::try_from(&v).ok());

        Some(ClickSnapshot {
            foreground_hwnd: fg_hwnd,
            hit_uia: true,
            disabled: false,
            focused,
            toggle_state,
            selected,
            expand_state,
        })
    }
}

fn classify_focus_kind(ct: windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID) -> FocusKind {
    if [
        UIA_EditControlTypeId,
        UIA_ComboBoxControlTypeId,
        UIA_DocumentControlTypeId,
    ]
    .contains(&ct)
    {
        FocusKind::Editable
    } else if [
        UIA_ButtonControlTypeId,
        UIA_CheckBoxControlTypeId,
        UIA_RadioButtonControlTypeId,
        UIA_MenuItemControlTypeId,
        UIA_SliderControlTypeId,
        UIA_ScrollBarControlTypeId,
        UIA_ImageControlTypeId,
        UIA_ToolBarControlTypeId,
        UIA_StatusBarControlTypeId,
        UIA_TitleBarControlTypeId,
        UIA_HyperlinkControlTypeId,
    ]
    .contains(&ct)
    {
        FocusKind::StaticNonEditable
    } else {
        FocusKind::Container
    }
}

fn read_focused_text(
    uia: &IUIAutomation,
    cache: &IUIAutomationCacheRequest,
    pid: u32,
    deadline: Instant,
) -> FocusedTextProbe {
    // SAFETY: worker owns an MTA COM apartment; strictly single-element read.
    unsafe {
        let Ok(e) = uia.GetFocusedElementBuildCache(cache) else {
            return FocusedTextProbe::Unknown;
        };
        let Ok(el_pid) = e.CachedProcessId() else {
            return FocusedTextProbe::Unknown;
        };
        if pid != 0 && el_pid as u32 != pid {
            return FocusedTextProbe::Unknown;
        }
        // Hard isolation: password controls are NEVER read via ValuePattern or TextPattern.
        if e.CachedIsPassword().is_ok_and(|b| b.as_bool()) {
            return FocusedTextProbe::Password;
        }
        if e.CachedIsEnabled().is_ok_and(|b| !b.as_bool()) {
            return FocusedTextProbe::Disabled;
        }
        let Ok(ct) = e.CachedControlType() else {
            return FocusedTextProbe::Unknown;
        };
        let kind = classify_focus_kind(ct);
        if kind == FocusKind::StaticNonEditable {
            return FocusedTextProbe::NonEditable;
        }
        let is_read_only = e
            .GetCachedPropertyValue(UIA_ValueIsReadOnlyPropertyId)
            .ok()
            .and_then(|v| bool::try_from(&v).ok())
            .unwrap_or(false);
        if kind == FocusKind::Editable && ct == UIA_EditControlTypeId && is_read_only {
            return FocusedTextProbe::NonEditable;
        }

        let automation_id = e.CachedAutomationId().ok().map(|s| s.to_string()).unwrap_or_default();
        let class_name = e.CachedClassName().ok().map(|s| s.to_string()).unwrap_or_default();

        let mut value = None;
        let mut caret_window = None;
        let mut has_selection = false;
        let mut selected_all = false;
        let mut is_long_doc = false;

        // Check TextPattern first when available so large multiline documents
        // (> MAX_DOC_FULL_CHARS) bypass Windows Win32 Edit ValuePattern's
        // silent prefix truncation and use a bounded caret-centered window.
        if Instant::now() < deadline
            && kind == FocusKind::Editable
            && let Ok(text_pat) = e.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
        {
            let doc = text_pat.DocumentRange().ok();
            let sel = text_pat.GetSelection().ok().and_then(|sels| {
                if sels.Length().unwrap_or(0) == 1 {
                    sels.GetElement(0).ok()
                } else {
                    None
                }
            });

            if let Some(ref sel_range) = sel
                && sel_range
                    .CompareEndpoints(TextPatternRangeEndpoint_Start, sel_range, TextPatternRangeEndpoint_End)
                    .is_ok_and(|cmp| cmp != 0)
            {
                has_selection = true;
                if let Some(ref doc_range) = doc {
                    let starts_same = sel_range
                        .CompareEndpoints(
                            TextPatternRangeEndpoint_Start,
                            doc_range,
                            TextPatternRangeEndpoint_Start,
                        )
                        .is_ok_and(|c| c == 0);
                    let ends_same = sel_range
                        .CompareEndpoints(TextPatternRangeEndpoint_End, doc_range, TextPatternRangeEndpoint_End)
                        .is_ok_and(|c| c == 0);
                    selected_all = starts_same && ends_same;
                }
            }

            if Instant::now() < deadline {
                if let Some(ref doc_range) = doc
                    && let Ok(raw) = doc_range.GetText(MAX_DOC_FULL_CHARS + 1)
                    && let Ok(s) = String::try_from(raw)
                {
                    if s.encode_utf16().count() <= MAX_DOC_FULL_CHARS as usize && s.len() <= MAX_READBACK_BYTES {
                        value = Some(s);
                    } else {
                        is_long_doc = true;
                    }
                }
                if is_long_doc
                    && Instant::now() < deadline
                    && let Some(ref sel_range) = sel
                    && let (Ok(left_range), Ok(right_range)) = (sel_range.Clone(), sel_range.Clone())
                {
                    let _ = left_range.MoveEndpointByRange(
                        TextPatternRangeEndpoint_End,
                        sel_range,
                        TextPatternRangeEndpoint_Start,
                    );
                    let _ = left_range.MoveEndpointByUnit(
                        TextPatternRangeEndpoint_Start,
                        TextUnit_Character,
                        -CARET_WINDOW_RADIUS,
                    );
                    let _ = right_range.MoveEndpointByRange(
                        TextPatternRangeEndpoint_Start,
                        sel_range,
                        TextPatternRangeEndpoint_End,
                    );
                    let _ = right_range.MoveEndpointByUnit(
                        TextPatternRangeEndpoint_End,
                        TextUnit_Character,
                        CARET_WINDOW_RADIUS,
                    );
                    let cap = CARET_WINDOW_RADIUS + 32;
                    if let (Ok(l_raw), Ok(r_raw)) = (left_range.GetText(cap), right_range.GetText(cap))
                        && let (Ok(left), Ok(right)) = (String::try_from(l_raw), String::try_from(r_raw))
                        && left.len() + right.len() <= MAX_READBACK_BYTES
                    {
                        caret_window = Some(CaretWindow { left, right });
                    }
                }
            }
        }

        // Classic Win32 Edit controls (e.g. Windows 10 notepad.exe) do not
        // implement UIA TextPattern and silently truncate UIA ValuePattern at
        // 4,096 UTF-16 chars. Read selection and (for long documents) a bounded
        // caret-centered line window directly via hang-proof SendMessageTimeoutW.
        if !is_long_doc
            && value.is_none()
            && caret_window.is_none()
            && Instant::now() < deadline
            && kind == FocusKind::Editable
            && class_name.eq_ignore_ascii_case("Edit")
            && let Ok(hwnd) = e.CachedNativeWindowHandle()
            && let Some(win32) = read_win32_edit_window(hwnd, deadline)
        {
            has_selection = win32.has_selection;
            selected_all = win32.selected_all;
            if win32.is_long {
                is_long_doc = true;
                caret_window = win32.caret_window;
            }
        }

        // Fall back to ValuePattern for controls without TextPattern (or short
        // single-line controls like browser Omnibox where ValuePattern exposes
        // the complete untruncated field value). Never trust ValuePattern when
        // TextPattern/Win32 already identified a long document, or when its
        // length hits the 4,096-char Win32 MSAA/UIA silent truncation ceiling.
        if !is_long_doc
            && Instant::now() < deadline
            && kind == FocusKind::Editable
            && let Ok(val_pat) = e.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            && !val_pat.CurrentIsReadOnly().is_ok_and(|b| b.as_bool())
            && let Ok(raw) = val_pat.CurrentValue()
            && let Ok(s) = String::try_from(raw)
            && s.len() <= MAX_READBACK_BYTES
            && s.encode_utf16().count() < VALUE_PATTERN_TRUNCATION_CAP
            && value.as_ref().is_none_or(|doc_s| s.len() >= doc_s.len())
        {
            value = Some(s);
        }

        let is_address_bar = looks_like_address_bar(&automation_id, &class_name, value.as_deref());
        FocusedTextProbe::Ready(TextFieldSnapshot {
            kind,
            is_address_bar,
            has_selection,
            selected_all,
            value,
            caret_window,
        })
    }
}

/// Windows Win32 Edit MSAA-to-UIA bridge silently truncates `ValuePattern` at
/// 4,096 UTF-16 characters without returning an error.
const VALUE_PATTERN_TRUNCATION_CAP: usize = 4_096;
const WIN32_LINE_BUF_CAP: usize = 1_024;
const WM_GETTEXTLENGTH: u32 = 0x000E;
const EM_GETSEL: u32 = 0x00B0;
const EM_LINEINDEX: u32 = 0x00BB;
const EM_GETLINE: u32 = 0x00C4;
const EM_LINEFROMCHAR: u32 = 0x00C9;
const EM_GETPASSWORDCHAR: u32 = 0x00D2;
const ES_PASSWORD_BIT: u32 = 0x0020;
const ES_READONLY_BIT: u32 = 0x0800;

struct Win32EditWindow {
    has_selection: bool,
    selected_all: bool,
    is_long: bool,
    caret_window: Option<CaretWindow>,
}

fn send_msg_bounded(hwnd: HWND, msg: u32, wparam: usize, lparam: isize, deadline: Instant) -> Option<usize> {
    let rem_ms = deadline.saturating_duration_since(Instant::now()).as_millis().min(20) as u32;
    if rem_ms == 0 {
        return None;
    }
    let mut result: usize = 0;
    // SAFETY: hang-proof bounded query with SMTO_ABORTIFHUNG on verified HWND.
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            WPARAM(wparam),
            LPARAM(lparam),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            rem_ms,
            Some(&mut result),
        )
    };
    (ok.0 != 0).then_some(result)
}

fn read_win32_edit_line(hwnd: HWND, line_idx: usize, deadline: Instant) -> Option<Vec<u16>> {
    let mut buf = vec![0u16; WIN32_LINE_BUF_CAP];
    buf[0] = (WIN32_LINE_BUF_CAP - 1) as u16;
    let copied = send_msg_bounded(hwnd, EM_GETLINE, line_idx, buf.as_mut_ptr() as isize, deadline)?;
    buf.truncate(copied.min(WIN32_LINE_BUF_CAP));
    Some(buf)
}

/// Bounded hang-proof caret-window reader for verified non-password classic
/// Win32 `Edit` controls. Reads only the 1-2 lines adjacent to the selection
/// without ever copying the full document.
fn read_win32_edit_window(hwnd: HWND, deadline: Instant) -> Option<Win32EditWindow> {
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: read-only style check; triple-guard password/read-only isolation.
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    if (style & (ES_PASSWORD_BIT | ES_READONLY_BIT)) != 0 {
        return None;
    }
    if send_msg_bounded(hwnd, EM_GETPASSWORDCHAR, 0, 0, deadline)? != 0 {
        return None;
    }

    let total_len = send_msg_bounded(hwnd, WM_GETTEXTLENGTH, 0, 0, deadline)? as u32;
    let mut sel_start: u32 = 0;
    let mut sel_end: u32 = 0;
    send_msg_bounded(
        hwnd,
        EM_GETSEL,
        (&mut sel_start as *mut u32) as usize,
        (&mut sel_end as *mut u32) as isize,
        deadline,
    )?;
    let has_selection = sel_end > sel_start;
    let selected_all = total_len > 0 && sel_start == 0 && sel_end >= total_len;
    if total_len <= MAX_DOC_FULL_CHARS as u32 {
        return Some(Win32EditWindow {
            has_selection,
            selected_all,
            is_long: false,
            caret_window: None,
        });
    }

    let radius = CARET_WINDOW_RADIUS as usize;

    let l_idx = send_msg_bounded(hwnd, EM_LINEFROMCHAR, sel_start as usize, 0, deadline)?;
    let l_start_raw = send_msg_bounded(hwnd, EM_LINEINDEX, l_idx, 0, deadline)?;
    if (l_start_raw as isize) < 0 {
        return None;
    }
    let l_start = l_start_raw as u32;
    if sel_start < l_start {
        return None;
    }
    let l_col = (sel_start - l_start) as usize;
    if l_col >= WIN32_LINE_BUF_CAP {
        return Some(Win32EditWindow {
            has_selection,
            selected_all,
            is_long: true,
            caret_window: None,
        });
    }
    let cur_left = read_win32_edit_line(hwnd, l_idx, deadline)?;
    let mut left_u16 = cur_left[..l_col.min(cur_left.len())].to_vec();
    if left_u16.len() < radius
        && l_idx > 0
        && let Some(mut prev) = read_win32_edit_line(hwnd, l_idx - 1, deadline)
    {
        prev.push(b'\n' as u16);
        prev.extend_from_slice(&left_u16);
        left_u16 = prev;
    }
    if left_u16.len() > radius {
        left_u16.drain(..left_u16.len() - radius);
    }

    let r_idx = send_msg_bounded(hwnd, EM_LINEFROMCHAR, sel_end as usize, 0, deadline)?;
    let r_start_raw = send_msg_bounded(hwnd, EM_LINEINDEX, r_idx, 0, deadline)?;
    if (r_start_raw as isize) < 0 {
        return None;
    }
    let r_start = r_start_raw as u32;
    if sel_end < r_start {
        return None;
    }
    let r_col = (sel_end - r_start) as usize;
    if r_col >= WIN32_LINE_BUF_CAP {
        return Some(Win32EditWindow {
            has_selection,
            selected_all,
            is_long: true,
            caret_window: None,
        });
    }
    let cur_right = read_win32_edit_line(hwnd, r_idx, deadline)?;
    let mut right_u16 = if r_col <= cur_right.len() {
        cur_right[r_col..].to_vec()
    } else {
        Vec::new()
    };
    if right_u16.len() < radius
        && let Some(next_start) = send_msg_bounded(hwnd, EM_LINEINDEX, r_idx + 1, 0, deadline)
        && (next_start as isize) >= 0
        && let Some(next_line) = read_win32_edit_line(hwnd, r_idx + 1, deadline)
    {
        right_u16.push(b'\n' as u16);
        right_u16.extend_from_slice(&next_line);
    }
    if right_u16.len() > radius {
        right_u16.truncate(radius);
    }

    let left = String::from_utf16_lossy(&left_u16);
    let right = String::from_utf16_lossy(&right_u16);
    if left.len() + right.len() > MAX_READBACK_BYTES {
        return Some(Win32EditWindow {
            has_selection,
            selected_all,
            is_long: true,
            caret_window: None,
        });
    }
    Some(Win32EditWindow {
        has_selection,
        selected_all,
        is_long: true,
        caret_window: Some(CaretWindow { left, right }),
    })
}
