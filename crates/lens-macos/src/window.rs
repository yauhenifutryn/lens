//! The dashboard as a real Lens window (a WebKit view on the local dashboard server), opened from
//! the menu bar or by `lens dashboard`, plus app icons for its timeline.
//!
//! While the window is open Lens shows in the Dock and the app switcher; closing it puts Lens
//! back in the menu bar only. The window's menu has no Quit item, so ⌘Q cannot stop capture.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::{sel, AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSBitmapImageFileType, NSBitmapImageRep,
    NSCompositingOperation, NSDeviceRGBColorSpace, NSGraphicsContext, NSImage, NSMenu, NSMenuItem, NSWindow,
    NSWindowStyleMask, NSWindowWillCloseNotification, NSWorkspace,
};
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSNotificationCenter, NSOperationQueue, NSPoint, NSRect, NSSize,
    NSString, NSURLRequest, NSURL,
};
use objc2_web_kit::{WKWebView, WKWebViewConfiguration};
use std::cell::RefCell;
use std::ptr::NonNull;

/// Posted by `lens dashboard` and observed by the daemon.
const OPEN_REQUEST: &str = "local.lens.openDashboard";

struct Open {
    window: Retained<NSWindow>,
    web: Retained<WKWebView>,
}

thread_local! {
    static WINDOW: RefCell<Option<Open>> = const { RefCell::new(None) };
}

fn item(title: &str, action: Sel, key: &str, mtm: MainThreadMarker) -> Retained<NSMenuItem> {
    // A nil target sends the action down the responder chain (the focused web view).
    unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(title), Some(action), &NSString::from_str(key)) }
}

fn submenu(title: &str, items: Vec<Retained<NSMenuItem>>, mtm: MainThreadMarker) -> Retained<NSMenuItem> {
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
    for i in items {
        menu.addItem(&i);
    }
    let holder = NSMenuItem::new(mtm);
    holder.setSubmenu(Some(&menu));
    holder
}

/// Edit shortcuts for the search box, reload and close. Deliberately no Quit.
fn main_menu(mtm: MainThreadMarker) -> Retained<NSMenu> {
    let bar = NSMenu::new(mtm);
    bar.addItem(&submenu("Lens", vec![item("Close Window", sel!(performClose:), "w", mtm)], mtm));
    bar.addItem(&submenu(
        "Edit",
        vec![
            item("Undo", sel!(undo:), "z", mtm),
            item("Cut", sel!(cut:), "x", mtm),
            item("Copy", sel!(copy:), "c", mtm),
            item("Paste", sel!(paste:), "v", mtm),
            item("Select All", sel!(selectAll:), "a", mtm),
        ],
        mtm,
    ));
    bar.addItem(&submenu("View", vec![item("Reload", sel!(reload:), "r", mtm)], mtm));
    bar
}

fn bring_forward(window: &NSWindow, mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    app.setMainMenu(Some(&main_menu(mtm)));
    window.makeKeyAndOrderFront(None);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
}

/// Shows the dashboard window at `url`, creating it the first time. Main thread only.
pub fn show_dashboard(url: &str) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let reused = WINDOW.with(|w| {
        w.borrow().as_ref().map(|o| {
            let _ = unsafe { o.web.reload() };
            bring_forward(&o.window, mtm);
        })
    });
    if reused.is_some() {
        return;
    }
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1180.0, 820.0));
    let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable | NSWindowStyleMask::Resizable;
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), frame, style, NSBackingStoreType::Buffered, false)
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str("Lens"));
    window.setMinSize(NSSize::new(760.0, 520.0));
    window.setFrameAutosaveName(&NSString::from_str("LensDashboard"));
    let config = unsafe { WKWebViewConfiguration::new(mtm) };
    let web = unsafe { WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &config) };
    window.setContentView(Some(&web));
    if let Some(u) = NSURL::URLWithString(&NSString::from_str(url)) {
        let _ = unsafe { web.loadRequest(&NSURLRequest::requestWithURL(&u)) };
    }
    if !window.setFrameUsingName(&NSString::from_str("LensDashboard")) {
        window.center();
    }
    // Back to menu bar only when the window closes.
    let closing = RcBlock::new(move |_n: NonNull<NSNotification>| {
        if let Some(mtm) = MainThreadMarker::new() {
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        }
    });
    let token = unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(NSWindowWillCloseNotification),
            Some(&window),
            None,
            &closing,
        )
    };
    std::mem::forget(token);
    bring_forward(&window, mtm);
    WINDOW.with(|w| *w.borrow_mut() = Some(Open { window, web }));
}

/// Calls `open` on the main thread whenever `lens dashboard` asks the daemon for the window.
pub fn listen_for_open_requests(open: impl Fn() + 'static) {
    let block = RcBlock::new(move |_n: NonNull<NSNotification>| open());
    let token = unsafe {
        NSDistributedNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(&NSString::from_str(OPEN_REQUEST)),
            None,
            Some(&NSOperationQueue::mainQueue()),
            &block,
        )
    };
    std::mem::forget(token);
}

/// Asks a running daemon to show its dashboard window.
pub fn request_open() {
    unsafe {
        NSDistributedNotificationCenter::defaultCenter().postNotificationName_object_userInfo_deliverImmediately(
            &NSString::from_str(OPEN_REQUEST),
            None,
            None,
            true,
        )
    };
}

/// The installed app's icon as a `px`-square PNG, or None when no app has this bundle id.
pub fn app_icon_png(bundle_id: &str, px: usize) -> Option<Vec<u8>> {
    objc2::rc::autoreleasepool(|_| {
        let ws = NSWorkspace::sharedWorkspace();
        let url = ws.URLForApplicationWithBundleIdentifier(&NSString::from_str(bundle_id))?;
        let path = url.path()?;
        png(&ws.iconForFile(&path), px)
    })
}

/// The menu bar's SF Symbol (Lens's logo) as a black-on-transparent PNG, for tinting with a CSS mask.
pub fn symbol_png(name: &str, px: usize) -> Option<Vec<u8>> {
    objc2::rc::autoreleasepool(|_| {
        let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), None)?;
        png(&image, px)
    })
}

/// Draws `image` into a `px`-square bitmap, keeping its aspect ratio, and encodes it as PNG.
fn png(image: &NSImage, px: usize) -> Option<Vec<u8>> {
    let n = px as isize;
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            n,
            n,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            0,
            0,
        )
    }?;
    let ctx = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&ctx));
    let side = px as f64;
    let size = image.size();
    let scale = if size.width > 0.0 && size.height > 0.0 { side / size.width.max(size.height) } else { 1.0 };
    let (w, h) = (size.width * scale, size.height * scale);
    image.drawInRect_fromRect_operation_fraction(
        NSRect::new(NSPoint::new((side - w) / 2.0, (side - h) / 2.0), NSSize::new(w, h)),
        NSRect::ZERO,
        NSCompositingOperation::SourceOver,
        1.0,
    );
    ctx.flushGraphics();
    NSGraphicsContext::restoreGraphicsState_class();
    let data = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &objc2_foundation::NSDictionary::new()) }?;
    Some(data.to_vec())
}
