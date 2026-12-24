//! Changes the Objective-C classes of wry and tao at run time, where their
//! delegates leave something out.

use std::ffi::CStr;

use objc2::ffi::class_addMethod;
use objc2::runtime::{AnyClass, Imp, Sel};

/// Add a method unless `class` already has it.
///
/// # Safety
///
/// `function` must be an `extern "C-unwind"` function whose arguments are what
/// `selector` is called with, and `types` must be its type encoding.
pub(crate) unsafe fn add_method(
    class: &AnyClass,
    selector: Sel,
    function: *const (),
    types: &CStr,
) {
    // SAFETY: a function pointer, as the caller promises.
    let implementation = unsafe { std::mem::transmute::<*const (), Imp>(function) };
    let class = std::ptr::from_ref(class).cast_mut();
    // SAFETY: a registered class; the runtime does its own locking.
    let added = unsafe { class_addMethod(class, selector, implementation, types.as_ptr()) };
    if !added.as_bool() {
        tracing::debug!(target: "hook", "[objc] {selector} exists already");
    }
}

/// Put `function` in the place of a method that `class` has.
///
/// # Safety
///
/// `function` must be an `extern "C-unwind"` function whose arguments are what
/// `selector` is called with.
pub(crate) unsafe fn replace_method(class: &AnyClass, selector: Sel, function: *const ()) {
    let Some(method) = class.instance_method(selector) else {
        tracing::warn!(target: "hook", "[objc] {} has no {selector}", class.name().to_string_lossy());
        return;
    };
    // SAFETY: a function pointer with the method's signature, as the caller
    // promises.
    unsafe { method.set_implementation(std::mem::transmute::<*const (), Imp>(function)) };
}
