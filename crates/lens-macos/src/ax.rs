//! Small safe wrappers over the Accessibility C API (via objc2-application-services).
//! Every call is synchronous IPC to the target app, bounded by the element's messaging timeout.

use objc2_application_services::{AXCopyMultipleAttributeOptions, AXError, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFArray, CFBoolean, CFRetained, CFString, CFType, CFURL};
use std::ptr::NonNull;

pub fn cfstr(s: &str) -> CFRetained<CFString> {
    CFString::from_str(s)
}

pub fn attr(el: &AXUIElement, name: &CFString) -> Option<CFRetained<CFType>> {
    let mut v: *const CFType = std::ptr::null();
    let err = unsafe { el.copy_attribute_value(name, NonNull::from(&mut v)) };
    if err != AXError::Success || v.is_null() {
        return None;
    }
    // Copy semantics: we own the returned reference.
    Some(unsafe { CFRetained::from_raw(NonNull::new_unchecked(v as *mut CFType)) })
}

pub fn as_string(v: &CFType) -> Option<String> {
    v.downcast_ref::<CFString>().map(|s| s.to_string())
}

pub fn string_attr(el: &AXUIElement, name: &CFString) -> Option<String> {
    attr(el, name).and_then(|v| as_string(&v))
}

pub fn as_element(v: CFRetained<CFType>) -> Option<CFRetained<AXUIElement>> {
    v.downcast::<AXUIElement>().ok()
}

pub fn element_attr(el: &AXUIElement, name: &CFString) -> Option<CFRetained<AXUIElement>> {
    attr(el, name).and_then(as_element)
}

pub fn as_elements(v: &CFType) -> Vec<CFRetained<AXUIElement>> {
    let Some(arr) = v.downcast_ref::<CFArray>() else { return vec![] };
    let arr: &CFArray<CFType> = unsafe { arr.cast_unchecked() };
    arr.iter().filter_map(as_element).collect()
}

pub fn elements_attr(el: &AXUIElement, name: &CFString) -> Vec<CFRetained<AXUIElement>> {
    attr(el, name).map(|v| as_elements(&v)).unwrap_or_default()
}

pub fn as_url(v: &CFType) -> Option<String> {
    if let Some(u) = v.downcast_ref::<CFURL>() {
        #[allow(deprecated)]
        return objc2_core_foundation::CFURLGetString(u).map(|s| s.to_string());
    }
    as_string(v)
}

/// A boolean attribute; `None` when the element does not report it.
pub fn bool_attr(el: &AXUIElement, name: &CFString) -> Option<bool> {
    attr(el, name).and_then(|v| v.downcast_ref::<CFBoolean>().map(|b| b.as_bool()))
}

pub fn set_bool(el: &AXUIElement, name: &CFString, value: bool) -> AXError {
    unsafe { el.set_attribute_value(name, CFBoolean::new(value)) }
}

pub fn pid(el: &AXUIElement) -> Option<i32> {
    let mut p: libc_pid = 0;
    let err = unsafe { el.pid(NonNull::from(&mut p)) };
    (err == AXError::Success).then_some(p)
}

#[allow(non_camel_case_types)]
type libc_pid = i32;

/// Fetches several attributes in one IPC round trip. Missing or failed ones come back as None.
pub fn many(el: &AXUIElement, names: &CFArray<CFString>) -> Vec<Option<CFRetained<CFType>>> {
    let n = names.len();
    let mut out: *const CFArray = std::ptr::null();
    let untyped: &CFArray = unsafe { names.cast_unchecked() };
    let err = unsafe { el.copy_multiple_attribute_values(untyped, AXCopyMultipleAttributeOptions(0), NonNull::from(&mut out)) };
    if err != AXError::Success || out.is_null() {
        return (0..n).map(|i| names.get(i).and_then(|name| attr(el, &name))).collect();
    }
    let values: CFRetained<CFArray> = unsafe { CFRetained::from_raw(NonNull::new_unchecked(out as *mut CFArray)) };
    let values: &CFArray<CFType> = unsafe { values.cast_unchecked() };
    (0..n)
        .map(|i| {
            let v = values.get(i)?;
            // Per-attribute errors come back as AXValue of type kAXValueAXErrorType.
            if let Some(ax) = v.downcast_ref::<AXValue>()
                && unsafe { ax.r#type() } == AXValueType::AXError {
                    return None;
                }
            if v.downcast_ref::<objc2_core_foundation::CFNull>().is_some() {
                return None;
            }
            Some(v)
        })
        .collect()
}

/// The element's on-screen frame (x, y, width, height) in Accessibility coordinates (top-left origin).
pub fn frame(el: &AXUIElement) -> Option<(f64, f64, f64, f64)> {
    use objc2_core_foundation::{CGPoint, CGSize};
    let pos = attr(el, &cfstr("AXPosition"))?;
    let size = attr(el, &cfstr("AXSize"))?;
    let pos = pos.downcast_ref::<AXValue>()?;
    let size = size.downcast_ref::<AXValue>()?;
    let mut p = CGPoint::new(0.0, 0.0);
    let mut s = CGSize::new(0.0, 0.0);
    let ok = unsafe {
        pos.value(AXValueType::CGPoint, NonNull::from(&mut p).cast()) && size.value(AXValueType::CGSize, NonNull::from(&mut s).cast())
    };
    (ok && s.width > 0.0 && s.height > 0.0).then_some((p.x, p.y, s.width, s.height))
}
