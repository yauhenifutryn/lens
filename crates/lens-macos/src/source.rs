//! `SignalSource` for macOS: NSWorkspace app activation plus one AXObserver per allowed app,
//! all on the main run loop. Signals go to the capture thread over a channel.

use crate::ax::{self, cfstr};
use lens_core::platform::{Signal, SignalKind, SignalSource};
use lens_core::privacy::CHROMIUM;
use objc2::rc::Retained;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace,
                    NSWorkspaceApplicationKey, NSWorkspaceDidActivateApplicationNotification,
                    NSWorkspaceDidTerminateApplicationNotification};
use objc2_application_services::{AXError, AXObserver, AXUIElement};
use objc2_core_foundation::{kCFRunLoopDefaultMode, CFRetained, CFRunLoop, CFString};
use objc2_foundation::NSNotification;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::Arc;

/// Data the C callback needs, owned by the observer entry.
struct Ctx {
    pid: i32,
    tx: Sender<Signal>,
}

struct Entry {
    observer: CFRetained<AXObserver>,
    ctx: *mut Ctx,
}

const NOTIFICATIONS: &[&str] = &[
    "AXFocusedWindowChanged", "AXMainWindowChanged", "AXFocusedUIElementChanged", "AXTitleChanged",
    "AXValueChanged", "AXWindowCreated", "AXLoadComplete",
];

unsafe extern "C-unwind" fn ax_callback(_o: NonNull<AXObserver>, _e: NonNull<AXUIElement>, note: NonNull<CFString>, refcon: *mut c_void) {
    if refcon.is_null() {
        return;
    }
    let ctx = unsafe { &*(refcon as *const Ctx) };
    let kind = match unsafe { note.as_ref() }.to_string().as_str() {
        "AXValueChanged" => SignalKind::ValueChanged,
        "AXFocusedUIElementChanged" => SignalKind::FocusChanged,
        "AXTitleChanged" => SignalKind::TitleChanged,
        "AXLoadComplete" => SignalKind::LoadComplete,
        _ => SignalKind::WindowChanged,
    };
    let _ = ctx.tx.send(Signal { kind, pid: ctx.pid, at: lens_core::now() });
}

pub type AllowApp = Arc<dyn Fn(&str) -> bool + Send + Sync>;
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

pub struct MacSignalSource {
    allow: AllowApp,
    enable_web_accessibility: bool,
    log: Log,
}

impl MacSignalSource {
    pub fn new(allow: AllowApp, enable_web_accessibility: bool, log: Log) -> Self {
        MacSignalSource { allow, enable_web_accessibility, log }
    }
}

struct State {
    observers: HashMap<i32, Entry>,
    tx: Sender<Signal>,
    allow: AllowApp,
    enable_web: bool,
    log: Log,
}

impl State {
    /// Starts observing an app if the privacy filter allows it; denied apps are never observed.
    fn observe(&mut self, app: &NSRunningApplication) {
        let pid = app.processIdentifier();
        let Some(bundle) = app.bundleIdentifier().map(|b| b.to_string()) else { return };
        if self.observers.contains_key(&pid) || !(self.allow)(&bundle) {
            return;
        }
        let app_el = unsafe { AXUIElement::new_application(pid) };
        unsafe { app_el.set_messaging_timeout(0.5) };
        if self.enable_web {
            // Electron (Slack) and Chromium build their accessibility tree only for assistive clients.
            let manual = ax::set_bool(&app_el, &cfstr("AXManualAccessibility"), true);
            let enhanced = CHROMIUM.contains(&bundle.as_str()).then(|| ax::set_bool(&app_el, &cfstr("AXEnhancedUserInterface"), true));
            (self.log)(&format!("web accessibility for {bundle}: manual={} enhanced={:?}", manual.0, enhanced.map(|e| e.0)));
        }
        let mut raw: *mut AXObserver = std::ptr::null_mut();
        let err = unsafe { AXObserver::create(pid, Some(ax_callback), NonNull::from(&mut raw)) };
        if err != AXError::Success || raw.is_null() {
            (self.log)(&format!("observer create failed for {bundle}: {}", err.0));
            return;
        }
        let observer = unsafe { CFRetained::from_raw(NonNull::new_unchecked(raw)) };
        let ctx = Box::into_raw(Box::new(Ctx { pid, tx: self.tx.clone() }));
        let mut ok = 0;
        for n in NOTIFICATIONS {
            if unsafe { observer.add_notification(&app_el, &cfstr(n), ctx as *mut c_void) } == AXError::Success {
                ok += 1;
            }
        }
        if let Some(rl) = CFRunLoop::main() {
            let src = unsafe { observer.run_loop_source() };
            rl.add_source(Some(&src), unsafe { kCFRunLoopDefaultMode });
        }
        (self.log)(&format!("observing {bundle} pid={pid} notifications={ok}/{}", NOTIFICATIONS.len()));
        self.observers.insert(pid, Entry { observer, ctx });
    }

    fn unobserve(&mut self, pid: i32) {
        if let Some(e) = self.observers.remove(&pid) {
            if let Some(rl) = CFRunLoop::main() {
                let src = unsafe { e.observer.run_loop_source() };
                rl.remove_source(Some(&src), unsafe { kCFRunLoopDefaultMode });
            }
            drop(e.observer);
            // The observer is gone, so no callback can use the context any more.
            drop(unsafe { Box::from_raw(e.ctx) });
        }
    }
}

fn app_from(note: &NSNotification) -> Option<Retained<NSRunningApplication>> {
    let info = note.userInfo()?;
    let obj = info.objectForKey(unsafe { NSWorkspaceApplicationKey })?;
    obj.downcast::<NSRunningApplication>().ok()
}

impl SignalSource for MacSignalSource {
    /// Blocks on the main thread running the AppKit event loop.
    fn run(self, tx: std::sync::mpsc::Sender<Signal>) -> Result<(), String> {
        let mtm = MainThreadMarker::new().ok_or("the signal source must run on the main thread")?;
        let app = NSApplication::sharedApplication(mtm);
        // Accessory: no Dock icon, but the menu bar fish and the writing badge can show.
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        let state = Rc::new(RefCell::new(State {
            observers: HashMap::new(),
            tx: tx.clone(),
            allow: self.allow.clone(),
            enable_web: self.enable_web_accessibility,
            log: self.log.clone(),
        }));
        let ws = NSWorkspace::sharedWorkspace();
        let center = ws.notificationCenter();

        let s1 = state.clone();
        let tx1 = tx.clone();
        let on_activate = block2::RcBlock::new(move |note: NonNull<NSNotification>| {
            let note = unsafe { note.as_ref() };
            if let Some(app) = app_from(note) {
                s1.borrow_mut().observe(&app);
                let _ = tx1.send(Signal { kind: SignalKind::AppActivated, pid: app.processIdentifier(), at: lens_core::now() });
            }
        });
        let s2 = state.clone();
        let on_terminate = block2::RcBlock::new(move |note: NonNull<NSNotification>| {
            if let Some(app) = app_from(unsafe { note.as_ref() }) {
                s2.borrow_mut().unobserve(app.processIdentifier());
            }
        });
        let _t1 = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(NSWorkspaceDidActivateApplicationNotification), None, None, &on_activate)
        };
        let _t2 = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(NSWorkspaceDidTerminateApplicationNotification), None, None, &on_terminate)
        };

        if let Some(front) = ws.frontmostApplication() {
            state.borrow_mut().observe(&front);
            let _ = tx.send(Signal { kind: SignalKind::AppActivated, pid: front.processIdentifier(), at: lens_core::now() });
        }
        app.run();
        Ok(())
    }
}
