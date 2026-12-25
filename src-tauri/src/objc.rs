//! Changes the Objective-C classes of wry and tao at run time, where their
//! delegates leave something out or do it differently.

use std::ffi::CStr;

use objc2::ffi::{class_addMethod, class_replaceMethod};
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

/// Give `class` a method, in the place of the one that it may have. That one is
/// returned.
///
/// # Safety
///
/// As for [`add_method`].
pub(crate) unsafe fn set_method(
    class: &AnyClass,
    selector: Sel,
    function: *const (),
    types: &CStr,
) -> Option<Imp> {
    // SAFETY: a function pointer, as the caller promises.
    let implementation = unsafe { std::mem::transmute::<*const (), Imp>(function) };
    let class = std::ptr::from_ref(class).cast_mut();
    // SAFETY: a registered class; the runtime does its own locking.
    unsafe { class_replaceMethod(class, selector, implementation, types.as_ptr()) }
}
