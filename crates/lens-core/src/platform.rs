//! The boundary between the platform-neutral engine and an OS adapter.
//!
//! An adapter provides two things:
//! - a [`Reader`], used from the capture thread to read the frontmost window on demand;
//! - a [`SignalSource`], which runs the OS event loop and reports what changed.
//!
//! macOS implements them with the Accessibility API; Windows (UI Automation) and Linux (AT-SPI)
//! can implement the same traits without touching the engine.

use std::sync::mpsc::Sender;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppInfo {
    pub pid: i32,
    pub bundle_id: String,
    pub name: String,
}

/// The focused control: role, a short name, and a short ancestor path.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FocusInfo {
    pub role: String,
    pub subrole: Option<String>,
    pub name: Option<String>,
    pub path: String,
}

/// One read of the focused window.
#[derive(Debug, Clone, Default)]
pub struct WindowRead {
    pub title: String,
    /// The title of the first web page in the window, which can say more than the window's own.
    pub page_title: Option<String>,
    pub url: Option<String>,
    /// Visible text in document order, one entry per text-bearing element.
    pub lines: Vec<String>,
    /// The same without the focused editable field's value (for the stable hash).
    pub lines_without_focused: Vec<String>,
    /// Text outside every editable field and its children: what the window shows (a page, a chat's
    /// history), not what is being typed. Used to see a sent message appear in the conversation.
    pub lines_static: Vec<String>,
    pub focused: Option<FocusInfo>,
    pub is_private: bool,
    pub node_count: usize,
    pub truncated: bool,
    /// The walk stopped because its time ran out (a slow or still-building page), not at a size
    /// cap: a later read with more time can get the rest.
    pub timed_out: bool,
    pub elapsed_ms: f64,
    /// The browser reports the page as still loading (half-built content).
    pub loading: bool,
}

/// The focused text input and its current value.
#[derive(Debug, Clone)]
pub struct FieldRead {
    pub focus: FocusInfo,
    pub value: String,
}

/// Caps for one tree walk.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_depth: usize,
    pub max_nodes: usize,
    pub max_chars: usize,
    pub budget_ms: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalKind {
    AppActivated,
    WindowChanged,
    FocusChanged,
    ValueChanged,
    TitleChanged,
    LoadComplete,
}

/// Something changed in app `pid` at time `at` (epoch seconds).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Signal {
    pub kind: SignalKind,
    pub pid: i32,
    pub at: f64,
}

/// Reads the screen on demand. Called only from the capture thread.
pub trait Reader {
    fn frontmost(&self) -> Option<AppInfo>;
    fn read_window(&self, app: &AppInfo, limits: &Limits) -> Option<WindowRead>;
    /// The focused element if it is a text input (password fields included, so the engine can refuse them).
    fn focused_field(&self, app: &AppInfo) -> Option<FieldRead>;
    /// Seconds since the last keyboard or mouse input.
    fn idle_seconds(&self) -> f64;
    /// True while the microphone is in use (a call): the person is present even without input.
    fn in_call(&self) -> bool {
        false
    }
}

/// Runs the platform event loop (blocking, usually on the main thread) and sends signals.
pub trait SignalSource {
    fn run(self, tx: Sender<Signal>) -> Result<(), String>;
}
