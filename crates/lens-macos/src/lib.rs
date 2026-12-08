//! Lens's macOS adapter: Accessibility API reads and events behind `lens-core`'s platform traits.

pub mod ax;
pub mod fill;
pub mod reader;
pub mod source;
pub mod ui;
pub mod window;

pub use reader::MacReader;
pub use source::MacSignalSource;

use lens_core::platform::Reader;
use objc2_application_services::{kAXTrustedCheckOptionPrompt, AXIsProcessTrusted, AXIsProcessTrustedWithOptions};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFString, CFType};

/// Whether this process may use the Accessibility API. With `prompt`, macOS shows its
/// "would like to control this computer" dialog that points to System Settings.
pub fn is_trusted(prompt: bool) -> bool {
    if !prompt {
        // AXIsProcessTrusted can stay false for a running process after the user grants access,
        // so also probe a real call: it fails with kAXErrorAPIDisabled only while untrusted.
        return unsafe { AXIsProcessTrusted() } || probe_access();
    }
    let key: &CFString = unsafe { kAXTrustedCheckOptionPrompt };
    let value: &CFType = CFBoolean::new(true);
    let dict = CFDictionary::<CFString, CFType>::from_slices(&[key], &[value]);
    let untyped: &CFDictionary = unsafe { dict.cast_unchecked() };
    unsafe { AXIsProcessTrustedWithOptions(Some(untyped)) }
}

fn probe_access() -> bool {
    use objc2_application_services::{AXError, AXUIElement};
    let sys = unsafe { AXUIElement::new_system_wide() };
    unsafe { sys.set_messaging_timeout(0.5) };
    let mut v: *const CFType = std::ptr::null();
    let err = unsafe { sys.copy_attribute_value(&ax::cfstr("AXFocusedApplication"), std::ptr::NonNull::from(&mut v)) };
    if !v.is_null() {
        // Balance the copy.
        drop(unsafe { objc2_core_foundation::CFRetained::from_raw(std::ptr::NonNull::new_unchecked(v as *mut CFType)) });
    }
    err == AXError::Success
}

/// A text dump of the frontmost window, for debugging what the Accessibility tree exposes.
/// `allowed` is the privacy filter's app check; denied apps are not dumped.
pub fn dump_frontmost(allowed: &dyn Fn(&str) -> bool) -> String {
    let r = MacReader::new();
    let Some(app) = r.frontmost() else { return "no frontmost app".into() };
    let mut out = format!("app={} pid={} trusted={}\n", app.bundle_id, app.pid, is_trusted(false));
    if !allowed(&app.bundle_id) {
        out += "app is not allowed by the privacy filter; nothing dumped\n";
        return out;
    }
    let app_el = r.app_element(app.pid);
    let Some(win) = r.focused_window(&app_el) else { return out + "no focused window\n" };
    let n = &r.names;
    let get = |name| ax::string_attr(&win, name).unwrap_or_else(|| "-".into());
    out += &format!(
        "window title={} desc={} id={} roledesc={} subrole={}\nprivate={} addressBar={}\n",
        get(&n.title), get(&n.description), get(&n.identifier), get(&n.role_description), get(&n.subrole),
        r.is_private_window(&win, &app.bundle_id), r.address_bar_url(&win).unwrap_or_else(|| "-".into())
    );
    if let Some(f) = ax::element_attr(&app_el, &n.focused_element) {
        let fi = r.focus_info(&f);
        out += &format!("focused role={} subrole={} name={} path={}\n", fi.role, fi.subrole.unwrap_or_default(), fi.name.unwrap_or_default(), fi.path);
    }
    out + &r.dump(&win, 14, 900)
}
