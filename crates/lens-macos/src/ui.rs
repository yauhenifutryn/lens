//! Visible Lens (formerly Koi): an aperture in the menu bar (capturing or paused, pause/resume, copy the
//! MCP link, quit) and a small "Lens is writing…" badge near the field while a fill runs, with quiet sounds.
//! Main thread only; every function is a no-op until `install` ran.

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSBackingStoreType, NSBox, NSBoxType, NSColor, NSEvent, NSImage, NSImageView, NSMenu,
                    NSMenuItem, NSPanel, NSScreen, NSSound, NSStatusBar, NSStatusItem, NSTextField, NSTitlePosition,
                    NSVariableStatusItemLength, NSView, NSWindowLevel, NSWindowStyleMask};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, NSTimer};
use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub type Callback = Arc<dyn Fn() + Send + Sync>;

/// SF Symbols: a lens aperture while capturing, a crossed-out eye while paused, and a blink while writing.
/// Also the logo in the dashboard window.
pub const ICON: &str = "camera.aperture";
const ICON_PAUSED: &str = "eye.slash";
const ICON_BLINK: &str = "smallcircle.filled.circle";

pub struct UiConfig {
    pub paused: Arc<AtomicBool>,
    pub hotkey_label: String,
    /// Returns the MCP link to copy (public tunnel URL if running, else the local one).
    pub mcp_link: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub on_pause_changed: Arc<dyn Fn(bool) + Send + Sync>,
    pub on_quit: Callback,
    /// Opens the local dashboard; no menu item when None.
    pub open_dashboard: Option<Callback>,
    /// Metadata-only log lines (frames, state), never captured text.
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
}

struct Ui {
    item: Retained<NSStatusItem>,
    status_line: Retained<NSMenuItem>,
    pause_item: Retained<NSMenuItem>,
    _target: Retained<MenuTarget>,
    config: UiConfig,
    badge: Option<Retained<NSPanel>>,
    badge_label: Option<Retained<NSTextField>>,
    pulse: Option<Retained<NSTimer>>,
    pulse_on: bool,
    pulse_tick: usize,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LensMenuTarget"]
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(togglePause:))]
        fn toggle_pause(&self, _sender: Option<&AnyObject>) {
            toggle_pause();
        }

        #[unsafe(method(copyLink:))]
        fn copy_link(&self, _sender: Option<&AnyObject>) {
            copy_link();
        }

        #[unsafe(method(openDashboard:))]
        fn open_dashboard(&self, _sender: Option<&AnyObject>) {
            let cb = UI.with(|u| u.borrow().as_ref().and_then(|u| u.config.open_dashboard.clone()));
            if let Some(cb) = cb {
                cb();
            }
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: Option<&AnyObject>) {
            let cb = UI.with(|u| u.borrow().as_ref().map(|u| u.config.on_quit.clone()));
            if let Some(cb) = cb {
                cb();
            }
        }
    }
);

fn symbol(name: &str) -> Option<Retained<NSImage>> {
    let img = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), Some(&NSString::from_str("Lens")))?;
    img.setTemplate(true);
    Some(img)
}

fn set_icon(item: &NSStatusItem, name: &str, mtm: MainThreadMarker) {
    if let Some(button) = item.button(mtm) {
        match symbol(name) {
            Some(img) => button.setImage(Some(&img)),
            None => button.setTitle(&NSString::from_str("Lens")),
        }
    }
}

/// A quiet system sound; volume 0..1.
pub fn sound(name: &str, volume: f32) {
    if let Some(s) = NSSound::soundNamed(&NSString::from_str(name)) {
        s.setVolume(volume);
        s.play();
    }
}

fn menu_item(title: &str, action: Option<objc2::runtime::Sel>, target: &MenuTarget, mtm: MainThreadMarker) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(title), action, &NSString::from_str(""))
    };
    if action.is_some() {
        unsafe { item.setTarget(Some(target)) };
    } else {
        item.setEnabled(false);
    }
    item
}

pub fn install(config: UiConfig) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("ui must be installed on the main thread")?;
    objc2_app_kit::NSApplication::sharedApplication(mtm)
        .setActivationPolicy(objc2_app_kit::NSApplicationActivationPolicy::Accessory);
    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    set_icon(&item, ICON, mtm);
    let target: Retained<MenuTarget> = unsafe { msg_send![MenuTarget::alloc(mtm), init] };
    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    let status_line = menu_item("Lens is capturing", None, &target, mtm);
    let pause_item = menu_item("Pause capture", Some(sel!(togglePause:)), &target, mtm);
    menu.addItem(&status_line);
    menu.addItem(&pause_item);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&menu_item(&format!("Fill the focused field: {}", config.hotkey_label), None, &target, mtm));
    if config.open_dashboard.is_some() {
        menu.addItem(&menu_item("Open dashboard", Some(sel!(openDashboard:)), &target, mtm));
    }
    menu.addItem(&menu_item("Copy MCP link", Some(sel!(copyLink:)), &target, mtm));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&menu_item("Quit Lens", Some(sel!(quit:)), &target, mtm));
    item.setMenu(Some(&menu));
    UI.with(|u| {
        *u.borrow_mut() = Some(Ui { item, status_line, pause_item, _target: target, config, badge: None, badge_label: None, pulse: None, pulse_on: false, pulse_tick: 0 })
    });
    refresh();
    // Report where the icon ended up once the menu bar has laid it out (it can be hidden when the
    // menu bar is full or a menu bar manager hides it).
    let check = block2::RcBlock::new(|_t: NonNull<NSTimer>| {
        let Some(mtm) = MainThreadMarker::new() else { return };
        UI.with(|u| {
            let guard = u.borrow();
            let Some(ui) = guard.as_ref() else { return };
            let msg = match ui.item.button(mtm).and_then(|b| b.window()) {
                Some(w) => {
                    let f = w.frame();
                    format!("ui: menu bar icon at x={:.0} y={:.0} {:.0}x{:.0} visible={}", f.origin.x, f.origin.y, f.size.width, f.size.height, w.isVisible())
                }
                None => "ui: menu bar icon has no window (hidden by the system?)".into(),
            };
            (ui.config.log)(&msg);
        });
    });
    let _ = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(2.0, false, &check) };
    Ok(())
}

fn refresh() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    UI.with(|u| {
        let guard = u.borrow();
        let Some(ui) = guard.as_ref() else { return };
        let paused = ui.config.paused.load(Ordering::Relaxed);
        ui.status_line.setTitle(&NSString::from_str(if paused { "Lens is paused: nothing is recorded" } else { "Lens is capturing" }));
        ui.pause_item.setTitle(&NSString::from_str(if paused { "Resume capture" } else { "Pause capture" }));
        if ui.pulse.is_none() {
            set_icon(&ui.item, if paused { ICON_PAUSED } else { ICON }, mtm);
        }
    });
}

fn toggle_pause() {
    let cb = UI.with(|u| {
        let guard = u.borrow();
        let ui = guard.as_ref()?;
        let now = !ui.config.paused.load(Ordering::Relaxed);
        ui.config.paused.store(now, Ordering::Relaxed);
        Some((ui.config.on_pause_changed.clone(), now))
    });
    if let Some((cb, now)) = cb {
        cb(now);
        sound(if now { "Submarine" } else { "Purr" }, 0.25);
    }
    refresh();
}

fn copy_link() {
    let link = UI.with(|u| u.borrow().as_ref().and_then(|ui| (ui.config.mcp_link)()));
    match link {
        Some(l) => {
            let pb = objc2_app_kit::NSPasteboard::generalPasteboard();
            pb.clearContents();
            pb.setString_forType(&NSString::from_str(&l), unsafe { objc2_app_kit::NSPasteboardTypeString });
            sound("Pop", 0.25);
        }
        None => sound("Basso", 0.3),
    }
}

/// Cocoa frame (bottom-left origin) of an Accessibility frame (top-left origin of the main screen).
fn cocoa_point_from_ax(x: f64, y_top: f64, mtm: MainThreadMarker) -> NSPoint {
    let main_h = NSScreen::screens(mtm).firstObject().map(|s| s.frame().size.height).unwrap_or(1000.0);
    NSPoint::new(x, main_h - y_top)
}

/// Shows or hides the writing badge. `field_frame` is the field's Accessibility frame (x, y, w, h)
/// when known; otherwise the badge sits next to the mouse pointer.
pub fn writing(on: bool, field_frame: Option<(f64, f64, f64, f64)>) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    UI.with(|u| {
        let mut guard = u.borrow_mut();
        let Some(ui) = guard.as_mut() else { return };
        if let Some(t) = ui.pulse.take() {
            t.invalidate();
        }
        ui.badge_label = None;
        if let Some(b) = ui.badge.take() {
            // Fade out, then remove.
            let fade = block2::RcBlock::new({
                let b = b.clone();
                move |ctx: NonNull<objc2_app_kit::NSAnimationContext>| {
                    unsafe { ctx.as_ref() }.setDuration(0.16);
                    let a: Retained<NSPanel> = unsafe { msg_send![&*b, animator] };
                    a.setAlphaValue(0.0);
                }
            });
            let done = block2::RcBlock::new(move || b.orderOut(None));
            objc2_app_kit::NSAnimationContext::runAnimationGroup_completionHandler(&fade, Some(&done));
        }
        if !on {
            drop(guard);
            return refresh();
        }
        // The aperture "blinks" (open, closed) while writing.
        let pulse = block2::RcBlock::new(|_t: NonNull<NSTimer>| {
            let Some(mtm) = MainThreadMarker::new() else { return };
            UI.with(|u| {
                if let Some(ui) = u.borrow_mut().as_mut() {
                    ui.pulse_on = !ui.pulse_on;
                    ui.pulse_tick += 1;
                    set_icon(&ui.item, if ui.pulse_on { ICON_BLINK } else { ICON }, mtm);
                    // "Lens is writing", then one, two, three dots, and around again.
                    if let Some(l) = &ui.badge_label {
                        l.setStringValue(&NSString::from_str(&format!("Lens is writing{}", ".".repeat(ui.pulse_tick % 4))));
                    }
                }
            });
        });
        ui.pulse = Some(unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.35, true, &pulse) });
        set_icon(&ui.item, ICON_BLINK, mtm);

        let (w, h) = (172.0, 30.0);
        let origin = match field_frame {
            // Top-right corner, inside the field.
            Some((x, y, fw, _fh)) => {
                let p = cocoa_point_from_ax(x + fw - w - 8.0, y + 6.0, mtm);
                NSPoint::new(p.x.max(x), p.y - h)
            }
            None => {
                let m = NSEvent::mouseLocation();
                NSPoint::new(m.x + 14.0, m.y - h - 14.0)
            }
        };
        let rect = NSRect::new(origin, NSSize::new(w, h));
        // Starts 8 pt lower and transparent, then rises and fades in.
        let start = NSRect::new(NSPoint::new(origin.x, origin.y - 8.0), NSSize::new(w, h));
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm), start,
            NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered, false,
        );
        panel.setLevel(3 as NSWindowLevel); // floating
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setIgnoresMouseEvents(true);
        unsafe { panel.setReleasedWhenClosed(false) };

        let boxv = NSBox::new(mtm);
        boxv.setBoxType(NSBoxType::Custom);
        boxv.setTitlePosition(NSTitlePosition::NoTitle);
        boxv.setCornerRadius(9.0);
        boxv.setBorderWidth(0.0);
        boxv.setFillColor(&NSColor::windowBackgroundColor());
        boxv.setContentViewMargins(NSSize::new(0.0, 0.0));
        boxv.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h)));
        let content = NSView::new(mtm);
        content.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h)));
        if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(ICON), None) {
            let iv = NSImageView::imageViewWithImage(&img, mtm);
            iv.setContentTintColor(Some(&NSColor::controlAccentColor()));
            iv.setFrame(NSRect::new(NSPoint::new(10.0, 6.0), NSSize::new(20.0, 18.0)));
            content.addSubview(&iv);
        }
        let label = NSTextField::labelWithString(&NSString::from_str("Lens is writing"), mtm);
        label.setFrame(NSRect::new(NSPoint::new(36.0, 6.0), NSSize::new(w - 44.0, 18.0)));
        content.addSubview(&label);
        boxv.setContentView(Some(&content));
        panel.setContentView(Some(&boxv));
        panel.setAlphaValue(0.0);
        panel.orderFrontRegardless();
        let rise = block2::RcBlock::new({
            let p = panel.clone();
            move |ctx: NonNull<objc2_app_kit::NSAnimationContext>| {
                unsafe { ctx.as_ref() }.setDuration(0.22);
                let a: Retained<NSPanel> = unsafe { msg_send![&*p, animator] };
                a.setAlphaValue(1.0);
                a.setFrame_display(rect, true);
            }
        });
        objc2_app_kit::NSAnimationContext::runAnimationGroup(&rise);
        ui.badge_label = Some(label.clone());
        ui.pulse_tick = 0;
        let f = rect;
        (ui.config.log)(&format!("ui: writing badge rising to x={:.0} y={:.0} visible={} (near {})", f.origin.x, f.origin.y,
            panel.isVisible(), if field_frame.is_some() { "the field" } else { "the pointer" }));
        ui.badge = Some(panel);
    });
}

/// True once `install` ran (fill uses it to decide whether to show the badge).
pub fn installed() -> bool {
    UI.with(|u| u.borrow().is_some())
}
