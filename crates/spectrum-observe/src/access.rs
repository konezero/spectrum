//! Accessibility values: what the observed window says is under the pointer, read
//! through Windows UI Automation. See docs/phase2-canvas-design.md, "Observation and
//! privacy".
//!
//! Only the designated window is read: the element under the pointer (nothing when
//! another window covers it there), or its tree of elements for a harness. A password
//! field is reported as one, and its value is
//! never read. Strings are cut to a bounded length. The values are untrusted text from
//! the application and are masked like any other text before they are sent.
//!
//! Linux (AT-SPI) is not supported yet; there the note simply has no such line.

use crate::mask;
use spectrum_contracts::{ErrorKind, SpectrumError};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const WORKER_LIMIT_ERROR: &str = "accessibility worker limit reached";
/// Maximum nodes read in one accessibility-tree observation. This also bounds the
/// maximum response-page offset exposed by `values::elements_json`.
pub const MAX_TREE_NODES: usize = 2000;

/// Non-blocking completion state for an accessibility worker that may outlive its
/// caller's bounded wait. It does not own or join the worker thread.
#[derive(Clone)]
pub struct WorkerCompletion(Arc<AtomicBool>);

impl WorkerCompletion {
    fn new(finished: bool) -> Self {
        Self(Arc::new(AtomicBool::new(finished)))
    }

    /// Whether the worker has stopped using the observed window.
    pub fn is_finished(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    #[cfg(windows)]
    fn mark_finished(&self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Preserve a temporary accessibility or OCR worker shortage as `busy` at API boundaries.
pub fn platform_error(detail: String) -> SpectrumError {
    let kind = if detail == WORKER_LIMIT_ERROR
        || detail.starts_with("no answer within ")
        || detail.starts_with(crate::ocr::OCR_WORKER_LIMIT_ERROR)
    {
        ErrorKind::Busy
    } else {
        ErrorKind::Unsupported
    };
    SpectrumError::new(kind, detail)
}

/// The element under the pointer and the elements that contain it, innermost first.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Element {
    /// The control type as the platform names it for people ("button", "edit").
    pub kind: String,
    pub name: String,
    /// The application's own identifier for it.
    pub id: String,
    /// The value, when the element has one. Never read for a password field.
    pub value: Option<String>,
    pub password: bool,
    /// Bounds in screen pixels: x, y, width, height.
    pub bounds: Option<(i32, i32, i32, i32)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UnderPointer {
    pub element: Element,
    /// Up to a few containing elements, innermost first, below the window itself.
    pub ancestors: Vec<Element>,
}

/// One element of a window's tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// The control type, in the same English words on every system language.
    pub kind: &'static str,
    pub name: String,
    /// The application's own identifier for it (an HTML id in a web view).
    pub id: String,
    /// Never read for a password field.
    pub value: Option<String>,
    pub password: bool,
    /// Whether the element is enabled. `None` when the provider could not read it.
    pub enabled: Option<bool>,
    /// Whether the provider reports the element outside the visible window area.
    /// `None` when the property could not be read.
    pub offscreen: Option<bool>,
    /// Whether it is the selected one (a tab, a list item, a radio button). The outer
    /// `None` means unsupported; `Some(None)` means the state could not be read.
    pub selected: Option<Option<bool>>,
    /// Whether what it opens is shown. The outer `None` means unsupported;
    /// `Some(None)` means the state could not be read.
    pub expanded: Option<Option<State>>,
    /// A check box or a toggle button (a pressed button in a web view). The outer
    /// `None` means unsupported; `Some(None)` means the state could not be read.
    pub checked: Option<Option<State>>,
    /// Steps below the window, which is 0.
    pub depth: u32,
    /// The direct parent in this tree snapshot, if the traversal observed one.
    /// This index is local to the current `Tree::nodes` vector and is not a stable ID.
    pub parent_index: Option<usize>,
    /// Bounds in screen pixels: x, y, width, height.
    pub bounds: Option<(i32, i32, i32, i32)>,
}

/// A state that can also be in between: partly expanded, a mixed check box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Off,
    On,
    Mixed,
}

/// UI Automation's expand-collapse state: collapsed, expanded, partly, or a leaf that
/// opens nothing.
#[cfg_attr(not(windows), allow(dead_code))]
fn expand_state(id: i32) -> Option<State> {
    match id {
        0 => Some(State::Off),
        1 => Some(State::On),
        2 => Some(State::Mixed),
        _ => None,
    }
}

/// UI Automation's toggle state: off, on, or indeterminate.
#[cfg_attr(not(windows), allow(dead_code))]
fn toggle_state(id: i32) -> Option<State> {
    match id {
        0 => Some(State::Off),
        1 => Some(State::On),
        2 => Some(State::Mixed),
        _ => None,
    }
}

/// A window's elements, parents before children.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tree {
    pub nodes: Vec<Node>,
    /// False when a limit, navigation failure, or required property failure leaves gaps.
    pub complete: bool,
}

/// The name of a UI Automation control type id.
#[cfg_attr(not(windows), allow(dead_code))]
fn control_type(id: i32) -> &'static str {
    const NAMES: [&str; 41] = [
        "button",
        "calendar",
        "checkbox",
        "combobox",
        "edit",
        "hyperlink",
        "image",
        "listitem",
        "list",
        "menu",
        "menubar",
        "menuitem",
        "progressbar",
        "radiobutton",
        "scrollbar",
        "slider",
        "spinner",
        "statusbar",
        "tab",
        "tabitem",
        "text",
        "toolbar",
        "tooltip",
        "tree",
        "treeitem",
        "custom",
        "group",
        "thumb",
        "datagrid",
        "dataitem",
        "document",
        "splitbutton",
        "window",
        "pane",
        "header",
        "headeritem",
        "table",
        "titlebar",
        "separator",
        "semanticzoom",
        "appbar",
    ];
    id.checked_sub(50000)
        .and_then(|offset| usize::try_from(offset).ok())
        .and_then(|i| NAMES.get(i).copied())
        .unwrap_or("unknown")
}

#[cfg(any(windows, test))]
fn screen_bounds(left: i32, top: i32, right: i32, bottom: i32) -> Option<(i32, i32, i32, i32)> {
    Some((
        left,
        top,
        right.checked_sub(left)?,
        bottom.checked_sub(top)?,
    ))
}

/// An input field of a window, as far as painting it over needs to know it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub kind: &'static str,
    pub name: String,
    pub id: String,
    /// True also when the element does not say whether it is one.
    pub password: bool,
    /// Out of sight (scrolled or moved away); true also when the element does not say.
    pub offscreen: bool,
    /// Bounds in screen pixels: x, y, width, height.
    pub bounds: Option<(i32, i32, i32, i32)>,
}

// Missing metadata must not look like a successfully read, unlabelled input.
#[cfg(any(windows, test))]
fn required_field_metadata<E>(
    kind: Result<i32, E>,
    name: Result<String, E>,
    id: Result<String, E>,
) -> Result<(i32, String, String), E> {
    Ok((kind?, name?, id?))
}

#[cfg(any(windows, test))]
fn enabled_state<E>(enabled: Result<bool, E>) -> Option<bool> {
    enabled.ok()
}

#[cfg(any(windows, test))]
fn offscreen_state<E>(value: Result<bool, E>) -> (Option<bool>, bool) {
    let known = value.is_ok();
    (value.ok(), known)
}

#[cfg(any(windows, test))]
const UIA_E_NOTSUPPORTED_HRESULT: i32 = 0x80040204_u32 as i32;

#[cfg(any(windows, test))]
fn pattern_state<T, U>(
    value: Result<T, i32>,
    decode: impl FnOnce(T) -> Option<U>,
) -> Option<Option<U>> {
    match value {
        Ok(value) => Some(decode(value)),
        // UIA explicitly reports unsupported patterns, and `windows` can also
        // translate a successful null pattern interface into an empty error (HRESULT 0).
        Err(0 | UIA_E_NOTSUPPORTED_HRESULT) => None,
        Err(_) => Some(None),
    }
}

#[cfg(any(windows, test))]
fn expand_pattern_state(value: Result<i32, i32>) -> Option<Option<State>> {
    match value {
        // UIA's LeafNode is a valid state meaning there is no expand/collapse value
        // to report; preserve the existing omitted-field behavior.
        Ok(3) => None,
        Ok(value) => pattern_state(Ok(value), expand_state),
        Err(error) => pattern_state(Err(error), expand_state),
    }
}

#[cfg(any(windows, test))]
fn checked_value<E>(
    password: Result<bool, E>,
    label_known: bool,
    read: impl FnOnce() -> Result<Option<String>, E>,
) -> (bool, Option<String>, bool) {
    match password {
        Ok(true) => (true, None, true),
        Ok(false) if label_known => match read() {
            Ok(value) => (false, value, true),
            Err(_) => (false, None, false),
        },
        Ok(false) => (false, None, true),
        Err(_) => (false, None, false),
    }
}

// FindAll selected only password controls or these input types. A result that
// no longer matches may have changed while the accessibility tree was read.
#[cfg(any(windows, test))]
fn field_still_matches_search(kind: &str, password: bool) -> bool {
    password || matches!(kind, "edit" | "combobox")
}

/// Longest name or value kept, in characters.
const MAX_TEXT: usize = 300;
/// Longest string looked through for secrets that a cut would split.
const MAX_READ: usize = 20_000;

/// Cuts a long string, but never through a secret: the note is masked afterwards, and
/// a part of a key would no longer match the rules.
fn cut(s: &str) -> String {
    let s = s.trim();
    let Some((mut end, _)) = s.char_indices().nth(MAX_TEXT) else {
        return s.to_owned();
    };
    let read = s.char_indices().nth(MAX_READ).map_or(s, |(i, _)| &s[..i]);
    let secrets: Vec<(usize, usize)> = mask::mask(read)
        .1
        .iter()
        .flat_map(|m| {
            read.match_indices(m.original.as_str())
                .map(|(at, found)| (at, at + found.len()))
        })
        .collect();
    while let Some(&(_, stop)) = secrets
        .iter()
        .find(|&&(start, stop)| start < end && end < stop)
    {
        end = stop;
    }
    if end == s.len() {
        s.to_owned()
    } else {
        format!("{}…", &s[..end])
    }
}

impl UnderPointer {
    /// The line for the question's note, with bounds in the window's pixels (the
    /// window's top-left corner on the screen is `origin`). With `masking`, the value of
    /// an element that a label marks as secret is left out; the rest of the note is
    /// masked by the caller.
    pub fn describe(&self, origin: (i32, i32), masking: bool) -> String {
        let one = |e: &Element| {
            let mut s = match e.name.as_str() {
                "" => e.kind.clone(),
                name => format!("{} \"{}\"", e.kind, cut(name)),
            };
            if e.password {
                s.push_str(" (a password field; its value is not read)");
            } else if let Some(v) = e.value.as_deref().filter(|v| !v.trim().is_empty()) {
                let labelled =
                    masking && (mask::is_secret_label(&e.name) || mask::is_secret_label(&e.id));
                let value = if labelled {
                    mask::labelled(v.trim())
                } else {
                    cut(v)
                };
                s.push_str(&format!(" with value \"{value}\""));
            }
            s
        };
        let mut line = format!("Under the pointer (accessibility): {}", one(&self.element));
        if let Some((x, y, w, h)) = self.element.bounds {
            line.push_str(&format!(
                " at x={} y={} width={w} height={h}",
                i64::from(x) - i64::from(origin.0),
                i64::from(y) - i64::from(origin.1)
            ));
        }
        line.push('.');
        if !self.ancestors.is_empty() {
            let chain: Vec<String> = self.ancestors.iter().map(one).collect();
            line.push_str(&format!(" Inside: {}.", chain.join(" › ")));
        }
        line
    }
}

/// What the designated window `window` says is at the screen point `(x, y)`, or why
/// nothing was read: the point is over another window, nothing answered in time, or the
/// platform has no support. The reason is for the app's log, not for the model.
pub fn under_pointer(window: u64, x: i32, y: i32) -> Result<UnderPointer, String> {
    platform::under_pointer(window, x, y)
}

/// HRESULTs a field search returns while the window's accessibility tree is being built
/// or changes under the search: `E_FAIL` (also what the search reports when a found
/// field no longer matches it) and `UIA_E_ELEMENTNOTAVAILABLE`. The first search right
/// after a capture attaches can meet a tree that is still loading: Chromium and WebView2
/// build theirs only once a UIA client asks.
#[cfg_attr(not(windows), allow(dead_code))]
const TRANSIENT_FIELD_SEARCH_HRESULTS: [i32; 2] = [0x80004005_u32 as i32, 0x80040201_u32 as i32];
/// Pauses before the second and third search after a transient failure; never more.
#[cfg_attr(not(windows), allow(dead_code))]
const FIELD_SEARCH_RETRY_DELAYS: [std::time::Duration; 2] = [
    std::time::Duration::from_millis(100),
    std::time::Duration::from_millis(250),
];

/// Runs `search` once, and again after each of [`FIELD_SEARCH_RETRY_DELAYS`] while it
/// fails with a [`TRANSIENT_FIELD_SEARCH_HRESULTS`] code: at most three searches. Any
/// other failure returns at once. The error is `(HRESULT, text)`.
#[cfg_attr(not(windows), allow(dead_code))]
fn search_fields_with_retry<T>(
    mut search: impl FnMut() -> Result<T, (i32, String)>,
    mut sleep: impl FnMut(std::time::Duration),
) -> Result<T, String> {
    let mut attempts = 0;
    loop {
        attempts += 1;
        match search() {
            Ok(found) => return Ok(found),
            Err((code, error)) => {
                let transient = TRANSIENT_FIELD_SEARCH_HRESULTS.contains(&code);
                match FIELD_SEARCH_RETRY_DELAYS.get(attempts - 1) {
                    Some(delay) if transient => sleep(*delay),
                    _ if attempts > 1 => {
                        return Err(format!(
                            "the window's fields could not be searched: {error} (after {attempts} searches; the window's accessibility tree may still be loading, so retrying the request can help)"
                        ));
                    }
                    _ => {
                        return Err(format!(
                            "the window's fields could not be searched: {error}"
                        ));
                    }
                }
            }
        }
    }
}

/// The input and password fields of `window`, or why they could not be found.
pub fn input_fields(window: u64) -> Result<Vec<Field>, String> {
    platform::input_fields(window)
}

/// Read input fields with a completion handle for a platform worker that may outlive
/// its bounded response wait. Callers can keep window-lifecycle changes gated until
/// the accessibility worker has stopped using the native window.
pub fn input_fields_tracked(
    window: u64,
    register_worker: impl FnOnce(WorkerCompletion),
) -> Result<Vec<Field>, String> {
    platform::input_fields_tracked(window, register_worker)
}

/// The elements of `window`, or why they could not be read.
pub fn tree(window: u64) -> Result<Tree, String> {
    platform::tree(window)
}

/// Read `window`'s accessibility tree with a bounded response wait. The completion
/// handle is published before the platform worker starts, so callers can gate resource
/// lifecycle changes while this function is waiting for its result.
pub fn tree_tracked(
    window: u64,
    register_worker: impl FnOnce(WorkerCompletion),
) -> Result<Tree, String> {
    platform::tree_tracked(window, register_worker)
}

#[cfg(windows)]
mod platform {
    use super::{Element, Field, Node, Tree, UnderPointer, WORKER_LIMIT_ERROR, control_type};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::System::Variant::{VARIANT, VT_BOOL};
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
        IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationTreeWalker,
        IUIAutomationValuePattern, TreeScope_Subtree, UIA_ComboBoxControlTypeId,
        UIA_ControlTypePropertyId, UIA_EditControlTypeId, UIA_ExpandCollapsePatternId,
        UIA_IsPasswordPropertyId, UIA_IsValuePatternAvailablePropertyId,
        UIA_SelectionItemPatternId, UIA_TogglePatternId, UIA_ValuePatternId,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetWindowTextW, GetWindowThreadProcessId, WindowFromPoint,
    };
    use windows::core::Interface;

    fn strict_variant_bool(value: &VARIANT) -> windows::core::Result<bool> {
        // SAFETY: reading the type tag is valid for every VARIANT, including empty values.
        if unsafe { value.Anonymous.Anonymous.vt } != VT_BOOL {
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                0x80004005u32 as i32,
            )));
        }
        bool::try_from(value)
    }

    // The generated wrapper turns a successful null COM result into an error.
    // Keep the HRESULT separate so a real failure cannot look like the end of a tree.
    fn optional_element(
        call: impl FnOnce(*mut *mut core::ffi::c_void) -> windows::core::HRESULT,
    ) -> windows::core::Result<Option<IUIAutomationElement>> {
        let mut raw = core::ptr::null_mut();
        call(&raw mut raw).ok()?;
        if raw.is_null() {
            Ok(None)
        } else {
            // SAFETY: a successful UI Automation call transfers one interface reference.
            Ok(Some(unsafe { IUIAutomationElement::from_raw(raw) }))
        }
    }

    fn walk_step(
        walker: &IUIAutomationTreeWalker,
        element: &IUIAutomationElement,
        first: bool,
    ) -> windows::core::Result<Option<IUIAutomationElement>> {
        optional_element(|out| {
            // SAFETY: both interfaces are live in this apartment and `out` is writable.
            unsafe {
                let vtable = Interface::vtable(walker);
                let method = if first {
                    vtable.GetFirstChildElement
                } else {
                    vtable.GetNextSiblingElement
                };
                method(walker.as_raw(), element.as_raw(), out)
            }
        })
    }

    fn next_or_incomplete<T, E>(result: Result<Option<T>, E>, complete: &mut bool) -> Option<T> {
        match result {
            Ok(element) => element,
            Err(_) => {
                *complete = false;
                None
            }
        }
    }

    /// Containing elements kept.
    const MAX_ANCESTORS: usize = 4;
    /// Limits of one reading of a window's tree: elements, and time spent.
    const TREE_TIME: Duration = Duration::from_secs(3);
    /// How long an application may take to answer.
    const TIMEOUT: Duration = Duration::from_secs(2);
    const MAX_WORKERS: usize = 4;
    static WORKERS: WorkerLimit = WorkerLimit(AtomicUsize::new(0));

    struct WorkerLimit(AtomicUsize);

    struct WorkerPermit(&'static WorkerLimit);

    impl Drop for WorkerPermit {
        fn drop(&mut self) {
            self.0.0.fetch_sub(1, Ordering::Release);
        }
    }

    impl WorkerLimit {
        fn run<T: Send + 'static>(
            &'static self,
            timeout: Duration,
            work: impl FnOnce() -> Result<T, String> + Send + 'static,
        ) -> Result<T, String> {
            self.run_tracked(timeout, work, |_| {}).0
        }

        fn run_tracked<T: Send + 'static>(
            &'static self,
            timeout: Duration,
            work: impl FnOnce() -> Result<T, String> + Send + 'static,
            register_worker: impl FnOnce(super::WorkerCompletion),
        ) -> (Result<T, String>, super::WorkerCompletion) {
            let completion = super::WorkerCompletion::new(false);
            register_worker(completion.clone());
            if self
                .0
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < MAX_WORKERS).then_some(n + 1)
                })
                .is_err()
            {
                completion.mark_finished();
                return (Err(WORKER_LIMIT_ERROR.to_owned()), completion);
            }
            let permit = WorkerPermit(self);
            let (tx, rx) = mpsc::channel();
            let worker_completion = completion.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("spectrum-accessibility".into())
                .spawn(move || {
                    let completion_guard = CompletionGuard(worker_completion);
                    let _permit = permit;
                    let result = spectrum_horizon::with_physical_screen_coordinates(work)
                        .map_err(str::to_owned)
                        .and_then(|result| result);
                    let _ = tx.send(result);
                    drop(_permit);
                    drop(completion_guard);
                })
            {
                completion.mark_finished();
                return (
                    Err(format!("could not start accessibility worker: {error}")),
                    completion,
                );
            }
            let result = match rx.recv_timeout(timeout) {
                Ok(result) => result,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    Err(format!("no answer within {} s", timeout.as_secs()))
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Err("accessibility worker stopped without an answer".into())
                }
            };
            (result, completion)
        }
    }

    struct CompletionGuard(super::WorkerCompletion);

    impl Drop for CompletionGuard {
        fn drop(&mut self) {
            self.0.mark_finished();
        }
    }

    /// Whether `e` is a password field, and its value. The value is read only when the
    /// element says it is not one.
    fn value_of(e: &IUIAutomationElement, label_known: bool) -> (bool, Option<String>, bool) {
        // SAFETY: COM calls on a live element; failures give no value.
        unsafe {
            super::checked_value(
                e.CurrentIsPassword().map(|b| b.as_bool()),
                label_known,
                || {
                    let available =
                        e.GetCurrentPropertyValue(UIA_IsValuePatternAvailablePropertyId)?;
                    if !strict_variant_bool(&available)? {
                        return Ok(None);
                    }
                    e.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                        .and_then(|p| p.CurrentValue())
                        .map(|value| Some(value.to_string()))
                },
            )
        }
    }

    fn node(e: &IUIAutomationElement, depth: u32) -> (Node, bool) {
        // SAFETY: COM calls on a live element. Failed required metadata marks
        // the tree incomplete and does not authorize returning its value.
        unsafe {
            let kind = e.CurrentControlType().map(|t| t.0);
            let name = e.CurrentName().map(|b| b.to_string());
            let id = e.CurrentAutomationId().map(|b| b.to_string());
            let (offscreen, offscreen_known) =
                super::offscreen_state(e.CurrentIsOffscreen().map(|b| b.as_bool()));
            let enabled = super::enabled_state(e.CurrentIsEnabled().map(|b| b.as_bool()));
            let (password, value, password_known) = value_of(e, name.is_ok() && id.is_ok());
            let complete =
                kind.is_ok() && name.is_ok() && id.is_ok() && offscreen_known && password_known;
            (
                Node {
                    kind: control_type(kind.unwrap_or(0)),
                    name: name.unwrap_or_default(),
                    id: id.unwrap_or_default(),
                    value,
                    password,
                    enabled,
                    offscreen,
                    selected: super::pattern_state(
                        e.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                            UIA_SelectionItemPatternId,
                        )
                        .and_then(|p| p.CurrentIsSelected())
                        .map(|b| b.as_bool())
                        .map_err(|error| error.code().0),
                        Some,
                    ),
                    expanded: super::expand_pattern_state(
                        e.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                            UIA_ExpandCollapsePatternId,
                        )
                        .and_then(|p| p.CurrentExpandCollapseState())
                        .map(|s| s.0)
                        .map_err(|error| error.code().0),
                    ),
                    checked: super::pattern_state(
                        e.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                            .and_then(|p| p.CurrentToggleState())
                            .map(|s| s.0)
                            .map_err(|error| error.code().0),
                        super::toggle_state,
                    ),
                    depth,
                    parent_index: None,
                    bounds: e
                        .CurrentBoundingRectangle()
                        .ok()
                        .and_then(|r| super::screen_bounds(r.left, r.top, r.right, r.bottom))
                        .filter(|b| b.2 > 0 && b.3 > 0),
                },
                complete,
            )
        }
    }

    fn walk(window: u64) -> Result<Tree, String> {
        let designated = HWND(window as usize as *mut core::ffi::c_void);
        let until = Instant::now() + TREE_TIME;
        // SAFETY: COM is initialised for this thread here and released before it
        // returns, after every interface made inside the closure is dropped.
        unsafe {
            let init = CoInitializeEx(None, COINIT_MULTITHREADED);
            let result = (|| {
                let uia: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                        .map_err(|e| format!("UI Automation is unavailable: {e}"))?;
                let root = uia
                    .ElementFromHandle(designated)
                    .map_err(|e| format!("the window cannot be read: {e}"))?;
                let walker = uia
                    .ControlViewWalker()
                    .map_err(|e| format!("no tree walker: {e}"))?;
                let mut tree = Tree {
                    nodes: Vec::new(),
                    complete: true,
                };
                let mut stack = vec![(root, 0u32, None)];
                while let Some((e, depth, parent_index)) = stack.pop() {
                    if tree.nodes.len() == super::MAX_TREE_NODES || Instant::now() >= until {
                        tree.complete = false;
                        break;
                    }
                    let tree_index = tree.nodes.len();
                    let (mut observed, complete) = node(&e, depth);
                    observed.parent_index = parent_index;
                    tree.complete &= complete;
                    tree.nodes.push(observed);
                    let mut children = Vec::new();
                    let mut child =
                        next_or_incomplete(walk_step(&walker, &e, true), &mut tree.complete);
                    while let Some(c) = child {
                        if children.len() == super::MAX_TREE_NODES || Instant::now() >= until {
                            tree.complete = false;
                            break;
                        }
                        child =
                            next_or_incomplete(walk_step(&walker, &c, false), &mut tree.complete);
                        children.push((c, depth + 1, Some(tree_index)));
                    }
                    stack.extend(children.into_iter().rev());
                }
                Ok(tree)
            })();
            if init.is_ok() {
                CoUninitialize();
            }
            result
        }
    }

    pub fn tree(window: u64) -> Result<Tree, String> {
        tree_tracked(window, |_| {})
    }

    pub fn tree_tracked(
        window: u64,
        register_worker: impl FnOnce(super::WorkerCompletion),
    ) -> Result<Tree, String> {
        // On its own thread, so an application that does not answer cannot hold the
        // request for longer than the walk's own limit and a margin.
        WORKERS
            .run_tracked(TREE_TIME + TIMEOUT, move || walk(window), register_worker)
            .0
    }

    fn element(e: &IUIAutomationElement) -> Element {
        // SAFETY: COM calls on a live element; failures become empty values.
        unsafe {
            let name = e.CurrentName().map(|b| b.to_string());
            let id = e.CurrentAutomationId().map(|b| b.to_string());
            let (password, value, _) = value_of(e, name.is_ok() && id.is_ok());
            Element {
                kind: e
                    .CurrentLocalizedControlType()
                    .map(|b| b.to_string())
                    .unwrap_or_default(),
                name: name.unwrap_or_default(),
                id: id.unwrap_or_default(),
                value,
                password,
                bounds: e
                    .CurrentBoundingRectangle()
                    .ok()
                    .and_then(|r| super::screen_bounds(r.left, r.top, r.right, r.bottom)),
            }
        }
    }

    fn read(window: u64, x: i32, y: i32) -> Result<UnderPointer, String> {
        let point = POINT { x, y };
        let designated = HWND(window as usize as *mut core::ffi::c_void);
        // SAFETY: plain window queries; COM is initialised for this thread below and
        // released before it returns.
        unsafe {
            // Only the designated window: not one that covers it at this point.
            let at = WindowFromPoint(point);
            let root = GetAncestor(at, GA_ROOT);
            if at.is_invalid() || root != designated {
                let mut title = [0u16; 256];
                let len = GetWindowTextW(root, &mut title).max(0) as usize;
                let mut pid = 0u32;
                GetWindowThreadProcessId(root, Some(&mut pid));
                let own = if pid == std::process::id() {
                    ", this app's own"
                } else {
                    ""
                };
                return Err(format!(
                    "the point ({x}, {y}) is over another window, \"{}\" ({:?}{own}), not the designated one ({:?})",
                    String::from_utf16_lossy(&title[..len]),
                    root.0,
                    designated.0
                ));
            }
            let init = CoInitializeEx(None, COINIT_MULTITHREADED);
            let result = (|| {
                let uia: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                        .map_err(|e| format!("UI Automation is unavailable: {e}"))?;
                let found = uia
                    .ElementFromPoint(point)
                    .map_err(|e| format!("no element at the point: {e}"))?;
                let walker = uia
                    .ControlViewWalker()
                    .map_err(|e| format!("no tree walker: {e}"))?;
                let mut ancestors = Vec::new();
                let mut current = walker.GetParentElement(&found).ok();
                while let Some(e) = current {
                    let hwnd = e.CurrentNativeWindowHandle().unwrap_or_default();
                    if hwnd == designated || ancestors.len() == MAX_ANCESTORS {
                        break;
                    }
                    ancestors.push(element(&e));
                    current = walker.GetParentElement(&e).ok();
                }
                Ok(UnderPointer {
                    element: element(&found),
                    ancestors,
                })
            })();
            if init.is_ok() {
                CoUninitialize();
            }
            result
        }
    }

    fn find_fields(window: u64) -> Result<Vec<Field>, String> {
        super::search_fields_with_retry(
            || find_fields_once(window).map_err(|error| (error.code().0, error.to_string())),
            std::thread::sleep,
        )
    }

    fn find_fields_once(window: u64) -> windows::core::Result<Vec<Field>> {
        let designated = HWND(window as usize as *mut core::ffi::c_void);
        // SAFETY: COM is initialised for this thread here and released before it
        // returns, after every interface made inside the closure is dropped.
        unsafe {
            let init = CoInitializeEx(None, COINIT_MULTITHREADED);
            let fields = (|| -> windows::core::Result<Vec<Field>> {
                let uia: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
                let root = uia.ElementFromHandle(designated)?;
                let password =
                    uia.CreatePropertyCondition(UIA_IsPasswordPropertyId, &VARIANT::from(true))?;
                let of_type = |id: i32| {
                    uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(id))
                };
                let inputs = uia.CreateOrCondition(
                    &of_type(UIA_EditControlTypeId.0)?,
                    &of_type(UIA_ComboBoxControlTypeId.0)?,
                )?;
                let condition = uia.CreateOrCondition(&password, &inputs)?;
                let found = root.FindAll(TreeScope_Subtree, &condition)?;
                let mut fields = Vec::new();
                for i in 0..found.Length()? {
                    let e = found.GetElement(i)?;
                    let (kind, name, id) = super::required_field_metadata(
                        e.CurrentControlType().map(|value| value.0),
                        e.CurrentName().map(|value| value.to_string()),
                        e.CurrentAutomationId().map(|value| value.to_string()),
                    )?;
                    let kind = control_type(kind);
                    let password = e.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true);
                    if !super::field_still_matches_search(kind, password) {
                        return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                            0x80004005u32 as i32,
                        )));
                    }
                    fields.push(Field {
                        kind,
                        name,
                        id,
                        password,
                        offscreen: e.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(true),
                        bounds: e
                            .CurrentBoundingRectangle()
                            .ok()
                            .and_then(|r| super::screen_bounds(r.left, r.top, r.right, r.bottom)),
                    });
                }
                Ok(fields)
            })();
            if init.is_ok() {
                CoUninitialize();
            }
            fields
        }
    }

    pub fn input_fields(window: u64) -> Result<Vec<Field>, String> {
        WORKERS.run(TIMEOUT, move || find_fields(window))
    }

    pub fn input_fields_tracked(
        window: u64,
        register_worker: impl FnOnce(super::WorkerCompletion),
    ) -> Result<Vec<Field>, String> {
        WORKERS
            .run_tracked(TIMEOUT, move || find_fields(window), register_worker)
            .0
    }

    pub fn under_pointer(window: u64, x: i32, y: i32) -> Result<UnderPointer, String> {
        // On its own thread, so an application that does not answer cannot hold the
        // question up for more than the timeout.
        WORKERS.run(TIMEOUT, move || read(window, x, y))
    }

    #[cfg(test)]
    mod worker_tests {
        use super::*;
        use std::sync::{Arc, atomic::AtomicBool};

        static TEST_LIMIT: WorkerLimit = WorkerLimit(AtomicUsize::new(0));

        #[test]
        fn navigation_failure_is_distinct_from_successful_null() {
            assert!(
                optional_element(|_| windows::core::HRESULT(0))
                    .unwrap()
                    .is_none()
            );
            assert!(optional_element(|_| windows::core::HRESULT(0x80004005u32 as i32)).is_err());
            let mut complete = true;
            assert!(
                next_or_incomplete(
                    optional_element(|_| windows::core::HRESULT(0)),
                    &mut complete
                )
                .is_none()
            );
            assert!(complete);
            assert!(
                next_or_incomplete(
                    optional_element(|_| windows::core::HRESULT(0x80004005u32 as i32)),
                    &mut complete
                )
                .is_none()
            );
            assert!(!complete);
        }

        #[test]
        fn value_pattern_availability_requires_a_boolean_variant() {
            assert!(strict_variant_bool(&VARIANT::from(true)).unwrap());
            assert!(!strict_variant_bool(&VARIANT::from(false)).unwrap());
            assert!(strict_variant_bool(&VARIANT::default()).is_err());
            assert!(strict_variant_bool(&VARIANT::from(0i32)).is_err());
        }

        #[test]
        fn accessibility_work_runs_with_per_monitor_dpi_awareness() {
            use windows::Win32::UI::HiDpi::{
                AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                GetThreadDpiAwarenessContext,
            };
            static DPI_LIMIT: WorkerLimit = WorkerLimit(AtomicUsize::new(0));
            let aware = DPI_LIMIT
                .run(Duration::from_secs(2), || {
                    // SAFETY: these functions only query the worker thread's context.
                    let context = unsafe { GetThreadDpiAwarenessContext() };
                    Ok(unsafe {
                        AreDpiAwarenessContextsEqual(
                            context,
                            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                        )
                    }
                    .as_bool())
                })
                .unwrap();
            assert!(aware);
        }

        #[test]
        fn timed_out_workers_hold_slots_until_they_actually_exit() {
            let release = Arc::new(AtomicBool::new(false));
            for _ in 0..MAX_WORKERS {
                let release = Arc::clone(&release);
                let result = TEST_LIMIT.run(Duration::from_millis(25), move || {
                    while !release.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Ok(())
                });
                assert!(result.is_err());
            }
            assert_eq!(
                TEST_LIMIT
                    .run(Duration::from_secs(1), || Ok(()))
                    .unwrap_err(),
                "accessibility worker limit reached"
            );
            release.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(2);
            while TEST_LIMIT.0.load(Ordering::Acquire) != 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(TEST_LIMIT.0.load(Ordering::Acquire), 0);
            assert_eq!(TEST_LIMIT.run(Duration::from_secs(1), || Ok(7)), Ok(7));
        }

        #[test]
        fn tracked_completion_stays_pending_after_timeout_until_worker_exits() {
            static COMPLETION_TEST_LIMIT: WorkerLimit = WorkerLimit(AtomicUsize::new(0));
            let release = Arc::new(AtomicBool::new(false));
            let worker_release = Arc::clone(&release);
            let registered_before_start = Arc::new(AtomicBool::new(false));
            let worker_registered = Arc::clone(&registered_before_start);
            let (result, completion) = COMPLETION_TEST_LIMIT.run_tracked(
                Duration::from_millis(25),
                move || {
                    assert!(
                        worker_registered.load(Ordering::Acquire),
                        "worker started before its completion token was registered"
                    );
                    while !worker_release.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Ok(())
                },
                |registered| {
                    assert!(!registered.is_finished());
                    registered_before_start.store(true, Ordering::Release);
                },
            );

            assert!(result.is_err(), "the wrapper did not time out");
            assert!(
                !completion.is_finished(),
                "completion was reported before the UIA worker exited"
            );
            release.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(2);
            while !completion.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                completion.is_finished(),
                "completion was not reported on exit"
            );
            assert_eq!(COMPLETION_TEST_LIMIT.0.load(Ordering::Acquire), 0);
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::{Field, Tree, UnderPointer, WorkerCompletion};

    const UNSUPPORTED: &str = "accessibility values are not supported on this platform yet";

    pub fn tree(_window: u64) -> Result<Tree, String> {
        Err(UNSUPPORTED.into())
    }

    pub fn tree_tracked(
        window: u64,
        register_worker: impl FnOnce(WorkerCompletion),
    ) -> Result<Tree, String> {
        register_worker(WorkerCompletion::new(true));
        tree(window)
    }

    pub fn under_pointer(_window: u64, _x: i32, _y: i32) -> Result<UnderPointer, String> {
        Err(UNSUPPORTED.into())
    }

    pub fn input_fields(_window: u64) -> Result<Vec<Field>, String> {
        Err(UNSUPPORTED.into())
    }

    pub fn input_fields_tracked(
        window: u64,
        register_worker: impl FnOnce(WorkerCompletion),
    ) -> Result<Vec<Field>, String> {
        register_worker(WorkerCompletion::new(true));
        input_fields(window)
    }
}

#[cfg(test)]
mod tests {
    const E_FAIL: i32 = 0x80004005_u32 as i32;

    #[test]
    fn a_transient_field_search_failure_is_retried_a_bounded_number_of_times() {
        // Fails once (the tree is still loading), then succeeds.
        let mut calls = 0;
        let mut slept = Vec::new();
        let found = super::search_fields_with_retry(
            || {
                calls += 1;
                if calls == 1 {
                    Err((E_FAIL, "Unspecified error (0x80004005)".into()))
                } else {
                    Ok(calls)
                }
            },
            |delay| slept.push(delay),
        );
        assert_eq!(found, Ok(2));
        assert_eq!(slept, vec![super::FIELD_SEARCH_RETRY_DELAYS[0]]);

        // Always failing: three searches, then a refusal that says a retry can help.
        let mut calls = 0;
        let error = super::search_fields_with_retry::<()>(
            || {
                calls += 1;
                Err((E_FAIL, "Unspecified error (0x80004005)".into()))
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(calls, 3);
        assert!(
            error.starts_with("the window's fields could not be searched: Unspecified error"),
            "{error}"
        );
        assert!(error.contains("after 3 searches"), "{error}");
    }

    #[test]
    fn a_lasting_field_search_failure_is_not_retried() {
        let mut calls = 0;
        let error = super::search_fields_with_retry::<()>(
            || {
                calls += 1;
                Err((0x80070005_u32 as i32, "Access is denied.".into()))
            },
            |_| panic!("no retry for access denied"),
        )
        .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(
            error,
            "the window's fields could not be searched: Access is denied."
        );
    }

    #[test]
    fn state_patterns_distinguish_unsupported_from_failed_reads() {
        assert_eq!(super::pattern_state(Ok(true), Some), Some(Some(true)));
        assert_eq!(
            super::pattern_state(Err(super::UIA_E_NOTSUPPORTED_HRESULT), Some::<bool>),
            None
        );
        assert_eq!(super::pattern_state(Err(0), Some::<bool>), None);
        assert_eq!(
            super::pattern_state(Err(0x80004005_u32 as i32), Some::<bool>),
            Some(None)
        );
        assert_eq!(
            super::pattern_state(Ok(99), super::expand_state),
            Some(None)
        );
        assert_eq!(
            super::expand_pattern_state(Ok(0)),
            Some(Some(super::State::Off))
        );
        assert_eq!(super::expand_pattern_state(Ok(3)), None);
        assert_eq!(super::expand_pattern_state(Ok(99)), Some(None));
        assert_eq!(
            super::expand_pattern_state(Err(0x80004005_u32 as i32)),
            Some(None)
        );
    }

    #[test]
    fn enabled_read_failure_stays_unknown() {
        assert_eq!(super::enabled_state(Ok::<_, ()>(true)), Some(true));
        assert_eq!(super::enabled_state(Ok::<_, ()>(false)), Some(false));
        assert_eq!(super::enabled_state(Err::<bool, _>(())), None);
    }

    #[test]
    fn offscreen_read_failure_stays_unknown_and_marks_the_tree_incomplete() {
        assert_eq!(
            super::offscreen_state(Ok::<_, ()>(false)),
            (Some(false), true)
        );
        assert_eq!(
            super::offscreen_state(Ok::<_, ()>(true)),
            (Some(true), true)
        );
        assert_eq!(super::offscreen_state(Err::<bool, _>(())), (None, false));
    }

    #[test]
    fn values_are_withheld_when_label_metadata_cannot_be_read() {
        let read = || Ok(Some("fixture".to_owned()));
        assert_eq!(
            super::checked_value(Ok::<_, ()>(false), true, read),
            (false, read().unwrap(), true)
        );
        for (password, known) in [(Ok(false), false), (Ok(true), true), (Err(()), true)] {
            let (_, value, complete) =
                super::checked_value(password, known, || panic!("value must not be read"));
            assert!(value.is_none());
            assert_eq!(complete, password.is_ok());
        }
        assert_eq!(
            super::checked_value(Ok::<_, ()>(false), true, || Ok(None)),
            (false, None, true)
        );
        assert_eq!(
            super::checked_value(Ok::<_, ()>(false), true, || Err(())),
            (false, None, false)
        );
    }

    #[test]
    fn pointer_description_keeps_extreme_relative_coordinates() {
        let pointer = UnderPointer {
            element: Element {
                bounds: Some((i32::MAX, i32::MIN, 2, 3)),
                ..Element::default()
            },
            ancestors: Vec::new(),
        };
        let description = pointer.describe((i32::MIN, i32::MAX), true);
        assert!(description.contains("x=4294967295 y=-4294967295"));
    }
    #[test]
    fn changed_field_type_cannot_silently_escape_masking() {
        assert!(super::field_still_matches_search("edit", false));
        assert!(super::field_still_matches_search("combobox", false));
        assert!(super::field_still_matches_search("unknown", true));
        assert!(!super::field_still_matches_search("unknown", false));
        assert!(!super::field_still_matches_search("document", false));
    }
    #[test]
    fn input_field_metadata_failures_do_not_become_empty_values() {
        let ok = || Ok::<_, &str>("".to_owned());
        assert!(super::required_field_metadata(Err("type"), ok(), ok()).is_err());
        assert!(super::required_field_metadata(Ok(1), Err("name"), ok()).is_err());
        assert!(super::required_field_metadata(Ok(1), ok(), Err("id")).is_err());
        assert_eq!(
            super::required_field_metadata(Ok(1), ok(), ok()).unwrap(),
            (1, String::new(), String::new())
        );
    }
    use super::*;

    #[test]
    fn temporary_worker_errors_are_busy_and_unsupported_stays_unsupported() {
        assert_eq!(
            platform_error(WORKER_LIMIT_ERROR.into()).kind(),
            ErrorKind::Busy
        );
        assert_eq!(
            platform_error("no answer within 2 s".into()).kind(),
            ErrorKind::Busy
        );
        assert_eq!(
            platform_error(crate::ocr::OCR_WORKER_LIMIT_ERROR.into()).kind(),
            ErrorKind::Busy
        );
        assert_eq!(
            platform_error("accessibility is unavailable".into()).kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn the_line_says_what_is_under_the_pointer_in_window_pixels() {
        let under = UnderPointer {
            element: Element {
                kind: "button".into(),
                name: "Save".into(),
                value: None,
                password: false,
                bounds: Some((120, 80, 60, 24)),
                ..Element::default()
            },
            ancestors: vec![
                Element {
                    kind: "tool bar".into(),
                    name: "Standard".into(),
                    ..Element::default()
                },
                Element {
                    kind: "pane".into(),
                    ..Element::default()
                },
            ],
        };
        assert_eq!(
            under.describe((100, 50), true),
            "Under the pointer (accessibility): button \"Save\" at x=20 y=30 width=60 height=24. Inside: tool bar \"Standard\" › pane."
        );
    }

    #[test]
    fn a_labelled_value_is_left_out_and_a_cut_never_splits_a_secret() {
        let key = "sk-abcdefghijklmnopqrstuvwx";
        let under = |name: &str, id: &str, value: String| UnderPointer {
            element: Element {
                kind: "edit".into(),
                name: name.into(),
                id: id.into(),
                value: Some(value),
                ..Element::default()
            },
            ancestors: Vec::new(),
        };
        for (name, id) in [("API key", ""), ("", "password-input")] {
            let secret = under(name, id, "abc123".into());
            assert!(!secret.describe((0, 0), true).contains("abc123"));
            assert!(secret.describe((0, 0), false).contains("abc123"));
        }
        // The key starts inside the length kept and ends past it: it stays whole, so
        // that masking the note finds it.
        let long = format!("{}{key} and more", "a ".repeat((MAX_TEXT - 8) / 2));
        let line = under("Note", "", long).describe((0, 0), true);
        assert!(line.contains(key) && !line.contains("more"), "{line}");
        assert!(!mask::mask(&line).0.contains("sk-abc"), "{line}");
    }

    #[test]
    fn states_are_read_from_their_numbers() {
        assert_eq!(expand_state(0), Some(State::Off));
        assert_eq!(expand_state(2), Some(State::Mixed));
        assert_eq!(expand_state(3), None, "a leaf opens nothing");
        assert_eq!(toggle_state(1), Some(State::On));
        assert_eq!(toggle_state(7), None);
    }

    #[test]
    fn control_types_are_named() {
        assert_eq!(control_type(50000), "button");
        assert_eq!(control_type(50004), "edit");
        assert_eq!(control_type(50040), "appbar");
        assert_eq!(control_type(49999), "unknown");
        assert_eq!(control_type(50041), "unknown");
        assert_eq!(control_type(i32::MIN), "unknown");
        assert_eq!(control_type(i32::MAX), "unknown");
    }

    #[test]
    fn accessibility_bounds_do_not_wrap_or_panic() {
        assert_eq!(screen_bounds(-10, -20, 5, 10), Some((-10, -20, 15, 30)));
        assert_eq!(screen_bounds(i32::MIN, 0, i32::MAX, 1), None);
        assert_eq!(screen_bounds(0, i32::MIN, 1, i32::MAX), None);
    }

    #[test]
    fn a_password_field_is_named_and_its_value_is_not_given() {
        let under = UnderPointer {
            element: Element {
                kind: "edit".into(),
                name: "Password".into(),
                // Even if a value were somehow present, it is not described.
                value: Some("hunter2".into()),
                password: true,
                bounds: None,
                ..Element::default()
            },
            ancestors: Vec::new(),
        };
        let line = under.describe((0, 0), true);
        assert_eq!(
            line,
            "Under the pointer (accessibility): edit \"Password\" (a password field; its value is not read)."
        );
        assert!(!line.contains("hunter2"));
    }

    #[test]
    fn values_are_given_and_long_text_is_cut() {
        let long = "x".repeat(MAX_TEXT + 50);
        let under = UnderPointer {
            element: Element {
                kind: "edit".into(),
                name: String::new(),
                value: Some(long),
                ..Element::default()
            },
            ancestors: Vec::new(),
        };
        let line = under.describe((0, 0), true);
        assert!(line.starts_with("Under the pointer (accessibility): edit with value \"xxx"));
        assert!(line.ends_with("…\"."), "{line}");
        assert!(line.chars().count() < MAX_TEXT + 80);
    }
}
