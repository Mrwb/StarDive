//! OS-neutral decision rules for foreground Drive local single-point UIA
//! verification on Windows.
//!
//! Design guarantees:
//! - Strictly local evaluation: raw field strings are compared in-memory and
//!   immediately discarded. Only static status enums (`&'static str`) cross
//!   out of this module; no plaintext, window titles, or UIA trees are ever
//!   retained, logged, or serialized.
//! - Zero false-positive blocking on custom/canvas/browser containers: only
//!   explicitly non-editable static controls or disabled controls are refused
//!   before `SendInput`.
//! - Browser address-bar splice guard: detects when an old URL or full-selected
//!   value was accidentally kept and spliced with the newly typed text
//!   (`"mixed_old"`), preventing premature `Enter` submissions.

/// Maximum UTF-8 byte length read locally during foreground text readback.
pub const MAX_READBACK_BYTES: usize = 65_536;
/// Maximum UTF-16 character length for full-document `TextPattern` readback.
/// Kept below Windows Win32 `Edit` `ValuePattern` truncation thresholds so
/// longer documents always switch to a bounded caret-centered window.
pub const MAX_DOC_FULL_CHARS: i32 = 2_000;
/// Number of characters read before and after the caret/selection on large
/// `TextPattern` documents.
pub const CARET_WINDOW_RADIUS: i32 = 256;

/// Transient caret-centered text window captured locally for long
/// `TextPattern` documents (`left` = text immediately before the caret or
/// selection start; `right` = text immediately after the caret or selection
/// end). Never leaves this module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaretWindow {
    pub left: String,
    pub right: String,
}

/// Non-sensitive point-probe snapshot captured immediately before and after a
/// foreground Drive click.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClickSnapshot {
    pub foreground_hwnd: isize,
    pub hit_uia: bool,
    pub disabled: bool,
    pub focused: bool,
    pub toggle_state: Option<i32>,
    pub selected: Option<bool>,
    pub expand_state: Option<i32>,
}

/// Classify a foreground Drive click by comparing bounded pre-click and
/// post-click single-point UIA snapshots.
pub fn classify_click(before: Option<&ClickSnapshot>, after: Option<&ClickSnapshot>) -> &'static str {
    if let (Some(b), Some(a)) = (before, after) {
        if b.foreground_hwnd != 0 && a.foreground_hwnd != 0 && b.foreground_hwnd != a.foreground_hwnd {
            return "window_changed";
        }
        if (b.toggle_state.is_some() && a.toggle_state.is_some() && b.toggle_state != a.toggle_state)
            || (b.selected.is_some() && a.selected.is_some() && b.selected != a.selected)
            || (b.expand_state.is_some() && a.expand_state.is_some() && b.expand_state != a.expand_state)
        {
            return "state_changed";
        }
    }
    if let Some(a) = after {
        if a.hit_uia {
            if a.focused {
                return "uia_focus";
            }
            return "uia_hit";
        }
    }
    "visual_hit"
}

/// Coarse control kind used strictly for local foreground editability checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusKind {
    /// Standard editable field (`Edit`, `ComboBox`, `Document`).
    Editable,
    /// Generic container (`Pane`, `Custom`, `Group`, `Window`, `TabItem`, etc.)
    /// that may host custom-drawn or web/Electron editors.
    Container,
    /// Explicitly non-editable static/action control (`Button`, `CheckBox`,
    /// `RadioButton`, `MenuItem`, `Slider`, `ScrollBar`, `Image`, `ToolBar`,
    /// `StatusBar`, `TitleBar`, `Hyperlink`).
    StaticNonEditable,
}

/// Result of a bounded local single-element UIA query on the current keyboard
/// focus right before or after a foreground Drive `type` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FocusedTextProbe {
    /// Focus could not be queried or timed out within budget; allow typing and
    /// fall back to visual verification.
    Unknown,
    /// Password control detected (`IsPassword == true`); never read plaintext.
    Password,
    /// Control is explicitly disabled (`IsEnabled == false`).
    Disabled,
    /// Control is explicitly non-editable (`StaticNonEditable` or read-only
    /// standard editable control).
    NonEditable,
    /// Focus is editable or a permissive container. `value` is transient and
    /// must never leave the local verification call.
    Ready(TextFieldSnapshot),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextFieldSnapshot {
    pub kind: FocusKind,
    pub is_address_bar: bool,
    pub has_selection: bool,
    pub selected_all: bool,
    pub value: Option<String>,
    pub caret_window: Option<CaretWindow>,
}

/// Decide whether a foreground Drive `type` command may proceed before posting
/// any `SendInput` records.
///
/// Only unambiguously disabled or non-editable controls are refused (with zero
/// OS events posted). Unknown, password, and custom/web containers are allowed
/// so non-UIA apps are never falsely blocked.
pub fn precheck_drive_type(probe: &FocusedTextProbe) -> Result<(), &'static str> {
    match probe {
        FocusedTextProbe::Disabled => Err("element_disabled"),
        FocusedTextProbe::NonEditable => Err("focus_unverified"),
        FocusedTextProbe::Unknown | FocusedTextProbe::Password | FocusedTextProbe::Ready(_) => Ok(()),
    }
}

/// Heuristic local check for browser address bars (Chrome, Edge, Brave, Doubao,
/// etc.) using UIA metadata or an existing URL value. Never hardcodes a single
/// browser brand.
pub fn looks_like_address_bar(automation_id: &str, class_name: &str, value: Option<&str>) -> bool {
    let id = automation_id.to_ascii_lowercase();
    let cls = class_name.to_ascii_lowercase();
    if id.contains("address")
        || id.contains("omnibox")
        || id.contains("urlbar")
        || id.contains("location")
        || cls.contains("omnibox")
        || cls.contains("urlbar")
    {
        return true;
    }
    if let Some(v) = value {
        let trimmed = v.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("chrome://")
            || lower.starts_with("edge://")
            || lower.starts_with("about:")
            || lower.starts_with("file://")
        {
            return true;
        }
    }
    false
}

/// Normalize CRLF/CR to LF for local text comparison only.
fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// True when `after` equals `before` with `typed` inserted cleanly at a single
/// UTF-8 character boundary.
fn is_single_insertion(before: &str, typed: &str, after: &str) -> bool {
    if after.len() != before.len() + typed.len() {
        return false;
    }
    for (idx, _) in before.char_indices() {
        if after.is_char_boundary(idx)
            && after.is_char_boundary(idx + typed.len())
            && after[..idx] == before[..idx]
            && &after[idx..idx + typed.len()] == typed
            && after[idx + typed.len()..] == before[idx..]
        {
            return true;
        }
    }
    // Insertion at the very end.
    after.starts_with(before) && after[before.len()..] == *typed
}

/// Extract a stable non-trivial fragment of `before` (e.g. an old URL host/path
/// or prefix) to detect accidental splicing after a broken full-selection.
fn still_contains_old_content(before: &str, typed: &str, after: &str) -> bool {
    let b = before.trim();
    if b.is_empty() || b == typed.trim() {
        return false;
    }
    // Exact containment of old text alongside the newly typed text.
    if after.contains(b) && after.len() > typed.len() {
        return true;
    }
    // Split insertion into the middle of old text (e.g. `https://github.com/抖音starixs/...`).
    if is_single_insertion(before, typed, after) {
        return true;
    }
    // Partial prefix/suffix survival of an old URL when typed text was inserted inside it.
    let b_lower = b.to_ascii_lowercase();
    let a_lower = after.to_ascii_lowercase();
    let t_lower = typed.to_ascii_lowercase();
    for scheme in ["https://", "http://", "chrome://", "edge://"] {
        if b_lower.starts_with(scheme) && a_lower.starts_with(scheme) && !t_lower.starts_with(scheme) {
            return true;
        }
    }
    false
}

/// Compare transient pre-type and post-type caret-centered windows on large
/// `TextPattern` documents where reading the entire body would exceed budget.
fn classify_caret_window(before: &CaretWindow, after: &CaretWindow, typed: &str, had_selection: bool) -> &'static str {
    let l0 = normalize_newlines(&before.left);
    let r0 = normalize_newlines(&before.right);
    let l1 = normalize_newlines(&after.left);
    let r1 = normalize_newlines(&after.right);
    let t = normalize_newlines(typed);

    if !had_selection && l1 == l0 && r1 == r0 {
        return "unchanged";
    }
    let right_matches = r1 == r0 || r1.starts_with(&r0) || r0.starts_with(&r1);
    if right_matches {
        if let Some(prev_left) = l1.strip_suffix(&t)
            && l0.ends_with(prev_left)
        {
            return "verified";
        }
        if t.chars().count() >= CARET_WINDOW_RADIUS as usize && !l1.is_empty() && t.ends_with(&l1) {
            return "verified";
        }
    }
    if l1 == l0 && r1 == r0 {
        return "unchanged";
    }
    "partial"
}

/// Compare transient pre-type and post-type local UIA snapshots for a
/// foreground Drive `type` action.
///
/// Returns one of the protocol `drive_text` status enums:
/// - `"verified"`
/// - `"mixed_old"`
/// - `"unchanged"`
/// - `"partial"`
/// - `"unreadable"`
pub fn classify_drive_type(before: &FocusedTextProbe, after: &FocusedTextProbe, typed: &str) -> &'static str {
    if typed.is_empty() {
        return "unreadable";
    }
    let (FocusedTextProbe::Ready(b_snap), FocusedTextProbe::Ready(a_snap)) = (before, after) else {
        return "unreadable";
    };
    let (Some(b_raw), Some(a_raw)) = (b_snap.value.as_deref(), a_snap.value.as_deref()) else {
        if let (Some(bw), Some(aw)) = (&b_snap.caret_window, &a_snap.caret_window) {
            return classify_caret_window(bw, aw, typed, b_snap.has_selection);
        }
        return "unreadable";
    };

    let b = normalize_newlines(b_raw);
    let a = normalize_newlines(a_raw);
    let t = normalize_newlines(typed);

    if a == b {
        return "unchanged";
    }

    let replacing_context = !b.trim().is_empty() && (b_snap.is_address_bar || b_snap.selected_all);
    if replacing_context {
        // Exact replacement (or browser address-bar inline autocomplete that starts
        // with the newly typed text and no longer carries the old URL).
        if a == t {
            return "verified";
        }
        if still_contains_old_content(&b, &t, &a) {
            return "mixed_old";
        }
        if b_snap.is_address_bar {
            let a_trim = a.trim();
            let t_trim = t.trim();
            if !t_trim.is_empty() && a_trim.to_ascii_lowercase().starts_with(&t_trim.to_ascii_lowercase()) {
                return "verified";
            }
        }
        return if a.contains(&t) { "mixed_old" } else { "partial" };
    }

    // Empty field before typing, or clean full-field replacement (e.g. Ctrl+A
    // followed by typing in controls where UIA does not expose `selected_all`).
    if b.is_empty() || a == t {
        return if a == t { "verified" } else { "partial" };
    }

    // Normal non-empty field without full selection: exact single-point insert/append.
    if is_single_insertion(&b, &t, &a) {
        return "verified";
    }

    // Partial selection replaced with `t`: result contains `t` and did not grow
    // beyond `before + typed`.
    if b_snap.has_selection && a.contains(&t) && a.len() <= b.len() + t.len() {
        return "verified";
    }

    "partial"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap_click(
        fg: isize,
        hit_uia: bool,
        focused: bool,
        toggle: Option<i32>,
        selected: Option<bool>,
        expand: Option<i32>,
    ) -> ClickSnapshot {
        ClickSnapshot {
            foreground_hwnd: fg,
            hit_uia,
            disabled: false,
            focused,
            toggle_state: toggle,
            selected,
            expand_state: expand,
        }
    }

    #[test]
    fn classify_click_distinguishes_window_state_focus_hit_and_visual() {
        let b = snap_click(100, true, false, Some(0), None, None);
        let a_win = snap_click(200, false, false, None, None, None);
        assert_eq!(classify_click(Some(&b), Some(&a_win)), "window_changed");

        let a_toggle = snap_click(100, true, true, Some(1), None, None);
        assert_eq!(classify_click(Some(&b), Some(&a_toggle)), "state_changed");

        let a_focus = snap_click(100, true, true, Some(0), None, None);
        assert_eq!(classify_click(Some(&b), Some(&a_focus)), "uia_focus");

        let a_hit = snap_click(100, true, false, Some(0), None, None);
        assert_eq!(classify_click(Some(&b), Some(&a_hit)), "uia_hit");

        let a_visual = snap_click(100, false, false, None, None, None);
        assert_eq!(classify_click(Some(&b), Some(&a_visual)), "visual_hit");
        assert_eq!(classify_click(None, None), "visual_hit");
    }

    #[test]
    fn precheck_refuses_only_clearly_non_editable_or_disabled_focus() {
        assert_eq!(
            precheck_drive_type(&FocusedTextProbe::Disabled),
            Err("element_disabled")
        );
        assert_eq!(
            precheck_drive_type(&FocusedTextProbe::NonEditable),
            Err("focus_unverified")
        );
        assert_eq!(precheck_drive_type(&FocusedTextProbe::Unknown), Ok(()));
        assert_eq!(precheck_drive_type(&FocusedTextProbe::Password), Ok(()));
        assert_eq!(
            precheck_drive_type(&FocusedTextProbe::Ready(TextFieldSnapshot {
                kind: FocusKind::Container,
                is_address_bar: false,
                has_selection: false,
                selected_all: false,
                value: None,
                caret_window: None,
            })),
            Ok(())
        );
    }

    #[test]
    fn detects_browser_address_bar_by_id_class_or_url() {
        assert!(looks_like_address_bar("AddressEditBox", "Edit", None));
        assert!(looks_like_address_bar("", "Chrome_OmniboxView", None));
        assert!(looks_like_address_bar(
            "",
            "",
            Some("https://github.com/starixs/StarDive/pull/565")
        ));
        assert!(!looks_like_address_bar("chat_input", "Edit", Some("明天上午十点开会")));
    }

    fn ready(val: Option<&str>, addr: bool, has_sel: bool, sel_all: bool) -> FocusedTextProbe {
        FocusedTextProbe::Ready(TextFieldSnapshot {
            kind: FocusKind::Editable,
            is_address_bar: addr,
            has_selection: has_sel,
            selected_all: sel_all,
            value: val.map(String::from),
            caret_window: None,
        })
    }

    fn ready_window(left: &str, right: &str, has_sel: bool) -> FocusedTextProbe {
        FocusedTextProbe::Ready(TextFieldSnapshot {
            kind: FocusKind::Editable,
            is_address_bar: false,
            has_selection: has_sel,
            selected_all: false,
            value: None,
            caret_window: Some(CaretWindow {
                left: left.into(),
                right: right.into(),
            }),
        })
    }

    #[test]
    fn address_bar_clean_replace_verifies_and_old_url_splice_flags_mixed_old() {
        let old_url = "https://github.com/starixs/StarDive/pull/565";
        let before = ready(Some(old_url), true, true, true);

        // Clean overwrite after Ctrl+L -> Backspace -> type "抖音".
        let after_ok = ready(Some("抖音"), true, false, false);
        assert_eq!(classify_drive_type(&before, &after_ok, "抖音"), "verified");

        // Inline browser autocomplete starting with typed prefix without old URL.
        let after_ac = ready(Some("douyin.com"), true, false, false);
        assert_eq!(classify_drive_type(&before, &after_ac, "douyin"), "verified");

        // Clicked inside the highlighted URL -> spliced in the middle.
        let after_splice = ready(
            Some("https://github.com/抖音starixs/StarDive/pull/565"),
            true,
            false,
            false,
        );
        assert_eq!(classify_drive_type(&before, &after_splice, "抖音"), "mixed_old");

        // Appended to the end of the old URL without clearing it.
        let after_append = ready(
            Some("https://github.com/starixs/StarDive/pull/565抖音"),
            true,
            false,
            false,
        );
        assert_eq!(classify_drive_type(&before, &after_append, "抖音"), "mixed_old");

        // Keys swallowed completely (unchanged).
        let after_same = ready(Some(old_url), true, true, true);
        assert_eq!(classify_drive_type(&before, &after_same, "抖音"), "unchanged");
    }

    #[test]
    fn normal_edit_field_verifies_empty_append_insert_partial_and_unreadable() {
        // Empty field -> exact match.
        assert_eq!(
            classify_drive_type(
                &ready(Some(""), false, false, false),
                &ready(Some("明天上午十点开会"), false, false, false),
                "明天上午十点开会",
            ),
            "verified"
        );
        // Existing draft -> append.
        assert_eq!(
            classify_drive_type(
                &ready(Some("你好，"), false, false, false),
                &ready(Some("你好，明天开会"), false, false, false),
                "明天开会",
            ),
            "verified"
        );
        // Existing draft -> middle insert.
        assert_eq!(
            classify_drive_type(
                &ready(Some("ab"), false, false, false),
                &ready(Some("aXYb"), false, false, false),
                "XY",
            ),
            "verified"
        );
        // Clean full replacement even when UIA did not expose `selected_all` (e.g. classic Notepad after Ctrl+A).
        assert_eq!(
            classify_drive_type(
                &ready(Some("旧草稿内容需要替换"), false, false, false),
                &ready(Some("全新正文"), false, false, false),
                "全新正文",
            ),
            "verified"
        );
        // Dropped characters -> partial.
        assert_eq!(
            classify_drive_type(
                &ready(Some(""), false, false, false),
                &ready(Some("明天上午"), false, false, false),
                "明天上午十点开会",
            ),
            "partial"
        );
        // Password / non-UIA field -> unreadable.
        assert_eq!(
            classify_drive_type(&FocusedTextProbe::Password, &FocusedTextProbe::Password, "secret"),
            "unreadable"
        );
        assert_eq!(
            classify_drive_type(
                &ready(None, false, false, false),
                &ready(None, false, false, false),
                "abc"
            ),
            "unreadable"
        );
    }

    #[test]
    fn long_document_caret_window_verifies_end_middle_replace_unchanged_and_partial() {
        // Appending at the end of a huge log file (window slides right by 2 chars).
        let before_end = ready_window("...line 99998\nline 99999: ", "", false);
        let after_end = ready_window(".line 99998\nline 99999: 星潜", "", false);
        assert_eq!(classify_drive_type(&before_end, &after_end, "星潜"), "verified");

        // Inserting in the middle of a huge document (CRLF normalized to LF).
        let before_mid = ready_window("prefix_AAAA", "\r\nBBBB_suffix", false);
        let after_mid = ready_window("efix_AAAA你好", "\nBBBB_suffix", false);
        assert_eq!(classify_drive_type(&before_mid, &after_mid, "你好"), "verified");

        // Replacing a selection in the middle of a huge document.
        let before_sel = ready_window("keep_before_", "_keep_after", true);
        let after_sel = ready_window("ep_before_NEW", "_keep_after", false);
        assert_eq!(classify_drive_type(&before_sel, &after_sel, "NEW"), "verified");

        // Dropped key even when previous char equals typed char -> unchanged.
        let before_drop = ready_window("...hello", " world", false);
        let after_drop = ready_window("...hello", " world", false);
        assert_eq!(classify_drive_type(&before_drop, &after_drop, "o"), "unchanged");

        // Truncated typing -> partial.
        let before_part = ready_window("...draft: ", " end", false);
        let after_part = ready_window(".draft: 你好", " end", false);
        assert_eq!(classify_drive_type(&before_part, &after_part, "你好星潜"), "partial");
    }
}
