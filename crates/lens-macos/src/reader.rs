//! `Reader` for macOS: reads the frontmost window's text through the Accessibility API.

use crate::ax::{self, cfstr};
use lens_core::normalize::{open_chat, window_name};
use lens_core::platform::{AppInfo, FieldRead, FocusInfo, Limits, Reader, WindowRead};
use lens_core::privacy::{is_browser, EDITABLE_ROLES};
use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_application_services::AXUIElement;
use objc2_core_foundation::{CFArray, CFRetained, CFString, CFType};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::Instant;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
}

#[repr(C)]
struct AudioObjectPropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyData(id: u32, address: *const AudioObjectPropertyAddress, qualifier_size: u32,
                                  qualifier: *const std::ffi::c_void, size: *mut u32, data: *mut std::ffi::c_void) -> i32;
}

/// One u32 property of a CoreAudio object, or None on error.
fn audio_u32(object: u32, selector: u32) -> Option<u32> {
    const SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    let addr = AudioObjectPropertyAddress { selector, scope: SCOPE_GLOBAL, element: 0 };
    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let err = unsafe {
        AudioObjectGetPropertyData(object, &addr, 0, std::ptr::null(), &mut size, &mut value as *mut u32 as *mut std::ffi::c_void)
    };
    (err == 0).then_some(value)
}

/// True while any process uses the default input device (the same signal as the orange mic dot).
/// Reads a flag only: no audio, no microphone permission.
pub fn microphone_in_use() -> bool {
    const SYSTEM_OBJECT: u32 = 1;
    let default_input = u32::from_be_bytes(*b"dIn ");
    let running_somewhere = u32::from_be_bytes(*b"gone");
    audio_u32(SYSTEM_OBJECT, default_input)
        .filter(|d| *d != 0)
        .and_then(|d| audio_u32(d, running_somewhere))
        .is_some_and(|v| v != 0)
}

/// Subtrees that never hold content worth storing.
const SKIP_ROLES: &[&str] = &[
    "AXScrollBar", "AXMenuBar", "AXMenu", "AXMenuItem", "AXGrowArea", "AXImage", "AXSplitter",
    "AXValueIndicator", "AXBusyIndicator", "AXProgressIndicator",
];
/// Roles whose label (title or description) is shown to the user as text.
const LABEL_ROLES: &[&str] = &[
    "AXHeading", "AXLink", "AXButton", "AXCheckBox", "AXRadioButton", "AXTab", "AXPopUpButton",
    "AXMenuButton", "AXDisclosureTriangle", "AXCell",
];

/// Attribute names, created once.
pub(crate) struct Names {
    pub role: CFRetained<CFString>,
    pub subrole: CFRetained<CFString>,
    pub value: CFRetained<CFString>,
    pub title: CFRetained<CFString>,
    pub description: CFRetained<CFString>,
    pub identifier: CFRetained<CFString>,
    pub parent: CFRetained<CFString>,
    pub url: CFRetained<CFString>,
    pub busy: CFRetained<CFString>,
    pub loaded: CFRetained<CFString>,
    pub focused_window: CFRetained<CFString>,
    pub main_window: CFRetained<CFString>,
    pub focused_element: CFRetained<CFString>,
    pub focused_application: CFRetained<CFString>,
    pub visible_rows: CFRetained<CFString>,
    pub role_description: CFRetained<CFString>,
    /// role, subrole, value, title, description, children
    pub walk: CFRetained<CFArray<CFString>>,
    /// role, subrole, title, description, placeholder, identifier
    pub focus: CFRetained<CFArray<CFString>>,
}

impl Names {
    pub fn new() -> Self {
        let n = |s: &str| cfstr(s);
        let walk = ["AXRole", "AXSubrole", "AXValue", "AXTitle", "AXDescription", "AXChildren"].map(n);
        let focus = ["AXRole", "AXSubrole", "AXTitle", "AXDescription", "AXPlaceholderValue", "AXIdentifier"].map(n);
        Names {
            role: n("AXRole"),
            subrole: n("AXSubrole"),
            value: n("AXValue"),
            title: n("AXTitle"),
            description: n("AXDescription"),
            identifier: n("AXIdentifier"),
            parent: n("AXParent"),
            url: n("AXURL"),
            busy: n("AXElementBusy"),
            loaded: n("AXLoaded"),
            focused_window: n("AXFocusedWindow"),
            main_window: n("AXMainWindow"),
            focused_element: n("AXFocusedUIElement"),
            focused_application: n("AXFocusedApplication"),
            visible_rows: n("AXVisibleRows"),
            role_description: n("AXRoleDescription"),
            walk: CFArray::from_retained_objects(&walk),
            focus: CFArray::from_retained_objects(&focus),
        }
    }
}

/// The text of an element with a label (title or description) and a value. Chat lists put the name in
/// the label and the last message, its time and state in the value, so a value the label does not
/// already say is kept next to it. A bare address (a link's target) is not text on screen.
fn labelled(label: Option<String>, value: Option<String>) -> Option<String> {
    let value = value.filter(|v| label.is_none() || !v.trim_start().starts_with("http"));
    match (label, value) {
        (Some(l), Some(v)) if l.contains(v.trim()) => Some(l),
        (Some(l), Some(v)) if v.contains(l.trim()) => Some(v),
        (Some(l), Some(v)) => Some(format!("{}: {}", l.trim(), v.trim())),
        (l, v) => l.or(v),
    }
}

fn s(v: &Option<CFRetained<CFType>>) -> Option<String> {
    v.as_ref().and_then(|v| ax::as_string(v)).filter(|s| !s.trim().is_empty())
}

pub struct MacReader {
    pub(crate) names: Names,
    apps: RefCell<HashMap<i32, (String, String)>>,
    /// The app holding focus without being the active one (a floating panel), and since when.
    panel: Cell<Option<(i32, Instant)>>,
}

impl Default for MacReader {
    fn default() -> Self {
        Self::new()
    }
}

impl MacReader {
    pub fn new() -> Self {
        let sys = unsafe { AXUIElement::new_system_wide() };
        unsafe { sys.set_messaging_timeout(0.5) };
        MacReader { names: Names::new(), apps: RefCell::new(HashMap::new()), panel: Cell::new(None) }
    }

    pub(crate) fn app_element(&self, pid: i32) -> CFRetained<AXUIElement> {
        let el = unsafe { AXUIElement::new_application(pid) };
        unsafe { el.set_messaging_timeout(0.5) };
        el
    }

    pub(crate) fn focused_window(&self, app_el: &AXUIElement) -> Option<CFRetained<AXUIElement>> {
        ax::element_attr(app_el, &self.names.focused_window).or_else(|| ax::element_attr(app_el, &self.names.main_window))
    }

    /// Role, name and a short ancestor path of an element.
    pub(crate) fn focus_info(&self, el: &AXUIElement) -> FocusInfo {
        let v = ax::many(el, &self.names.focus);
        let role = s(&v[0]).unwrap_or_else(|| "?".into());
        let name = [&v[2], &v[3], &v[4], &v[5]].into_iter().find_map(s).map(|n| n.chars().take(80).collect());
        let mut parts = Vec::new();
        let mut cur = ax::element_attr(el, &self.names.parent);
        while let Some(c) = cur {
            if parts.len() >= 6 {
                break;
            }
            let r = ax::string_attr(&c, &self.names.role).unwrap_or_else(|| "?".into());
            if r == "AXApplication" {
                break;
            }
            let is_window = r == "AXWindow";
            parts.push(r);
            if is_window {
                break;
            }
            cur = ax::element_attr(&c, &self.names.parent);
        }
        parts.reverse();
        parts.push(role.clone());
        FocusInfo { role, subrole: s(&v[1]), name, path: parts.join(" > ") }
    }

    /// Private and incognito windows: a marker in the window's own attributes.
    /// Verified behaviour is documented in the README ("Private windows").
    pub(crate) fn is_private_window(&self, win: &AXUIElement, bundle: &str) -> bool {
        if !is_browser(bundle) {
            return false;
        }
        let markers = ["private browsing", "incognito", "inprivate", "private window"];
        [&self.names.title, &self.names.description, &self.names.identifier, &self.names.role_description]
            .into_iter()
            .filter_map(|n| ax::string_attr(win, n))
            .any(|v| {
                let l = v.to_lowercase();
                markers.iter().any(|m| l.contains(m))
            })
    }

    /// Fallback for browsers whose web area does not report AXURL: the address bar text.
    pub(crate) fn address_bar_url(&self, win: &AXUIElement) -> Option<String> {
        let mut stack = vec![(unsafe { CFRetained::retain(std::ptr::NonNull::from(win)) }, 0usize)];
        let mut seen = 0;
        while let Some((el, depth)) = stack.pop() {
            seen += 1;
            if seen > 400 {
                break;
            }
            let v = ax::many(&el, &self.names.walk);
            let role = s(&v[0]).unwrap_or_default();
            if role == "AXWebArea" {
                continue; // the address bar is in the toolbar, not in the page
            }
            let desc = s(&v[4]).unwrap_or_default().to_lowercase();
            if role == "AXTextField" && (desc.contains("address") || desc.contains("search or enter"))
                && let Some(value) = s(&v[2]) {
                    return Some(if value.contains("://") { value } else { format!("https://{value}") });
                }
            if depth < 8
                && let Some(children) = &v[5] {
                    for c in ax::as_elements(children).into_iter().rev() {
                        stack.push((c, depth + 1));
                    }
                }
        }
        None
    }

    /// Depth-first walk of one window with caps on depth, nodes, characters and time.
    fn walk(&self, win: &AXUIElement, focused: Option<&AXUIElement>, limits: &Limits) -> WindowRead {
        let start = Instant::now();
        let mut r = WindowRead::default();
        let mut chars = 0usize;
        // The third item: inside an editable field (a web composer's text shows up as child elements).
        let mut stack = vec![(unsafe { CFRetained::retain(std::ptr::NonNull::from(win)) }, 0usize, false)];

        while let Some((el, depth, in_edit)) = stack.pop() {
            r.node_count += 1;
            if r.node_count > limits.max_nodes || chars > limits.max_chars {
                r.truncated = true;
                break;
            }
            if r.node_count % 50 == 0 && start.elapsed().as_secs_f64() * 1000.0 > limits.budget_ms {
                r.truncated = true;
                r.timed_out = true;
                break;
            }
            let v = ax::many(&el, &self.names.walk);
            let role = s(&v[0]).unwrap_or_default();
            let subrole = s(&v[1]);
            if role == "AXSecureTextField" || subrole.as_deref() == Some("AXSecureTextField") {
                continue; // never read password fields or their children
            }
            if SKIP_ROLES.contains(&role.as_str()) {
                continue;
            }
            let value = s(&v[2]);
            let title = s(&v[3]);
            let desc = s(&v[4]);
            let is_focused = focused.is_some_and(|f| { let current: &AXUIElement = &el; f == current });
            let in_edit = in_edit || EDITABLE_ROLES.contains(&role.as_str());

            let mut add = |text: Option<String>, exclude_from_hash: bool| {
                let Some(t) = text else { return };
                let t: String = if t.chars().count() > limits.max_chars { t.chars().take(limits.max_chars).collect() } else { t };
                chars += t.chars().count();
                if !exclude_from_hash {
                    r.lines_without_focused.push(t.clone());
                }
                if !in_edit {
                    r.lines_static.push(t.clone());
                }
                r.lines.push(t);
            };
            match role.as_str() {
                "AXStaticText" => add(labelled(title.or(desc), value), false),
                x if EDITABLE_ROLES.contains(&x) => add(value, is_focused),
                "AXWebArea" => {
                    if r.url.is_none() {
                        r.url = ax::attr(&el, &self.names.url).and_then(|u| ax::as_url(&u));
                    }
                    // WebKit and Chromium report these while a page builds; absent means done.
                    if ax::bool_attr(&el, &self.names.busy) == Some(true)
                        || ax::bool_attr(&el, &self.names.loaded) == Some(false)
                    {
                        r.loading = true;
                    }
                    if r.page_title.is_none() {
                        r.page_title = title.clone().filter(|t| !t.trim().is_empty());
                    }
                    add(title, false);
                }
                "AXWindow" => {} // the title is stored separately
                x if LABEL_ROLES.contains(&x) => {
                    if title.is_some() || desc.is_some() {
                        add(labelled(title.or(desc), value), false);
                    } else if x != "AXCell" {
                        add(value, false);
                    }
                }
                _ => add(value, false),
            }

            if depth >= limits.max_depth {
                r.truncated = true;
                continue;
            }
            let mut children = v[5].as_ref().map(|c| ax::as_elements(c)).unwrap_or_default();
            // Long tables and lists: only the rows on screen when the app reports them.
            if matches!(role.as_str(), "AXTable" | "AXOutline" | "AXList") {
                let visible = ax::elements_attr(&el, &self.names.visible_rows);
                if !visible.is_empty() {
                    children = visible;
                }
            }
            for c in children.into_iter().rev() {
                stack.push((c, depth + 1, in_edit));
            }
        }
        r.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        r
    }

    /// Debug dump of the top of a window's tree (role, subrole, id, title, description, value prefix).
    pub fn dump(&self, win: &AXUIElement, max_depth: usize, max_nodes: usize) -> String {
        let mut out = Vec::new();
        let mut count = 0;
        self.dump_node(win, 0, max_depth, max_nodes, &mut count, &mut out);
        if count > max_nodes {
            out.push(format!("… truncated at {max_nodes} nodes"));
        }
        out.join("\n")
    }

    fn dump_node(&self, el: &AXUIElement, depth: usize, max_depth: usize, max_nodes: usize, count: &mut usize, out: &mut Vec<String>) {
        *count += 1;
        if *count > max_nodes || depth > max_depth {
            return;
        }
        let v = ax::many(el, &self.names.walk);
        let role = s(&v[0]).unwrap_or_else(|| "?".into());
        let pad = "  ".repeat(depth);
        if role == "AXSecureTextField" || s(&v[1]).as_deref() == Some("AXSecureTextField") {
            out.push(format!("{pad}{role} [secure, skipped]"));
            return;
        }
        let q = |x: Option<String>| x.map(|t| format!("\"{}\"", t.chars().take(60).collect::<String>().replace('\n', " ")));
        let mut line = format!("{pad}{role}");
        if let Some(sr) = s(&v[1]) {
            line += &format!("/{sr}");
        }
        if let Some(id) = q(ax::string_attr(el, &self.names.identifier)) {
            line += &format!(" id={id}");
        }
        if let Some(t) = q(s(&v[3])) {
            line += &format!(" title={t}");
        }
        if let Some(d) = q(s(&v[4])) {
            line += &format!(" desc={d}");
        }
        if let Some(val) = q(s(&v[2])) {
            line += &format!(" value={val}");
        }
        if role == "AXWebArea"
            && let Some(u) = ax::attr(el, &self.names.url).and_then(|u| ax::as_url(&u)) {
                line += &format!(" url={}", u.chars().take(80).collect::<String>());
            }
        out.push(line);
        if let Some(children) = &v[5] {
            for c in ax::as_elements(children) {
                self.dump_node(&c, depth + 1, max_depth, max_nodes, count, out);
            }
        }
    }

    fn app_names(&self, pid: i32) -> Option<(String, String)> {
        if let Some(hit) = self.apps.borrow().get(&pid) {
            return Some(hit.clone());
        }
        let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
        let bundle = app.bundleIdentifier()?.to_string();
        let name = app.localizedName().map(|n| n.to_string()).unwrap_or_else(|| bundle.clone());
        self.apps.borrow_mut().insert(pid, (bundle.clone(), name.clone()));
        Some((bundle, name))
    }
}

impl Reader for MacReader {
    fn frontmost(&self) -> Option<AppInfo> {
        let sys = unsafe { AXUIElement::new_system_wide() };
        unsafe { sys.set_messaging_timeout(0.5) };
        let ax_pid = ax::element_attr(&sys, &self.names.focused_application).and_then(|el| ax::pid(&el));
        let active = NSWorkspace::sharedWorkspace().frontmostApplication().map(|a| a.processIdentifier());
        // A helper with no window (an updater, the unlock agent that lingers after Touch ID) can hold
        // accessibility focus while the user works in another app: then capture the app macOS has active.
        let held = match (ax_pid, self.panel.get()) {
            (Some(a), _) if Some(a) == active => { self.panel.set(None); 0.0 }
            (Some(a), Some((p, since))) if a == p => since.elapsed().as_secs_f64(),
            (Some(a), _) => { self.panel.set(Some((a, Instant::now()))); 0.0 }
            (None, _) => 0.0,
        };
        let pid = choose_front(ax_pid, active, |p| self.focused_window(&self.app_element(p)).is_some(),
            |p| self.app_names(p).is_some_and(|(bundle, _)| panel_is_quiet(&bundle, held, key_idle_seconds())))?;
        let (bundle_id, name) = self.app_names(pid)?;
        Some(AppInfo { pid, bundle_id, name })
    }

    fn read_window(&self, app: &AppInfo, limits: &Limits) -> Option<WindowRead> {
        let app_el = self.app_element(app.pid);
        let win = self.focused_window(&app_el)?;
        let title = ax::string_attr(&win, &self.names.title).unwrap_or_default();
        let focused = ax::element_attr(&app_el, &self.names.focused_element);
        let mut read = self.walk(&win, focused.as_deref(), limits);
        let page_first = !is_browser(&app.bundle_id) && read.url.as_deref().is_some_and(|u| u.starts_with("http"));
        let name = read.page_title.clone().or_else(|| open_chat(&read.lines));
        read.title = window_name(&app.name, &title, name.as_deref(), page_first);
        if is_browser(&app.bundle_id) && read.url.is_none() {
            read.url = self.address_bar_url(&win);
        }
        read.is_private = self.is_private_window(&win, &app.bundle_id);
        read.focused = focused.as_deref().map(|f| self.focus_info(f));
        Some(read)
    }

    fn focused_field(&self, app: &AppInfo) -> Option<FieldRead> {
        let app_el = self.app_element(app.pid);
        let el = ax::element_attr(&app_el, &self.names.focused_element)?;
        let focus = self.focus_info(&el);
        let secure = focus.role == "AXSecureTextField" || focus.subrole.as_deref() == Some("AXSecureTextField");
        if !secure && !EDITABLE_ROLES.contains(&focus.role.as_str()) {
            return None;
        }
        // Never read the value of a password field; the engine refuses it by role anyway.
        let value = if secure { String::new() } else { ax::string_attr(&el, &self.names.value).unwrap_or_default() };
        Some(FieldRead { focus, value })
    }

    fn idle_seconds(&self) -> f64 {
        // kCGEventSourceStateCombinedSessionState = 0, kCGAnyInputEventType = ~0
        unsafe { CGEventSourceSecondsSinceLastEventType(0, u32::MAX) }
    }

    fn in_call(&self) -> bool {
        microphone_in_use()
    }
}

/// Seconds since a key was last pressed in any app.
fn key_idle_seconds() -> f64 {
    // kCGEventKeyDown = 10
    unsafe { CGEventSourceSecondsSinceLastEventType(0, 10) }
}

/// How long a floating panel may hold focus with no key pressed before the active app counts again.
/// As long as the typing gap that ends an edit, so a pause while typing in a panel splits nothing.
pub(crate) const PANEL_QUIET_S: f64 = 30.0;

/// Whether a panel that holds focus is only sitting there (a recorder during a call) rather than
/// being typed in. Apple's own (the lock screen, password prompts, Spotlight) always count as in use.
pub(crate) fn panel_is_quiet(bundle_id: &str, held_s: f64, key_idle_s: f64) -> bool {
    !bundle_id.starts_with("com.apple.") && held_s > PANEL_QUIET_S && key_idle_s > PANEL_QUIET_S
}

/// Which app to capture: the one with accessibility focus when it is the app macOS has active or
/// it shows a window that is in use (an overlay panel, the lock screen); otherwise the active app.
pub(crate) fn choose_front(ax_pid: Option<i32>, active_pid: Option<i32>, has_window: impl FnOnce(i32) -> bool,
                           quiet: impl FnOnce(i32) -> bool) -> Option<i32> {
    match (ax_pid, active_pid) {
        (Some(a), Some(f)) if a != f && (!has_window(a) || quiet(a)) => Some(f),
        (Some(a), _) => Some(a),
        (None, f) => f,
    }
}

#[cfg(test)]
mod tests {
    use super::{PANEL_QUIET_S, choose_front, labelled, panel_is_quiet};

    #[test]
    fn a_chat_row_keeps_its_last_message_next_to_the_name() {
        let l = |a: &str, b: &str| labelled(Some(a.into()), Some(b.into()));
        assert_eq!(l("Anna", "See you at 5, 17:32, Sent, Read").as_deref(), Some("Anna: See you at 5, 17:32, Sent, Read"));
        assert_eq!(l("Send message", "Send").as_deref(), Some("Send message"), "nothing new");
        assert_eq!(l("Total", "Total: 5 EUR").as_deref(), Some("Total: 5 EUR"));
        assert_eq!(l("Docs", "https://docs.example.com").as_deref(), Some("Docs"));
        assert_eq!(labelled(Some("Name only".into()), None).as_deref(), Some("Name only"));
        assert_eq!(labelled(None, Some("body text".into())).as_deref(), Some("body text"));
        assert_eq!(labelled(None, None), None);
    }

    #[test]
    fn a_windowless_helper_holding_focus_does_not_hide_the_app_in_front() {
        assert_eq!(choose_front(Some(63570), Some(4242), |_| false, |_| false), Some(4242), "updater or unlock agent with no window");
        assert_eq!(choose_front(Some(100), Some(4242), |_| true, |_| false), Some(100), "a panel in use, or the lock screen, keeps focus");
        assert_eq!(choose_front(Some(4242), Some(4242), |_| panic!("no window check when they agree"), |_| panic!()), Some(4242));
        assert_eq!(choose_front(None, Some(4242), |_| false, |_| false), Some(4242));
        assert_eq!(choose_front(Some(63570), None, |_| false, |_| false), Some(63570));
    }

    #[test]
    fn a_floating_panel_left_with_focus_does_not_hide_the_app_in_front() {
        assert_eq!(choose_front(Some(100), Some(4242), |_| true, |_| true), Some(4242), "a recorder panel during a call");
        let q = PANEL_QUIET_S;
        assert!(panel_is_quiet("com.electron.wispr-flow", q + 1.0, q + 1.0));
        assert!(!panel_is_quiet("com.electron.wispr-flow", 2.0, 600.0), "it just took focus: read it once");
        assert!(!panel_is_quiet("com.electron.wispr-flow", 600.0, 2.0), "someone is typing in it");
        assert!(!panel_is_quiet("com.apple.loginwindow", 600.0, 600.0), "the lock screen always counts");
    }
}
