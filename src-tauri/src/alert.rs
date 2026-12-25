//! `NSAlert`, the message box behind every dialog on macOS.

use std::cell::Cell;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::MainThreadOnly;
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSFont, NSFontAttributeName, NSImage, NSLinkAttributeName,
    NSModalResponse, NSTextField, NSWindow,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSMutableAttributedString, NSRange, NSString, NSURL,
};

/// A message box. Return presses the first of `buttons`, and Escape the last
/// one if there are several.
pub(crate) fn new(
    mtm: MainThreadMarker,
    title: &str,
    message: &str,
    buttons: &[&str],
) -> Retained<NSAlert> {
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(message));
    for (i, title) in buttons.iter().enumerate() {
        let button = alert.addButtonWithTitle(&NSString::from_str(title));
        if i > 0 && i + 1 == buttons.len() {
            button.setKeyEquivalent(ns_string!("\u{1b}"));
        }
    }
    alert
}

/// [`new`], but Return presses nothing.
pub(crate) fn without_default(
    mtm: MainThreadMarker,
    title: &str,
    message: &str,
    buttons: &[&str],
) -> Retained<NSAlert> {
    let alert = new(mtm, title, message, buttons);
    if let Some(first) = alert.buttons().firstObject() {
        first.setKeyEquivalent(ns_string!(""));
    }
    alert
}

/// Show an SF Symbol in place of the app's icon.
pub(crate) fn set_symbol(alert: &NSAlert, name: &str) {
    let symbol = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(name),
        None,
    );
    if let Some(symbol) = symbol {
        // SAFETY: a plain setter.
        unsafe { alert.setIcon(Some(&symbol)) };
    }
}

/// Put a link below the message. It opens in the user's browser.
pub(crate) fn add_link(alert: &NSAlert, text: &str, url: &str) {
    let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) else {
        return;
    };
    let text = NSMutableAttributedString::from_nsstring(&NSString::from_str(text));
    let whole = NSRange::new(0, text.length());
    let font = NSFont::systemFontOfSize(NSFont::smallSystemFontSize());
    // SAFETY: these are the types that the two attributes have.
    unsafe {
        text.addAttribute_value_range(NSLinkAttributeName, &url, whole);
        text.addAttribute_value_range(NSFontAttributeName, &font, whole);
    }
    let link = NSTextField::labelWithAttributedString(&text, alert.mtm());
    // A label only follows its links if it is both.
    link.setSelectable(true);
    link.setAllowsEditingTextAttributes(true);
    alert.setAccessoryView(Some(&link));
}

/// Show the message box in the middle of the screen and wait for its answer:
/// true when the first button was pressed.
pub(crate) fn run(alert: &NSAlert) -> bool {
    choose(alert) == 0
}

/// [`run`] for more than two buttons: the number of the one that was pressed.
pub(crate) fn choose(alert: &NSAlert) -> isize {
    alert.runModal() - NSAlertFirstButtonReturn
}

/// Show the message box on `window` while the other windows go on. `answer`
/// gets to know whether the first button was pressed.
pub(crate) fn show_on(alert: &NSAlert, window: &NSWindow, answer: impl FnOnce(bool) + 'static) {
    // A question nobody has answered must not keep Pouch from quitting.
    alert
        .window()
        .setPreventsApplicationTerminationWhenModal(false);
    let answer = Answer(Cell::new(Some(answer)));
    let on_close = RcBlock::new(move |response: NSModalResponse| {
        answer.call(response == NSAlertFirstButtonReturn);
    });
    alert.beginSheetModalForWindow_completionHandler(window, Some(&on_close));
}

/// Calls its function once: with the button that closed the message box, or
/// with "no" when the box goes away without one. WebKit raises an exception if
/// a page never gets its answer.
struct Answer<F: FnOnce(bool)>(Cell<Option<F>>);

impl<F: FnOnce(bool)> Answer<F> {
    fn call(&self, yes: bool) {
        if let Some(function) = self.0.take() {
            function(yes);
        }
    }
}

impl<F: FnOnce(bool)> Drop for Answer<F> {
    fn drop(&mut self) {
        self.call(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn a_question_gets_exactly_one_answer() {
        let answers = Rc::new(RefCell::new(Vec::new()));
        let record = |answers: &Rc<RefCell<Vec<bool>>>| {
            let answers = answers.clone();
            Answer(Cell::new(Some(move |yes| answers.borrow_mut().push(yes))))
        };

        let pressed = record(&answers);
        pressed.call(true);
        pressed.call(false);
        drop(pressed);
        assert_eq!(*answers.borrow(), [true]);

        drop(record(&answers));
        assert_eq!(*answers.borrow(), [true, false]);
    }
}
