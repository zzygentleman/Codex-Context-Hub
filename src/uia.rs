use std::{
    fmt::Write as _,
    ptr::null_mut,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    core::Interface,
    Win32::{
        Foundation::HWND,
        System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED},
        UI::Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationSelectionItemPattern,
            TreeScope_Descendants, UIA_ButtonControlTypeId,
            UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_CustomControlTypeId,
            UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_GroupControlTypeId,
            UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId, UIA_MenuItemControlTypeId,
            UIA_PaneControlTypeId, UIA_ProgressBarControlTypeId, UIA_SelectionItemPatternId,
            UIA_TabItemControlTypeId, UIA_TextControlTypeId,
        },
    },
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, BOOL, HANDLE, HWND as RawHwnd, LPARAM, RECT as RawRect, TRUE,
        WAIT_OBJECT_0,
    },
    System::Threading::{
        CreateEventW, GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, ResetEvent,
        SetEvent, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
    },
    UI::{
        Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
        HiDpi::{GetDpiForWindow, SetProcessDpiAwarenessContext},
        WindowsAndMessaging::{
            DispatchMessageW, EnumWindows, GetForegroundWindow, GetWindowRect, MSG,
            GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, MsgWaitForMultipleObjects,
            PeekMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_FOCUS, EVENT_OBJECT_HIDE,
            EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
            EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART,
            PM_REMOVE, QS_ALLINPUT, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
        },
    },
};

// Placement policy for the Codex Context Hub status strip (geometry in physical pixels, constants in DIP).
pub const CONTEXT_INDICATOR_FALLBACK_DIP: f64 = 24.0;
pub const ENTRY_VISUAL_GAP_DIP: f64 = 19.0;
pub const HORIZONTAL_PADDING_DIP: f64 = 10.0;
pub const LEFT_WINDOW_TO_PROTECTED_EDGE_DIP: f64 =
    ENTRY_VISUAL_GAP_DIP - HORIZONTAL_PADDING_DIP;
pub const RIGHT_WINDOW_TO_SELECTOR_DIP: f64 = 4.0;
pub const MAX_WIDTH_DIP: f64 = 336.0;
pub const HEIGHT_DIP: f64 = 30.0;

const EVENT_COALESCE: Duration = Duration::from_millis(80);
const FALLBACK_REFRESH: Duration = Duration::from_secs(2);
const TRANSIENT_GRACE: Duration = Duration::from_millis(2500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Chat,
    Document,
    Unknown,
}

impl Surface {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Document => "document",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceReason {
    Valid,
    DocumentSurface,
    UnknownSurface,
    NoSpace,
    UnsafeGeometry,
    QueryUnavailable,
}

impl PlaceReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::DocumentSurface => "document-surface",
            Self::UnknownSurface => "unknown-surface",
            Self::NoSpace => "no-space",
            Self::UnsafeGeometry => "unsafe-geometry",
            Self::QueryUnavailable => "query-unavailable",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub visible: bool,
    pub doc: bool,
    pub reason: PlaceReason,
    pub align_right: bool,
    pub background_points: Vec<(i32, i32)>,
}

impl Default for Placement {
    fn default() -> Self {
        Self {
            x: 0,
            y: 0,
            width: 320,
            height: 30,
            visible: false,
            doc: false,
            reason: PlaceReason::QueryUnavailable,
            align_right: false,
            background_points: Vec::new(),
        }
    }
}

impl Placement {
    fn hidden(reason: PlaceReason, document: bool) -> Self {
        Self {
            reason,
            doc: document,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub fn center_y(&self) -> i32 {
        self.top + self.height() / 2
    }

    fn area(&self) -> i64 {
        self.width().max(0) as i64 * self.height().max(0) as i64
    }

    fn intersects(&self, other: &Self) -> bool {
        self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top
    }

    fn contains(&self, other: &Self) -> bool {
        self.left <= other.left
            && self.top <= other.top
            && self.right >= other.right
            && self.bottom >= other.bottom
    }

    fn as_placement(&self, align_right: bool, background_points: Vec<(i32, i32)>) -> Placement {
        Placement {
            x: self.left,
            y: self.top,
            width: self.width(),
            height: self.height(),
            visible: true,
            doc: false,
            reason: PlaceReason::Valid,
            align_right,
            background_points,
        }
    }
}

/// Structural state used by placement. Document rectangles contain only geometry, never content.
pub struct Geometry {
    pub host: Rect,
    pub composer: Rect,
    pub model: Rect,
    pub ring: Option<Rect>,
    pub controls: Vec<Rect>,
    pub documents: Vec<Rect>,
    pub surface: Surface,
}

fn overlaps_row(a: &Rect, b: &Rect) -> bool {
    a.top < b.bottom && a.bottom > b.top
}

fn background_points(g:&Geometry,candidate:&Rect)->Vec<(i32,i32)> {
    let mut points=Vec::new();
    for y in [16,28,40,52,64] {
        for x in [20,35,50,65,80] {
            let point=(g.composer.left+g.composer.width()*x/100,g.composer.top+g.composer.height()*y/100);
            let probe=Rect{left:point.0-2,top:point.1-2,right:point.0+3,bottom:point.1+3};
            if !g.composer.contains(&probe) || probe.intersects(candidate) || probe.intersects(&g.model) || g.ring.map(|r|probe.intersects(&r)).unwrap_or(false) || g.controls.iter().any(|r|probe.intersects(r)) || g.documents.iter().any(|r|probe.intersects(r)) { continue; }
            points.push(point);
        }
    }
    points
}

fn candidate_clear(g: &Geometry, candidate: &Rect) -> bool {
    if candidate.width() < 20 || candidate.height() <= 0 {
        return false;
    }
    if !g.host.contains(candidate) || !g.composer.contains(candidate) {
        return false;
    }
    if candidate.intersects(&g.model) || g.ring.map(|r| candidate.intersects(&r)).unwrap_or(false)
    {
        return false;
    }
    if g.controls.iter().any(|r| candidate.intersects(r)) {
        return false;
    }
    if g.documents.iter().any(|r| candidate.intersects(r)) {
        return false;
    }
    true
}

fn width_before_documents(
    anchor: i32,
    direction: i32,
    desired: i32,
    y: i32,
    height: i32,
    documents: &[Rect],
    gap: i32,
) -> i32 {
    let mut available = desired;
    let (probe_left, probe_right) = if direction < 0 {
        (anchor - desired, anchor)
    } else {
        (anchor, anchor + desired)
    };
    let band = Rect {
        left: probe_left,
        top: y,
        right: probe_right,
        bottom: y + height,
    };
    for doc in documents {
        if !overlaps_row(doc, &band) {
            continue;
        }
        if direction < 0 && doc.right <= anchor && doc.right > probe_left {
            available = available.min((anchor - doc.right - gap).max(0));
        } else if direction > 0 && doc.left >= anchor && doc.left < probe_right {
            available = available.min((doc.left - gap - anchor).max(0));
        } else if band.intersects(doc) {
            available = 0;
        }
    }
    available
}

/// Chooses a side and width, then applies the final geometry guard. Any uncertain layout hides.
pub fn place(g: &Geometry, scale: f64) -> Placement {
    match g.surface {
        Surface::Document => {
            return Placement::hidden(PlaceReason::DocumentSurface, true)
        }
        Surface::Unknown => return Placement::hidden(PlaceReason::UnknownSurface, false),
        Surface::Chat => {}
    }

    let right_gap = ((RIGHT_WINDOW_TO_SELECTOR_DIP * scale).round() as i32).max(2);
    let left_gap = ((LEFT_WINDOW_TO_PROTECTED_EDGE_DIP * scale).round() as i32).max(1);
    let ring_reserve = (CONTEXT_INDICATOR_FALLBACK_DIP * scale).ceil() as i32;
    let height = ((HEIGHT_DIP * scale).round() as i32).max(1);
    let max_width = ((MAX_WIDTH_DIP * scale).round() as i32).max(1);

    let mut right_boundary = g.composer.right;
    let mut left_boundary = g.composer.left;
    for b in &g.controls {
        if !overlaps_row(b, &g.model) {
            continue;
        }
        let inside_model = b.left >= g.model.left
            && b.right <= g.model.right
            && b.top >= g.model.top
            && b.bottom <= g.model.bottom;
        if inside_model {
            continue;
        }
        if b.left > g.model.right + 2 {
            right_boundary = right_boundary.min(b.left);
        }
        if b.right < g.model.left - 2 {
            left_boundary = left_boundary.max(b.right);
        }
    }

    let protected = match g.ring {
        Some(r) => r.left,
        None => g.model.left - ring_reserve,
    };
    let y = g.model.center_y() - height / 2;
    let right_x = g.model.right + right_gap;
    let left_anchor_right = protected - left_gap;

    let raw_right = (right_boundary - g.model.right - right_gap * 2).max(0);
    let raw_left = ((protected - left_gap) - (left_boundary + right_gap)).max(0);
    let safe_right = width_before_documents(
        right_x,
        1,
        raw_right.min(max_width),
        y,
        height,
        &g.documents,
        right_gap,
    );
    let safe_left = width_before_documents(
        left_anchor_right,
        -1,
        raw_left.min(max_width),
        y,
        height,
        &g.documents,
        right_gap,
    );

    let prefer_left = raw_left >= 20 && raw_left > raw_right;
    let mut candidates = Vec::new();
    if prefer_left {
        candidates.push((
            Rect {
                left: left_anchor_right - safe_left,
                top: y,
                right: left_anchor_right,
                bottom: y + height,
            },
            true,
        ));
        candidates.push((
            Rect {
                left: right_x,
                top: y,
                right: right_x + safe_right,
                bottom: y + height,
            },
            false,
        ));
    } else {
        candidates.push((
            Rect {
                left: right_x,
                top: y,
                right: right_x + safe_right,
                bottom: y + height,
            },
            false,
        ));
        candidates.push((
            Rect {
                left: left_anchor_right - safe_left,
                top: y,
                right: left_anchor_right,
                bottom: y + height,
            },
            true,
        ));
    }

    for (candidate, on_left) in candidates {
        if candidate_clear(g, &candidate) {
            let points=background_points(g,&candidate);
            return candidate.as_placement(on_left,points);
        }
    }

    if safe_left < 20 && safe_right < 20 {
        Placement::hidden(PlaceReason::NoSpace, false)
    } else {
        Placement::hidden(PlaceReason::UnsafeGeometry, false)
    }
}

fn rect(e: &IUIAutomationElement) -> Option<Rect> {
    unsafe { e.CurrentBoundingRectangle().ok() }.map(|r| Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    })
}

fn class(e: &IUIAutomationElement) -> String {
    unsafe { e.CurrentClassName().map(|x| x.to_string()).unwrap_or_default() }
}

fn automation_id(e: &IUIAutomationElement) -> String {
    unsafe { e.CurrentAutomationId().map(|x| x.to_string()).unwrap_or_default() }
}

fn ctype(e: &IUIAutomationElement) -> i32 {
    unsafe { e.CurrentControlType().map(|x| x.0).unwrap_or(0) }
}

fn off(e: &IUIAutomationElement) -> bool {
    unsafe { e.CurrentIsOffscreen().map(|x| x.as_bool()).unwrap_or(true) }
}

fn name(e: &IUIAutomationElement) -> String {
    unsafe { e.CurrentName().map(|x| x.to_string()).unwrap_or_default() }
}

fn exe_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n) != 0;
        CloseHandle(h);
        if ok {
            Some(String::from_utf16_lossy(&buf[..n as usize]))
        } else {
            None
        }
    }
}

fn exe_name(pid: u32) -> String {
    exe_path(pid)
        .unwrap_or_default()
        .rsplit('\\')
        .next()
        .unwrap_or("")
        .to_lowercase()
}

fn is_codex_window(h: RawHwnd) -> bool {
    unsafe {
        if h.is_null() || IsWindowVisible(h) == 0 || IsIconic(h) != 0 {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, &mut pid);
        match exe_path(pid) {
            Some(p) => {
                let l = p.to_lowercase();
                l.contains("openai.codex") || l.ends_with("\\codex.exe")
            }
            None => false,
        }
    }
}

unsafe extern "system" fn collect(h: RawHwnd, l: LPARAM) -> BOOL {
    let v = &mut *(l as *mut Vec<RawHwnd>);
    v.push(h);
    TRUE
}

/// Prefers the foreground Codex window, otherwise the largest visible one.
pub fn find_codex_window() -> Option<RawHwnd> {
    unsafe {
        let fg = GetForegroundWindow();
        if is_codex_window(fg) {
            return Some(fg);
        }
        let mut all: Vec<RawHwnd> = Vec::new();
        EnumWindows(Some(collect), &mut all as *mut _ as LPARAM);
        all.into_iter()
            .filter(|h| is_codex_window(*h))
            .max_by_key(|h| {
                let mut r: RawRect = std::mem::zeroed();
                GetWindowRect(*h, &mut r);
                (r.right - r.left) as i64 * (r.bottom - r.top) as i64
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Foreground {
    Codex,
    TransientInput,
    OtherApplication,
    OwnWindow,
    None,
}

fn transient_input(pid: u32, hwnd: RawHwnd) -> bool {
    let leaf = exe_name(pid);
    const INPUT_PROCESSES: &[&str] = &[
        "textinputhost.exe",
        "ctfmon.exe",
        "inputapp.exe",
        "chsime.exe",
        "microsofttextinputapplication.exe",
    ];
    if INPUT_PROCESSES.iter().any(|n| leaf == *n) {
        return true;
    }
    unsafe {
        if hwnd.is_null() {
            return false;
        }
        let mut r: RawRect = std::mem::zeroed();
        GetWindowRect(hwnd, &mut r);
        (r.right - r.left) < 520 || (r.bottom - r.top) < 420
    }
}

fn foreground_relation(host: RawHwnd) -> Foreground {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return Foreground::None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, &mut pid);
        if pid == GetCurrentProcessId() {
            return Foreground::OwnWindow;
        }
        if fg == host {
            return Foreground::Codex;
        }
        let p = exe_path(pid).unwrap_or_default().to_lowercase();
        if p.contains("openai.codex") || p.ends_with("\\codex.exe") {
            return Foreground::Codex;
        }
        if transient_input(pid, fg) {
            Foreground::TransientInput
        } else {
            Foreground::OtherApplication
        }
    }
}

/// Must run before any window/UIA call: without Per-Monitor V2 the process sees virtualized 96-DPI coordinates.
pub fn init_dpi_awareness() {
    unsafe {
        SetProcessDpiAwarenessContext(-4isize as *mut core::ffi::c_void);
    }
}

pub fn dpi_scale(host: RawHwnd) -> f64 {
    unsafe {
        let d = GetDpiForWindow(host);
        if d == 0 {
            1.0
        } else {
            d as f64 / 96.0
        }
    }
}

fn within_walker(
    uia: &IUIAutomation,
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
    ancestor: &IUIAutomationElement,
) -> bool {
    let mut cur = element.clone();
    for _ in 0..48 {
        if unsafe {
            uia.CompareElements(&cur, ancestor)
                .map(|b| b.as_bool())
                .unwrap_or(false)
        } {
            return true;
        }
        match unsafe { walker.GetParentElement(&cur) } {
            Ok(p) => {
                if p.as_raw().is_null() {
                    break;
                }
                cur = p;
            }
            Err(_) => break,
        }
    }
    false
}

fn within(
    uia: &IUIAutomation,
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
    ancestor: &IUIAutomationElement,
) -> bool {
    if within_walker(uia, walker, element, ancestor) {
        return true;
    }
    // Chromium exposes different ancestor chains in RawView and ControlView. ElementFromPoint can
    // return a control-view node while the first composer lookup climbed the raw view.
    unsafe { uia.ControlViewWalker() }
        .ok()
        .map(|control| within_walker(uia, &control, element, ancestor))
        .unwrap_or(false)
}

fn model_hints(model: &str) -> Vec<String> {
    let mut hints = vec![
        "模型".to_string(),
        "model".to_string(),
        "选择模型".to_string(),
    ];
    let m = model.trim();
    if m.is_empty() {
        return hints;
    }
    hints.push(m.to_string());
    if let Some(i) = m.find(|c| c == '-' || c == '_' || c == '.' || c == '/') {
        if i >= 3 {
            hints.push(m[..i].to_string());
        }
    }
    let l = m.to_lowercase();
    if l.starts_with("deepseek") {
        hints.push("deepseek".into());
    }
    if l.starts_with("gpt") {
        hints.push("gpt".into());
    }
    hints
}

fn interactive(t: i32) -> bool {
    t == UIA_ButtonControlTypeId.0
        || t == UIA_ComboBoxControlTypeId.0
        || t == UIA_CheckBoxControlTypeId.0
        || t == UIA_MenuItemControlTypeId.0
        || t == UIA_HyperlinkControlTypeId.0
}

fn lower_meta(e: &IUIAutomationElement) -> (String, String) {
    (class(e).to_lowercase(), automation_id(e).to_lowercase())
}

fn token_text(class_name: &str, auto_id: &str) -> String {
    format!("{} {}", class_name, auto_id).to_lowercase()
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

fn reading_token(class_name: &str, auto_id: &str) -> bool {
    let h = token_text(class_name, auto_id);
    contains_any(
        &h,
        &[
            "file-view",
            "fileview",
            "file-tab",
            "filetab",
            "file-preview",
            "filepreview",
            "doc-view",
            "docview",
            "document-view",
            "documentview",
            "document-viewer",
            "documentviewer",
            "file-pane",
            "filepane",
            "file-content",
            "filecontent",
            "markdown-preview",
            "markdownpreview",
            "code-view",
            "codeview",
            "diff-view",
            "diffview",
            "diff-viewer",
            "diffviewer",
            "diff-editor",
            "diffeditor",
            "diff-tab",
            "difftab",
            "image-preview",
            "imagepreview",
            "image-viewer",
            "imageviewer",
            "artifact-view",
            "artifactview",
            "reading-pane",
            "readingpane",
            "viewer",
            "editor-tab",
            "editortab",
            "monaco-editor",
            "cm-editor",
            "prosemirror",
        ],
    )
}

fn selected_reading_tab(
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
) -> bool {
    if ctype(element) != UIA_TabItemControlTypeId.0 || off(element) {
        return false;
    }
    let selected = unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
            .and_then(|p| p.CurrentIsSelected())
            .map(|b| b.as_bool())
            .unwrap_or(false)
    };
    if !selected {
        return false;
    }
    let mut node = element.clone();
    for _ in 0..=5 {
        let (cl, ai) = lower_meta(&node);
        let h = token_text(&cl, &ai);
        if contains_any(
            &h,
            &[
                "file-tab",
                "filetab",
                "editor-tab",
                "editortab",
                "document-tab",
                "documenttab",
                "diff-tab",
                "difftab",
                "preview-tab",
                "previewtab",
                "artifact-tab",
            ],
        ) {
            return true;
        }
        match unsafe { walker.GetParentElement(&node) } {
            Ok(p) if !p.as_raw().is_null() => node = p,
            _ => break,
        }
    }
    false
}

fn substantial_reading_rect(r: &Rect, host: &Rect, scale: f64) -> bool {
    let min_w = (180.0 * scale).round() as i32;
    let min_h = (120.0 * scale).round() as i32;
    let min_area = (host.area() / 25).max(1);
    r.width() >= min_w && r.height() >= min_h && r.area() >= min_area
}

fn is_document_candidate(
    reading: bool,
    r: &Rect,
    host: &Rect,
    composer: &Rect,
    model: &Rect,
    scale: f64,
    nested_in_composer: impl FnOnce() -> bool,
) -> bool {
    if !reading
        || !substantial_reading_rect(r, host, scale)
        || r.contains(composer)
        || r.contains(model)
        || composer.contains(r)
    {
        return false;
    }
    !nested_in_composer()
}

fn focus_in_reading_surface(
    uia: &IUIAutomation,
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    focused: &IUIAutomationElement,
    composer: &IUIAutomationElement,
) -> bool {
    if within(uia, walker, focused, composer) {
        return false;
    }
    let mut node = focused.clone();
    for _ in 0..16 {
        if off(&node) {
            return false;
        }
        let (cl, ai) = lower_meta(&node);
        if reading_token(&cl, &ai) {
            return true;
        }
        match unsafe { walker.GetParentElement(&node) } {
            Ok(p) if !p.as_raw().is_null() => node = p,
            _ => break,
        }
    }
    false
}

fn probe_rect_hit(
    uia: &IUIAutomation,
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    composer: &IUIAutomationElement,
    candidate: &Rect,
) -> bool {
    let own_pid = unsafe { GetCurrentProcessId() } as i32;
    for num in [1i32, 2, 3] {
        let point = windows::Win32::Foundation::POINT {
            x: candidate.left + candidate.width() * num / 4,
            y: candidate.center_y(),
        };
        match unsafe { uia.ElementFromPoint(point) } {
            Ok(hit) if !hit.as_raw().is_null() => {
                let pid = unsafe { hit.CurrentProcessId().unwrap_or(-1) };
                if pid==own_pid {
                    continue;
                }
                // Chromium sometimes returns the document/pane node that owns the composer instead
                // of a descendant. That still proves the hit is not a sibling preview surface.
                if !within(uia, walker, &hit, composer)
                    && !within(uia, walker, composer, &hit)
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

struct Scene {
    host: RawHwnd,
    host_rect: Rect,
    composer_el: IUIAutomationElement,
    composer: Rect,
    model_el: IUIAutomationElement,
    model: Rect,
    ring_el: Option<IUIAutomationElement>,
    ring: Option<Rect>,
    controls: Vec<(IUIAutomationElement, Rect)>,
    documents: Vec<(IUIAutomationElement, Rect)>,
    surface: Surface,
    scale: f64,
}

impl Scene {
    fn geometry(&self) -> Geometry {
        Geometry {
            host: self.host_rect,
            composer: self.composer,
            model: self.model,
            ring: self.ring,
            controls: self.controls.iter().map(|(_, r)| *r).collect(),
            documents: self.documents.iter().map(|(_, r)| *r).collect(),
            surface: self.surface,
        }
    }

    fn refresh(&mut self) -> bool {
        if unsafe { IsWindow(self.host) == 0 || IsIconic(self.host) != 0 } {
            return false;
        }
        let mut host_rect: RawRect = unsafe { std::mem::zeroed() };
        if unsafe { GetWindowRect(self.host, &mut host_rect) == 0 } {
            return false;
        }
        self.host_rect = Rect {
            left: host_rect.left,
            top: host_rect.top,
            right: host_rect.right,
            bottom: host_rect.bottom,
        };
        let Some(composer) = rect(&self.composer_el) else {
            return false;
        };
        let Some(model) = rect(&self.model_el) else {
            return false;
        };
        if off(&self.composer_el)
            || off(&self.model_el)
            || composer.width() <= 0
            || model.width() <= 0
        {
            return false;
        }
        self.composer = composer;
        self.model = model;
        self.ring = match &self.ring_el {
            Some(e) if !off(e) => {
                let Some(r) = rect(e) else {
                    return false;
                };
                if r.width() <= 0 || r.height() <= 0 {
                    return false;
                }
                Some(r)
            }
            Some(_) => return false,
            None => None,
        };
        let mut controls = Vec::with_capacity(self.controls.len());
        for (e, _) in &self.controls {
            if off(e) {
                return false;
            }
            let Some(r) = rect(e) else {
                return false;
            };
            if r.width() <= 0 || r.height() <= 0 {
                return false;
            }
            controls.push((e.clone(), r));
        }
        let mut documents = Vec::with_capacity(self.documents.len());
        for (e, _) in &self.documents {
            if off(e) {
                return false;
            }
            let Some(r) = rect(e) else {
                return false;
            };
            if r.width() <= 0 || r.height() <= 0 {
                return false;
            }
            documents.push((e.clone(), r));
        }
        self.controls = controls;
        self.documents = documents;
        self.scale = dpi_scale(self.host);
        true
    }
}

struct FullScan {
    scene: Option<Scene>,
    transient_failure: bool,
}

fn full_scan(
    uia: &IUIAutomation,
    host: RawHwnd,
    model_hint: &str,
    validate_hit: bool,
) -> FullScan {
    unsafe {
        let root = match uia.ElementFromHandle(HWND(host as *mut core::ffi::c_void)) {
            Ok(root) => root,
            Err(_) => {
                return FullScan {
                    scene: None,
                    transient_failure: true,
                }
            }
        };
        let walker = match uia.RawViewWalker() {
            Ok(w) => w,
            Err(_) => {
                return FullScan {
                    scene: None,
                    transient_failure: true,
                }
            }
        };
        let condition = match uia.CreateTrueCondition() {
            Ok(c) => c,
            Err(_) => {
                return FullScan {
                    scene: None,
                    transient_failure: true,
                }
            }
        };
        let all = match root.FindAll(TreeScope_Descendants, &condition) {
            Ok(a) => a,
            Err(_) => {
                return FullScan {
                    scene: None,
                    transient_failure: true,
                }
            }
        };

        let mut host_rect_raw: RawRect = std::mem::zeroed();
        GetWindowRect(host, &mut host_rect_raw);
        let host_rect = Rect {
            left: host_rect_raw.left,
            top: host_rect_raw.top,
            right: host_rect_raw.right,
            bottom: host_rect_raw.bottom,
        };
        let scale = dpi_scale(host);

        // Composer: an Edit whose class tokens include ProseMirror, climbing to ComposerLayoutBody.
        let mut composer: Option<IUIAutomationElement> = None;
        for i in 0..all.Length().unwrap_or(0) {
            let Ok(e) = all.GetElement(i) else { continue };
            if ctype(&e) != UIA_EditControlTypeId.0 || off(&e) {
                continue;
            }
            if !class(&e)
                .to_lowercase()
                .split(' ')
                .any(|t| t == "prosemirror")
            {
                continue;
            }
            let mut node = e.clone();
            for _ in 0..7 {
                match walker.GetParentElement(&node) {
                    Ok(p) if !p.as_raw().is_null() => node = p,
                    _ => break,
                }
                if off(&node) {
                    continue;
                }
                let nc = class(&node);
                if nc == "ComposerLayoutBody" || nc.starts_with("ComposerLayoutBody-") {
                    composer = Some(node);
                    break;
                }
            }
            if composer.is_some() {
                break;
            }
        }
        let Some(composer) = composer else {
            return FullScan {
                scene: None,
                transient_failure: false,
            }
        };
        let Some(composer_rect) = rect(&composer) else {
            return FullScan {
                scene: None,
                transient_failure: true,
            }
        };
        if composer_rect.width() <= 0 || composer_rect.height() <= 0 || off(&composer) {
            return FullScan {
                scene: None,
                transient_failure: false,
            };
        }

        let hints: Vec<String> = model_hints(model_hint)
            .into_iter()
            .map(|h| h.to_lowercase())
            .collect();
        let sub = composer.FindAll(TreeScope_Descendants, &condition).ok();
        let mut controls: Vec<(IUIAutomationElement, Rect)> = Vec::new();
        let mut model: Option<(i32, IUIAutomationElement, Rect)> = None;
        let mut rings: Vec<(IUIAutomationElement, Rect)> = Vec::new();
        if let Some(sub) = sub {
            for i in 0..sub.Length().unwrap_or(0) {
                let Ok(e) = sub.GetElement(i) else { continue };
                if off(&e) {
                    continue;
                }
                let Some(r) = rect(&e) else { continue };
                if r.width() <= 0 || r.height() <= 0 {
                    continue;
                }
                if r.right < composer_rect.left
                    || r.left > composer_rect.right
                    || r.bottom < composer_rect.top
                    || r.top > composer_rect.bottom
                {
                    continue;
                }
                let t = ctype(&e);
                if interactive(t)
                    && r.left >= composer_rect.left
                    && r.right <= composer_rect.right
                    && r.top >= composer_rect.top
                    && r.bottom <= composer_rect.bottom
                {
                    controls.push((e.clone(), r));
                }
                if t == UIA_ProgressBarControlTypeId.0 {
                    rings.push((e, r));
                    continue;
                }
                if (r.top as f64) < composer_rect.top as f64 + composer_rect.height() as f64 * 0.42
                {
                    continue;
                }
                let (cl, ai) = lower_meta(&e);
                let n = name(&e).to_lowercase();
                let class_match = cl.contains("modelpicker") || ai.contains("modelpicker");
                let name_match = hints.iter().any(|h| n.contains(h.as_str()));
                if !class_match && !name_match && !interactive(t) {
                    continue;
                }
                let mut node = e.clone();
                for _ in 0..=4 {
                    if node.as_raw().is_null() {
                        break;
                    }
                    let Some(b) = rect(&node) else { break };
                    if off(&node)
                        || b.width() < 28
                        || b.height() < 18
                        || b.height() > 68
                        || b.width() > (680.min(composer_rect.width() * 82 / 100))
                    {
                        break;
                    }
                    let (cc, ca) = lower_meta(&node);
                    let cn = name(&node).to_lowercase();
                    let ct = ctype(&node);
                    let cand_class = cc.contains("modelpicker") || ca.contains("modelpicker");
                    let cand_name = hints.iter().any(|h| cn.contains(h.as_str()));
                    if (cand_class || cand_name)
                        && (cand_class
                            || ct == UIA_ButtonControlTypeId.0
                            || ct == UIA_ComboBoxControlTypeId.0
                            || ct == UIA_MenuItemControlTypeId.0
                            || ct == UIA_CustomControlTypeId.0)
                    {
                        let score = (if cand_class { 600 } else { 0 })
                            + (if ct == UIA_ButtonControlTypeId.0
                                || ct == UIA_ComboBoxControlTypeId.0
                            {
                                240
                            } else {
                                0
                            })
                            + (if cand_name { 160 } else { 0 })
                            + b.height();
                        if model.as_ref().map(|m| score > m.0).unwrap_or(true) {
                            model = Some((score, node.clone(), b));
                        }
                    }
                    match walker.GetParentElement(&node) {
                        Ok(p) if !p.as_raw().is_null() => node = p,
                        _ => break,
                    }
                }
            }
        }
        let Some((_, model_el, model_rect)) = model else {
            return FullScan {
                scene: None,
                transient_failure: false,
            };
        };

        // Context ring on the same row immediately left of the model selector.
        let mut ring: Option<(IUIAutomationElement, Rect)> = None;
        let (min_px, max_px, max_gap) = (
            (6.0 * scale).round() as i32,
            (36.0 * scale).round() as i32,
            (32.0 * scale).round() as i32,
        );
        for (e, c) in rings {
            let same_row = c.top < model_rect.bottom && c.bottom > model_rect.top;
            let gap = model_rect.left - c.right;
            if !same_row
                || c.left >= model_rect.left
                || gap < -2
                || gap > max_gap
                || c.width() < min_px.min(max_px)
                || c.width() > max_px
                || c.height() < min_px.min(max_px)
                || c.height() > max_px
            {
                continue;
            }
            if ring.as_ref().map(|r| c.right > r.1.right).unwrap_or(true) {
                ring = Some((e, c));
            }
        }

        let focused = uia.GetFocusedElement();
        let focus_ok = focused.is_ok();
        let mut selected_file_tab = false;
        let mut focus_document = false;
        let mut documents: Vec<(IUIAutomationElement, Rect)> = Vec::new();
        let focused_pid_ok = focused
            .as_ref()
            .ok()
            .and_then(|f| f.CurrentProcessId().ok())
            .map(|pid| pid == host_pid(host) as i32)
            .unwrap_or(false);

        for i in 0..all.Length().unwrap_or(0) {
            let Ok(e) = all.GetElement(i) else { continue };
            if off(&e) {
                continue;
            }
            if selected_reading_tab(&walker, &e) {
                selected_file_tab = true;
            }
            let (cl, ai) = lower_meta(&e);
            let t = ctype(&e);
            let Some(r) = rect(&e) else { continue };
            if r.width() <= 0 || r.height() <= 0 {
                continue;
            }
            let reading = t == UIA_DocumentControlTypeId.0
                || reading_token(&cl, &ai)
                || (t == UIA_EditControlTypeId.0
                    && contains_any(&cl, &["monaco", "cm-editor", "code", "diff"]));
            if !is_document_candidate(reading, &r, &host_rect, &composer_rect, &model_rect, scale, || {
                within(uia, &walker, &e, &composer)
            }) {
                continue;
            }
            documents.push((e, r));
        }
        documents.sort_by_key(|(_, r)| -r.area());
        let mut compact_documents: Vec<(IUIAutomationElement, Rect)> = Vec::new();
        for (e, r) in documents {
            if compact_documents.iter().any(|(_, kept)| kept.contains(&r)) {
                continue;
            }
            compact_documents.push((e, r));
            if compact_documents.len() == 32 {
                break;
            }
        }
        documents = compact_documents;

        if focus_ok && focused_pid_ok {
            focus_document =
                focus_in_reading_surface(uia, &walker, focused.as_ref().unwrap(), &composer);
        }

        let surface = if selected_file_tab || focus_document || !documents.is_empty() {
            Surface::Document
        } else {
            // A visible composer with no reading surface or selected file tab is the chat workspace.
            // Foreground, minimize and transient-input policy is enforced separately by the worker.
            Surface::Chat
        };

        let mut scene = Scene {
            host,
            host_rect,
            composer_el: composer.clone(),
            composer: composer_rect,
            model_el,
            model: model_rect,
            ring_el: ring.as_ref().map(|r| r.0.clone()),
            ring: ring.as_ref().map(|r| r.1),
            controls,
            documents,
            surface,
            scale,
        };

        // Final point validation uses the candidate rectangle. When the overlay is already visible,
        // hits in this process are ignored and the structural intersection checks remain authoritative.
        if validate_hit && scene.surface == Surface::Chat {
            let p = place(&scene.geometry(), scene.scale);
            if p.visible {
                let candidate = Rect {
                    left: p.x,
                    top: p.y,
                    right: p.x + p.width,
                    bottom: p.y + p.height,
                };
                if !probe_rect_hit(uia, &walker, &scene.composer_el, &candidate) {
                    scene.surface = Surface::Unknown;
                }
            }
        }

        FullScan {
            scene: Some(scene),
            transient_failure: !focus_ok,
        }
    }
}

fn host_pid(host: RawHwnd) -> u32 {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(host, &mut pid);
        pid
    }
}

fn probe_text(host: RawHwnd, p: &Placement, g: Option<&Geometry>, foreground: bool) -> String {
    let leaf = exe_name(host_pid(host));
    let mut r: RawRect = unsafe { std::mem::zeroed() };
    unsafe {
        GetWindowRect(host, &mut r);
    }
    let mut s = format!(
        "window={}x{} scale={:.2} foreground={} exe={}\n",
        r.right - r.left,
        r.bottom - r.top,
        dpi_scale(host),
        foreground,
        leaf
    );
    match g {
        Some(g) => {
            let _ = writeln!(
                s,
                "surface={} documents={} host={},{},{},{} composer={},{},{},{} model={},{},{},{} ring={} controls={} safe=composer",
                g.surface.as_str(),
                g.documents.len(),
                g.host.left,
                g.host.top,
                g.host.right,
                g.host.bottom,
                g.composer.left,
                g.composer.top,
                g.composer.right,
                g.composer.bottom,
                g.model.left,
                g.model.top,
                g.model.right,
                g.model.bottom,
                g.ring
                    .map(|r| format!("{},{},{},{}", r.left, r.top, r.right, r.bottom))
                    .unwrap_or_else(|| "none".into()),
                g.controls.len()
            );
        }
        None => s.push_str("surface=unknown composer=none\n"),
    }
    let _ = writeln!(
        s,
        "placement x={} y={} w={} h={} visible={} doc={} reason={} align_right={}",
        p.x,
        p.y,
        p.width,
        p.height,
        p.visible,
        p.doc,
        p.reason.as_str(),
        p.align_right
    );
    s
}

pub fn write_probe(path: &str, hint: String) {
    unsafe {
        init_dpi_awareness();
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let uia: IUIAutomation =
            match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
                Ok(x) => x,
                Err(_) => {
                    let _ = std::fs::write(path, "uia unavailable\n");
                    return;
                }
            };
        let Some(host) = find_codex_window() else {
            let _ = std::fs::write(path, "codex window not found\n");
            return;
        };
        let foreground = foreground_relation(host) == Foreground::Codex;
        let scan = full_scan(&uia, host, &hint, foreground);
        let geometry = scan.scene.as_ref().map(|s| s.geometry());
        let placement = scan
            .scene
            .as_ref()
            .map(|s| place(&s.geometry(), s.scale))
            .unwrap_or_default();
        let mut text = probe_text(host, &placement, geometry.as_ref(), foreground);
        if !foreground {
            text.push_str("note: Codex is not the foreground window\n");
        }
        if scan.transient_failure {
            text.push_str("query=transient-failure\n");
        }
        let _ = std::fs::write(path, text);
    }
}

fn sanitized_flags(ct: i32, class_name: &str, auto_id: &str) -> String {
    let mut flags = Vec::new();
    if class_name
        .to_lowercase()
        .split(' ')
        .any(|t| t == "prosemirror")
    {
        flags.push("composer-editor");
    }
    if class_name == "ComposerLayoutBody" || class_name.starts_with("ComposerLayoutBody-") {
        flags.push("composer-layout");
    }
    if token_text(class_name, auto_id).contains("modelpicker") {
        flags.push("modelpicker");
    }
    if reading_token(class_name, auto_id) {
        flags.push("reading-candidate");
    }
    match ct {
        x if x == UIA_EditControlTypeId.0 => flags.push("edit"),
        x if x == UIA_DocumentControlTypeId.0 => flags.push("document"),
        x if x == UIA_TabItemControlTypeId.0 => flags.push("tab-item"),
        x if x == UIA_ProgressBarControlTypeId.0 => flags.push("progress"),
        x if x == UIA_ButtonControlTypeId.0 => flags.push("button"),
        x if x == UIA_ComboBoxControlTypeId.0 => flags.push("combo"),
        x if x == UIA_PaneControlTypeId.0 => flags.push("pane"),
        x if x == UIA_GroupControlTypeId.0 => flags.push("group"),
        x if x == UIA_TextControlTypeId.0 => flags.push("text"),
        x if x == UIA_ImageControlTypeId.0 => flags.push("image"),
        x if x == UIA_CustomControlTypeId.0 => flags.push("custom"),
        _ => {}
    }
    if flags.is_empty() {
        "other".into()
    } else {
        flags.join(",")
    }
}

fn walk_diagnostic(
    uia: &IUIAutomation,
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    node: &IUIAutomationElement,
    parent: usize,
    depth: usize,
    next_id: &mut usize,
    count: &mut usize,
    out: &mut String,
) {
    if *count >= 1600 || depth > 24 {
        return;
    }
    let id = *next_id;
    *next_id += 1;
    *count += 1;
    let cl = class(node);
    let ai = automation_id(node);
    let ct = ctype(node);
    let flags = sanitized_flags(ct, &cl, &ai);
    let r = rect(node).unwrap_or(Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    });
    let selected = if ct == UIA_TabItemControlTypeId.0 {
        unsafe {
            node.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                UIA_SelectionItemPatternId,
            )
            .and_then(|p| p.CurrentIsSelected())
            .map(|b| b.as_bool())
            .unwrap_or(false)
        }
    } else {
        false
    };
    let _ = writeln!(
        out,
        "node id={} parent={} depth={} role={} flags={} rect={},{},{},{} offscreen={} selected={}",
        id,
        parent,
        depth,
        ct,
        flags,
        r.left,
        r.top,
        r.right,
        r.bottom,
        off(node),
        selected
    );
    let Ok(mut child) = (unsafe { walker.GetFirstChildElement(node) }) else {
        return;
    };
    while !child.as_raw().is_null() {
        walk_diagnostic(uia, walker, &child, id, depth + 1, next_id, count, out);
        match unsafe { walker.GetNextSiblingElement(&child) } {
            Ok(next) if !next.as_raw().is_null() => child = next,
            _ => break,
        }
    }
}

pub fn write_diagnostic(path: &str, hint: String) {
    unsafe {
        init_dpi_awareness();
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let uia: IUIAutomation =
            match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
                Ok(x) => x,
                Err(_) => {
                    let _ = std::fs::write(path, "uia unavailable\n");
                    return;
                }
            };
        let Some(host) = find_codex_window() else {
            let _ = std::fs::write(path, "codex window not found\n");
            return;
        };
        let scan = full_scan(&uia, host, &hint, false);
        let placement = scan
            .scene
            .as_ref()
            .map(|s| place(&s.geometry(), s.scale))
            .unwrap_or_default();
        let geometry = scan.scene.as_ref().map(|s| s.geometry());
        let mut out = probe_text(
            host,
            &placement,
            geometry.as_ref(),
            foreground_relation(host) == Foreground::Codex,
        );
        out.push_str("diagnostic=anonymous-structure-only\n");
        let Ok(root) = uia.ElementFromHandle(HWND(host as *mut core::ffi::c_void)) else {
            out.push_str("root=unavailable\n");
            let _ = std::fs::write(path, out);
            return;
        };
        let Ok(walker) = uia.ControlViewWalker() else {
            out.push_str("walker=unavailable\n");
            let _ = std::fs::write(path, out);
            return;
        };
        let mut next_id = 1usize;
        let mut count = 0usize;
        walk_diagnostic(
            &uia,
            &walker,
            &root,
            0,
            0,
            &mut next_id,
            &mut count,
            &mut out,
        );
        let _ = std::fs::write(path, out);
    }
}

static WINEVENT_EVENT: AtomicUsize = AtomicUsize::new(0);
static WINEVENT_GENERATION: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn winevent_callback(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: RawHwnd,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    WINEVENT_GENERATION.fetch_add(1, Ordering::Release);
    let event = WINEVENT_EVENT.load(Ordering::Acquire) as HANDLE;
    if !event.is_null() {
        SetEvent(event);
    }
}

fn install_host_hooks(pid: u32) -> Vec<HWINEVENTHOOK> {
    let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    let ranges = [
        (EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_FOCUS, EVENT_OBJECT_FOCUS),
        (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
    ];
    ranges
        .into_iter()
        .filter_map(|(min, max)| unsafe {
            let hook = SetWinEventHook(
                min,
                max,
                null_mut(),
                Some(winevent_callback),
                pid,
                0,
                flags,
            );
            (!hook.is_null()).then_some(hook)
        })
        .collect()
}

fn pump_messages() {
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
        unsafe {
            DispatchMessageW(&msg);
        }
    }
}

pub fn run(tx: Arc<Mutex<Placement>>, wake: impl Fn() + Send + 'static, hint: String) {
    thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let uia: IUIAutomation =
            match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
                Ok(x) => x,
                Err(_) => return,
            };
        let event_handle = CreateEventW(null_mut(), 0, 0, null_mut());
        if event_handle.is_null() {
            return;
        }
        WINEVENT_EVENT.store(event_handle as usize, Ordering::Release);
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let _foreground_hook = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            null_mut(),
            Some(winevent_callback),
            0,
            0,
            flags,
        );

        let mut host: RawHwnd = null_mut();
        let mut host_hooks: Vec<HWINEVENTHOOK> = Vec::new();
        let mut scene: Option<Scene> = None;
        let mut last_good: Option<(Placement, Instant)> = None;
        let mut last_check = Instant::now();
        let mut last_full_scan = Instant::now() - Duration::from_secs(60);
        let mut full_delay = Duration::ZERO;
        let mut force_full = true;

        loop {
            if host.is_null() || IsWindow(host) == 0 || !is_codex_window(host) {
                for hook in host_hooks.drain(..) {
                    let _ = UnhookWinEvent(hook);
                }
                host = find_codex_window().unwrap_or(null_mut());
                scene = None;
                force_full = true;
                if !host.is_null() {
                    host_hooks = install_host_hooks(host_pid(host));
                }
            }

            if WaitForSingleObject(event_handle, 0) == WAIT_OBJECT_0 {
                ResetEvent(event_handle);
                thread::sleep(EVENT_COALESCE);
                force_full = true;
            }

            let full_ready = force_full && last_full_scan.elapsed() >= full_delay;
            let due = last_check.elapsed() >= FALLBACK_REFRESH || full_ready;
            if !due {
                let wait_ms = (if force_full {
                    full_delay.saturating_sub(last_full_scan.elapsed())
                } else {
                    FALLBACK_REFRESH.saturating_sub(last_check.elapsed().min(FALLBACK_REFRESH))
                }).as_millis().max(1) as u32;
                let handles = [event_handle];
                let result = MsgWaitForMultipleObjects(
                    1,
                    handles.as_ptr(),
                    0,
                    wait_ms,
                    QS_ALLINPUT,
                );
                if result == WAIT_OBJECT_0 {
                    ResetEvent(event_handle);
                    thread::sleep(EVENT_COALESCE);
                    force_full = true;
                } else if result == WAIT_OBJECT_0 + 1 {
                    pump_messages();
                    if WaitForSingleObject(event_handle, 0) == WAIT_OBJECT_0 {
                        ResetEvent(event_handle);
                        thread::sleep(EVENT_COALESCE);
                        force_full = true;
                    }
                }
                continue;
            }

            let relation = foreground_relation(host);
            let mut placement = Placement::default();
            if !host.is_null() && relation != Foreground::OtherApplication {
                if relation == Foreground::TransientInput {
                    if let Some((p, at)) = &last_good {
                        if at.elapsed() <= TRANSIENT_GRACE {
                            placement = p.clone();
                        }
                    }
                } else if force_full || scene.is_none() {
                    let query_generation = WINEVENT_GENERATION.load(Ordering::Acquire);
                    let scan = full_scan(&uia, host, &hint, true);
                    let stale=query_generation != WINEVENT_GENERATION.load(Ordering::Acquire);
                    last_full_scan = Instant::now();
                    if stale {
                        full_delay = if full_delay.is_zero() { Duration::from_millis(250) } else { (full_delay * 2).min(FALLBACK_REFRESH) };
                    } else {
                        full_delay = Duration::ZERO;
                    }
                    if scan.transient_failure {
                        if let Some((p, at)) = &last_good {
                            if at.elapsed() <= TRANSIENT_GRACE {
                                placement = p.clone();
                            }
                        }
                    } else if let Some(mut next) = scan.scene {
                        placement = place(&next.geometry(), next.scale);
                        if placement.visible {
                            last_good = Some((placement.clone(), Instant::now()));
                        } else if placement.reason == PlaceReason::DocumentSurface {
                            last_good = None;
                        }
                        next.scale = dpi_scale(host);
                        scene = Some(next);
                    } else {
                        last_good = None;
                        scene = None;
                    }
                    force_full = stale;
                } else if let Some(cached) = scene.as_mut() {
                    if cached.refresh() {
                        placement = place(&cached.geometry(), cached.scale);
                        if placement.visible {
                            last_good = Some((placement.clone(), Instant::now()));
                        }
                    } else {
                        scene = None;
                        force_full = true;
                    }
                }
            }

            last_check = Instant::now();

            {
                let mut current = tx.lock().unwrap();
                if *current != placement {
                    *current = placement;
                    drop(current);
                    wake();
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(l: i32, t: i32, r: i32, b: i32) -> Rect {
        Rect {
            left: l,
            top: t,
            right: r,
            bottom: b,
        }
    }

    fn sample(surface: Surface) -> Geometry {
        Geometry {
            host: r(0, 0, 2560, 1600),
            composer: r(1120, 1346, 2224, 1493),
            model: r(1929, 1439, 2158, 1481),
            ring: None,
            controls: vec![
                r(1132, 1439, 1174, 1481),
                r(1174, 1439, 1278, 1481),
                r(1929, 1439, 2158, 1481),
                r(2170, 1439, 2212, 1481),
            ],
            documents: vec![],
            surface,
        }
    }

    #[test]
    fn uses_left_space_when_it_is_wider() {
        let p = place(&sample(Surface::Chat), 1.5);
        assert!(p.visible && !p.doc);
        assert!(p.align_right);
        assert!(!p.background_points.is_empty());
        assert!(p.background_points.iter().all(|(x,y)|*x>=1120 && *x<=2224 && *y>=1346 && *y<=1493));
        assert_eq!((p.x, p.y, p.width, p.height), (1375, 1438, 504, 45));
    }

    #[test]
    fn falls_back_to_the_right_when_the_left_is_crowded() {
        let mut g = sample(Surface::Chat);
        g.model = r(1190, 1439, 1420, 1481);
        g.controls = vec![
            r(1125, 1439, 1160, 1481),
            r(1190, 1439, 1420, 1481),
            r(2170, 1439, 2212, 1481),
        ];
        let p = place(&g, 1.5);
        assert!(p.visible);
        assert!(!p.align_right);
        assert_eq!((p.x, p.width), (1426, 504));
    }

    #[test]
    fn ring_rectangle_moves_the_left_edge() {
        let mut g = sample(Surface::Chat);
        g.ring = Some(r(1880, 1439, 1908, 1481));
        let p = place(&g, 1.5);
        assert_eq!(p.x + p.width, 1880 - 14);
    }

    #[test]
    fn document_surface_hides_a_visible_background_composer() {
        let p = place(&sample(Surface::Document), 1.5);
        assert!(!p.visible && p.doc);
        assert_eq!(p.reason, PlaceReason::DocumentSurface);
    }

    #[test]
    fn document_rectangle_forces_another_safe_side() {
        let mut g = sample(Surface::Chat);
        g.documents = vec![r(1300, 1300, 1800, 1550)];
        let p = place(&g, 1.5);
        assert!(!p.visible || p.x >= 1800);
    }

    #[test]
    fn document_rectangle_can_force_hidden() {
        let mut g = sample(Surface::Chat);
        g.model = r(1131, 1439, 2213, 1481);
        g.documents = vec![r(1110, 1300, 2230, 1550)];
        let p = place(&g, 1.5);
        assert!(!p.visible);
    }

    #[test]
    fn plan_mode_control_is_never_covered() {
        let mut g = sample(Surface::Chat);
        let plan = r(1700, 1435, 1820, 1485);
        g.controls.push(plan);
        let p = place(&g, 1.5);
        assert!(p.visible);
        assert!(p.x >= plan.right);
    }

    #[test]
    fn preview_resize_repositions_without_document_state() {
        let mut g = sample(Surface::Chat);
        g.composer = r(1120, 1088, 2224, 1235);
        g.model = r(1929, 1181, 2158, 1223);
        let p = place(&g, 1.5);
        assert!(p.visible);
        assert_eq!(p.y + p.height / 2, g.model.center_y());
    }

    #[test]
    fn expanded_composer_editor_is_not_classified_as_a_document_candidate() {
        let host = r(0, 0, 2560, 1600);
        let composer = r(700, 900, 1850, 1490);
        let model = r(1550, 1425, 1770, 1467);
        let editor = r(740, 940, 1810, 1380);
        let reading = reading_token("ProseMirror Editor", "");
        assert!(reading);
        assert!(!is_document_candidate(
            reading,
            &editor,
            &host,
            &composer,
            &model,
            1.5,
            || false,
        ));

        let overflowing_editor = r(680, 880, 1900, 1500);
        assert!(!is_document_candidate(
            reading,
            &overflowing_editor,
            &host,
            &composer,
            &model,
            1.5,
            || true,
        ));

        let preview = r(120, 120, 700, 1450);
        assert!(is_document_candidate(
            reading_token("file-preview", ""),
            &preview,
            &host,
            &composer,
            &model,
            1.5,
            || false,
        ));
        assert!(!is_document_candidate(
            false,
            &preview,
            &host,
            &composer,
            &model,
            1.5,
            || panic!("non-reading elements must not query UIA ancestry"),
        ));
    }

    #[test]
    fn unknown_surface_hides() {
        let p = place(&sample(Surface::Unknown), 1.5);
        assert_eq!(p.reason, PlaceReason::UnknownSurface);
        assert!(!p.visible);
    }

    #[test]
    fn hints_cover_model_names() {
        assert!(model_hints("deepseek-flash")
            .iter()
            .any(|h| h.eq_ignore_ascii_case("deepseek")));
        assert!(model_hints("gpt-6.2-sol")
            .iter()
            .any(|h| h.to_lowercase() == "gpt"));
        assert!(!model_hints("").is_empty());
    }

    #[test]
    fn diagnostic_flags_do_not_emit_element_names() {
        let flags = sanitized_flags(
            UIA_TabItemControlTypeId.0,
            "file-tab confidential-name",
            "secret.md",
        );
        assert!(flags.contains("reading-candidate"));
        assert!(!flags.contains("confidential"));
        assert!(!flags.contains("secret"));
    }
}
