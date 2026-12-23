//! Fill action on macOS: a global hotkey (Carbon RegisterEventHotKey, no extra permission), the
//! focused field read through Accessibility, a draft from the generator on a worker thread, then
//! insertion into the same field: Accessibility (AXSelectedText) first, clipboard paste as fallback,
//! each verified by re-reading the field. Nothing is ever sent; the person reviews and edits.
//!
//! All UI and Accessibility work runs on the main thread.

use crate::ax;
use crate::reader::MacReader;
use block2::RcBlock;
use lens_core::config::CaptureSettings;
use lens_core::fill::{FieldTarget, Hotkey, Modifier};
use lens_core::platform::Reader;
use lens_core::privacy::EDITABLE_ROLES;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardTypeString, NSPasteboardWriting};
use objc2_application_services::{AXError, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_foundation::{NSArray, NSData, NSOperationQueue, NSString, NSTimer};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Instant;

/// Produces the draft for a field (runs on a worker thread). Returns the text and metadata to log.
pub type Generator = Arc<dyn Fn(&FieldTarget) -> Result<(String, Value), String> + Send + Sync>;
/// Receives one outcome record per fill (main thread).
pub type Sink = Arc<dyn Fn(&Value) + Send + Sync>;
pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;
/// True for apps the fill must never touch (privacy denylist).
pub type Denied = Arc<dyn Fn(&str) -> bool + Send + Sync>;

struct Target {
    pid: i32,
    element: CFRetained<AXUIElement>,
    field: FieldTarget,
    started: Instant,
}

struct State {
    reader: MacReader,
    generator: Generator,
    sink: Sink,
    log: LogFn,
    denied: Denied,
    pending: Option<Target>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

// ---- Carbon hotkey ----

#[repr(C)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[repr(C)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

type HandlerFn = extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i32;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> *mut c_void;
    fn InstallEventHandler(target: *mut c_void, handler: HandlerFn, num_types: u32, list: *const EventTypeSpec,
                           user_data: *mut c_void, out_ref: *mut *mut c_void) -> i32;
    fn RegisterEventHotKey(key_code: u32, modifiers: u32, id: EventHotKeyID, target: *mut c_void, options: u32,
                           out_ref: *mut *mut c_void) -> i32;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreateKeyboardEvent(source: *const c_void, keycode: u16, key_down: bool) -> *mut c_void;
    fn CGEventSetFlags(event: *mut c_void, flags: u64);
    fn CGEventPost(tap: u32, event: *mut c_void);
    fn CFRelease(cf: *const c_void);
}

const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const K_EVENT_HOT_KEY_PRESSED: u32 = 5;

/// macOS virtual key codes (kVK_ANSI_*), which follow the physical US layout.
fn key_code(key: &str) -> Option<u32> {
    let code = match key {
        "a" => 0x00, "s" => 0x01, "d" => 0x02, "f" => 0x03, "h" => 0x04, "g" => 0x05, "z" => 0x06, "x" => 0x07,
        "c" => 0x08, "v" => 0x09, "b" => 0x0B, "q" => 0x0C, "w" => 0x0D, "e" => 0x0E, "r" => 0x0F, "y" => 0x10,
        "t" => 0x11, "1" => 0x12, "2" => 0x13, "3" => 0x14, "4" => 0x15, "6" => 0x16, "5" => 0x17, "9" => 0x19,
        "7" => 0x1A, "8" => 0x1C, "0" => 0x1D, "o" => 0x1F, "u" => 0x20, "i" => 0x22, "p" => 0x23, "return" => 0x24,
        "l" => 0x25, "j" => 0x26, "k" => 0x28, "n" => 0x2D, "m" => 0x2E, "tab" => 0x30, "space" => 0x31,
        _ => return None,
    };
    Some(code)
}

fn carbon_modifiers(mods: &[Modifier]) -> u32 {
    mods.iter().map(|m| match m {
        Modifier::Command => 0x0100,
        Modifier::Shift => 0x0200,
        Modifier::Option => 0x0800,
        Modifier::Control => 0x1000,
    }).sum()
}

extern "C" fn on_hotkey(_call: *mut c_void, _event: *mut c_void, _user: *mut c_void) -> i32 {
    trigger();
    0
}

/// Registers the hotkey and the handler state. Must run on the main thread before the run loop.
pub fn install(hotkey: &str, generator: Generator, sink: Sink, denied: Denied, log: LogFn) -> Result<(), String> {
    objc2::MainThreadMarker::new().ok_or("fill must be installed on the main thread")?;
    let hk = Hotkey::parse(hotkey)?;
    let code = key_code(&hk.key).ok_or(format!("no key code for '{}'", hk.key))?;
    STATE.with(|s| {
        *s.borrow_mut() = Some(State { reader: MacReader::new(), generator, sink, log: log.clone(), denied, pending: None })
    });
    unsafe {
        let target = GetApplicationEventTarget();
        let spec = EventTypeSpec { event_class: K_EVENT_CLASS_KEYBOARD, event_kind: K_EVENT_HOT_KEY_PRESSED };
        let mut handler_ref = std::ptr::null_mut();
        let err = InstallEventHandler(target, on_hotkey, 1, &spec, std::ptr::null_mut(), &mut handler_ref);
        if err != 0 {
            return Err(format!("InstallEventHandler failed: {err}"));
        }
        let mut hotkey_ref = std::ptr::null_mut();
        let id = EventHotKeyID { signature: u32::from_be_bytes(*b"LNSf"), id: 1 };
        let err = RegisterEventHotKey(code, carbon_modifiers(&hk.modifiers), id, target, 0, &mut hotkey_ref);
        if err != 0 {
            return Err(format!("RegisterEventHotKey({hotkey}) failed: {err} (taken by another app?)"));
        }
    }
    log(&format!("fill: hotkey {hotkey} registered"));
    Ok(())
}

/// Quiet feedback sounds: Bottle (bloop) on start, Tink (bleep) when the text is in, Basso on error.
fn sound(name: &str) {
    crate::ui::sound(name, if name == "Basso" { 0.35 } else { 0.3 });
}

fn settable(el: &AXUIElement, name: &str) -> bool {
    let mut ok: u8 = 0;
    let err = unsafe { el.is_attribute_settable(&ax::cfstr(name), NonNull::from(&mut ok)) };
    err == AXError::Success && ok != 0
}

fn field_value(el: &AXUIElement) -> Option<String> {
    ax::string_attr(el, &ax::cfstr("AXValue"))
}

/// Starts a fill for the focused field (hotkey, or `lens fill` through the daemon).
pub fn trigger() {
    STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(st) = guard.as_mut() else { return };
        if st.pending.is_some() {
            (st.log)("fill: already running; ignored");
            return;
        }
        let refuse = |st: &State, why: &str| {
            (st.log)(&format!("fill: {why}"));
            (st.sink)(&json!({ "ok": false, "error": why }));
            sound("Basso");
        };
        let Some(app) = st.reader.frontmost() else { return refuse(st, "no frontmost app") };
        if (st.denied)(&app.bundle_id) {
            return refuse(st, &format!("{} is on the privacy denylist", app.bundle_id));
        }
        let app_el = st.reader.app_element(app.pid);
        let Some(el) = ax::element_attr(&app_el, &st.reader.names.focused_element) else {
            return refuse(st, "no focused element");
        };
        let focus = st.reader.focus_info(&el);
        if focus.role == "AXSecureTextField" || focus.subrole.as_deref() == Some("AXSecureTextField") {
            return refuse(st, "focused field is a password field");
        }
        let editable = EDITABLE_ROLES.contains(&focus.role.as_str()) || settable(&el, "AXValue") || settable(&el, "AXSelectedText");
        if !editable {
            return refuse(st, &format!("focused element is not editable ({})", focus.role));
        }
        let limits = lens_core::platform::Limits { max_nodes: 1500, ..CaptureSettings::default().limits() };
        let read = st.reader.read_window(&app, &limits).unwrap_or_default();
        let field = FieldTarget {
            app_name: app.name.clone(),
            bundle_id: app.bundle_id.clone(),
            window_title: read.title,
            url: read.url,
            role: focus.role.clone(),
            name: focus.name.clone(),
            value: field_value(&el).unwrap_or_default(),
        };
        (st.log)(&format!("fill: started in {} ({}), field chars={}", app.bundle_id, focus.role, field.value.chars().count()));
        sound("Bottle"); // the "bloop" as the badge pops up
        crate::ui::writing(true, ax::frame(&el));
        let generator = st.generator.clone();
        let job = field.clone();
        st.pending = Some(Target { pid: app.pid, element: el, field, started: Instant::now() });
        std::thread::spawn(move || {
            let result = generator(&job);
            let done = RcBlock::new(move || finish(result.clone()));
            unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&done) };
        });
    });
}

fn head(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(24).collect()
}

/// What to do once a draft was inserted and the field read again (`after`: None when it has no value).
#[derive(Debug, PartialEq)]
enum Check { Landed, Unknown, Missing }

fn check(before: &str, after: Option<&str>, draft: &str) -> Check {
    match after {
        None => Check::Unknown,
        Some(_) if landed(before, after, draft) => Check::Landed,
        Some(_) => Check::Missing,
    }
}

fn landed(before: &str, after: Option<&str>, draft: &str) -> bool {
    let Some(after) = after else { return false };
    let norm = after.split_whitespace().collect::<Vec<_>>().join(" ");
    norm.contains(&head(draft)) || after.chars().count() >= before.chars().count() + draft.trim().chars().count() * 4 / 5
}

/// Whitespace-insensitive: fields may add or fold line breaks.
fn same_text(a: &str, b: &str) -> bool {
    a.split_whitespace().eq(b.split_whitespace())
}

/// Selects all text in the field through accessibility (an AXSelectedTextRange over the whole value).
fn select_all(el: &AXUIElement) -> bool {
    #[repr(C)]
    struct Range { location: isize, length: isize }
    let len = field_value(el).map_or(0, |v| v.encode_utf16().count());
    let range = Range { location: 0, length: len as isize };
    let Some(value) = (unsafe { AXValue::new(AXValueType::CFRange, NonNull::from(&range).cast()) }) else { return false };
    let err = unsafe { el.set_attribute_value(&ax::cfstr("AXSelectedTextRange"), &value) };
    err == AXError::Success
}

/// Whether to try the accessibility insert before pasting. Some apps (WhatsApp) answer that it worked
/// and do nothing, and their empty box has no value at all: with nothing to check the insert against,
/// paste right away. Trying both unchecked could write the draft twice.
fn insert_first(value: Option<&str>) -> bool {
    value.is_some()
}

/// Puts `draft` in place of the field's whole text (the user's hint): select all, then insert like
/// typing; if the field does not end up holding exactly the draft, select all again (Cmd+A when
/// accessibility cannot) and paste. If that fails too, the draft stays on the clipboard.
fn replace_field(st: &State, t: &Target, draft: &str, record: impl Fn(&str, bool) -> Value) {
    if select_all(&t.element) {
        let err = unsafe { t.element.set_attribute_value(&ax::cfstr("AXSelectedText"), &CFString::from_str(draft)) };
        let after = field_value(&t.element);
        if err == AXError::Success && after.as_deref().is_some_and(|a| same_text(a, draft)) {
            (st.log)(&format!("fill: replaced the hint with {} chars via accessibility", draft.chars().count()));
            (st.sink)(&record("accessibility-replace", true));
            return sound("Tink");
        }
    }
    let saved = save_clipboard();
    set_clipboard_text(draft);
    let our_change = NSPasteboard::generalPasteboard().changeCount();
    if !select_all(&t.element) {
        command_key(0x00); // Cmd+A inside the focused field
    }
    paste();
    let element = t.element.clone();
    let draft = draft.to_string();
    let sink = st.sink.clone();
    let log = st.log.clone();
    let rec = record("paste-replace", false);
    let check = RcBlock::new(move |_t: NonNull<NSTimer>| {
        let after = field_value(&element);
        let ok = after.as_deref().is_some_and(|a| same_text(a, &draft));
        let mut r = rec.clone();
        r["verified"] = json!(ok);
        // Unless it is seen in the field, the draft stays on the clipboard so it can be pasted by hand.
        if ok && NSPasteboard::generalPasteboard().changeCount() == our_change {
            restore_clipboard(&saved);
        }
        log(&format!("fill: pasted {} chars over the hint (verified={ok})", draft.chars().count()));
        sink(&r);
        sound(if ok { "Tink" } else if after.is_none() { "Glass" } else { "Basso" });
    });
    let _ = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.6, false, &check) };
}

fn finish(result: Result<(String, Value), String>) {
    STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(st) = guard.as_mut() else { return };
        let Some(t) = st.pending.take() else { return };
        crate::ui::writing(false, None);
        let ms = t.started.elapsed().as_millis();
        let (draft, meta) = match result {
            Ok((d, _)) if d.trim().is_empty() => {
                (st.log)("fill: empty draft");
                (st.sink)(&json!({ "ok": false, "error": "empty draft", "ms": ms }));
                return sound("Basso");
            }
            Ok(v) => v,
            Err(e) => {
                (st.log)(&format!("fill: {e}"));
                (st.sink)(&json!({ "ok": false, "error": e, "ms": ms }));
                return sound("Basso");
            }
        };
        let record = |method: &str, verified: bool| json!({
            "ok": true, "method": method, "verified": verified, "ms": ms, "chars": draft.chars().count(),
            "app": t.field.app_name, "bundle_id": t.field.bundle_id, "title": t.field.window_title, "meta": meta,
            // Kept in the local database (like typed text) so the draft can be compared with what was sent.
            "field_before": t.field.value, "draft": draft,
        });

        // Same app and same field as when the hotkey was pressed? Otherwise leave the draft on the clipboard.
        let still_there = st.reader.frontmost().is_some_and(|a| a.pid == t.pid)
            && ax::element_attr(&st.reader.app_element(t.pid), &st.reader.names.focused_element)
                .is_some_and(|cur| { let target: &AXUIElement = &t.element; &*cur == target });
        if !still_there {
            set_clipboard_text(&draft);
            (st.log)("fill: focus moved; draft left on the clipboard");
            (st.sink)(&record("clipboard", false));
            return sound("Glass");
        }

        // The field held a hint: the draft is the whole message and replaces the field's text.
        if meta["replace_field"] == true {
            return replace_field(st, &t, &draft, record);
        }

        // 1) Accessibility insert at the cursor (replaces a selection, like typing would).
        if insert_first(field_value(&t.element).as_deref()) {
            let err = unsafe { t.element.set_attribute_value(&ax::cfstr("AXSelectedText"), &CFString::from_str(&draft)) };
            let after = field_value(&t.element);
            if err == AXError::Success && check(&t.field.value, after.as_deref(), &draft) == Check::Landed {
                (st.log)(&format!("fill: inserted {} chars via accessibility in {ms} ms", draft.chars().count()));
                (st.sink)(&record("accessibility", true));
                return sound("Tink");
            }
        }

        // 2) Clipboard paste, then restore the clipboard and check the field.
        let saved = save_clipboard();
        set_clipboard_text(&draft);
        let our_change = NSPasteboard::generalPasteboard().changeCount();
        paste();
        let element = t.element.clone();
        let before = t.field.value.clone();
        let sink = st.sink.clone();
        let log = st.log.clone();
        let rec = record("paste", false);
        let check = RcBlock::new(move |_t: NonNull<NSTimer>| {
            let after = field_value(&element);
            let seen = check(&before, after.as_deref(), &draft);
            let mut r = rec.clone();
            r["verified"] = json!(seen == Check::Landed);
            // Unless it is seen in the field, the draft stays on the clipboard so it can be pasted by
            // hand. Restore only if nobody copied something else in the meantime.
            if seen == Check::Landed && NSPasteboard::generalPasteboard().changeCount() == our_change {
                restore_clipboard(&saved);
            }
            log(&format!("fill: pasted {} chars (verified={})", draft.chars().count(), r["verified"]));
            sink(&r);
            sound(match seen { Check::Landed => "Tink", Check::Unknown => "Glass", Check::Missing => "Basso" });
        });
        let _ = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.6, false, &check) };
    });
}

// ---- clipboard and paste ----

type Saved = Vec<Vec<(Retained<NSString>, Retained<NSData>)>>;

fn save_clipboard() -> Saved {
    let pb = NSPasteboard::generalPasteboard();
    let Some(items) = pb.pasteboardItems() else { return vec![] };
    items.iter().map(|item| {
        item.types().iter().filter_map(|ty| item.dataForType(&ty).map(|d| (ty.clone(), d))).collect()
    }).collect()
}

fn restore_clipboard(saved: &Saved) {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    if saved.is_empty() {
        return;
    }
    let items: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = saved.iter().map(|entries| {
        let item = NSPasteboardItem::new();
        for (ty, data) in entries {
            item.setData_forType(data, ty);
        }
        ProtocolObject::from_retained(item)
    }).collect();
    pb.writeObjects(&NSArray::from_retained_slice(&items));
}

fn set_clipboard_text(s: &str) {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    pb.setString_forType(&NSString::from_str(s), unsafe { NSPasteboardTypeString });
}

/// Posts Command+V to the frontmost app (needs the Accessibility permission Lens already has).
fn paste() {
    command_key(0x09); // V
}

fn command_key(code: u16) {
    const FLAG_CMD: u64 = 0x0010_0000;
    unsafe {
        for down in [true, false] {
            let ev = CGEventCreateKeyboardEvent(std::ptr::null(), code, down);
            if ev.is_null() {
                continue;
            }
            CGEventSetFlags(ev, FLAG_CMD);
            CGEventPost(0, ev);
            CFRelease(ev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DRAFT: &str = "Thanks! First, I'd love to hear how you organized the summit.";

    #[test]
    fn a_box_with_no_value_after_the_insert_is_never_taken_for_success() {
        // WhatsApp: the insert "succeeds", the empty box still has no value.
        assert_eq!(check("", None, DRAFT), Check::Unknown);
        assert!(!insert_first(None), "nothing to check against: paste, and only once");
        assert!(insert_first(Some("")) && insert_first(Some("Hi ")));
    }

    #[test]
    fn a_draft_seen_in_the_box_landed_and_an_unchanged_box_did_not() {
        assert_eq!(check("", Some(DRAFT), DRAFT), Check::Landed);
        assert_eq!(check("Hi Anna,\n", Some(&format!("Hi Anna,\n{DRAFT}")), DRAFT), Check::Landed);
        assert_eq!(check("\n", Some("\n"), DRAFT), Check::Missing);
        assert_eq!(check("Hi Anna,", Some("Hi Anna,"), DRAFT), Check::Missing);
    }
}
