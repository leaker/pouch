//! Find in page (macOS). `NSTextFinder` brings the find bar and looks after
//! it, and WebKit's web view knows how to be searched by it. What is left to do
//! is to give the bar a place: below the titlebar.

use std::cell::RefCell;
use std::collections::HashMap;

use objc2::rc::{Retained, Weak};
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSLayoutAttribute, NSSearchField, NSStandardKeyBindingResponding, NSTextFinder,
    NSTextFinderAction, NSTextFinderBarContainer, NSTitlebarAccessoryViewController, NSView,
    NSWindow,
};
use objc2_foundation::{MainThreadMarker, NSObject, NSObjectProtocol};
use objc2_web_kit::WKWebView;

thread_local! {
    /// By window label, once something was looked for in a window.
    static FINDERS: RefCell<HashMap<String, Finder>> = RefCell::default();
}

#[derive(Clone)]
struct Finder {
    finder: Retained<NSTextFinder>,
    /// `finder` does not keep it alive.
    place: Retained<Place>,
}

/// Look for something in the page that `view` shows, in the window `label`.
pub(crate) fn act(label: &str, view: &WKWebView, action: NSTextFinderAction) {
    let Some(window) = view.window() else {
        return;
    };
    let Finder { finder, place } = FINDERS.with_borrow_mut(|finders| {
        let new = || Finder::new(&window, view);
        finders.entry(label.to_owned()).or_insert_with(new).clone()
    });
    // The finder does not go anywhere before Return has been pressed in the bar,
    // so Cmd+G has to be the same as that.
    let bar = place.ivars().bar.borrow().clone();
    let bar = bar.filter(|_| place.ivars().shown.borrow().is_some());
    let field = bar.and_then(|bar| search_field(&bar));
    let editor = field.and_then(|field| field.currentEditor());
    match editor.filter(|_| action == NSTextFinderAction::NextMatch) {
        // SAFETY: what AppKit calls for the Return key.
        Some(editor) => unsafe { editor.doCommandBySelector(sel!(insertNewline:)) },
        // This calls back.
        None => finder.performAction(action),
    }
}

/// Where the user types what to look for.
fn search_field(view: &NSView) -> Option<Retained<NSSearchField>> {
    let mut views = view.subviews().into_iter();
    views.find_map(|view| match view.downcast::<NSSearchField>() {
        Ok(field) => Some(field),
        Err(view) => search_field(&view),
    })
}

/// The window `label` is gone.
pub(crate) fn forget(label: &str) {
    if let Some(finder) = FINDERS.with_borrow_mut(|finders| finders.remove(label)) {
        // SAFETY: a plain setter. The web view goes with the window.
        unsafe { finder.finder.setClient(None) };
    }
}

impl Finder {
    fn new(window: &NSWindow, view: &WKWebView) -> Self {
        let mtm = view.mtm();
        let finder = NSTextFinder::new();
        let place = Place::new(mtm, window, view);
        // SAFETY: neither is kept alive by the finder. `forget` takes the view
        // away in time, and the place is next to the finder.
        unsafe {
            finder.setClient(Some(ProtocolObject::from_ref(view)));
            finder.setFindBarContainer(Some(ProtocolObject::from_ref(&*place)));
        }
        // While typing, but without the dark veil over the rest of the page.
        finder.setIncrementalSearchingEnabled(true);
        finder.setIncrementalSearchingShouldDimContentView(false);
        Self { finder, place }
    }
}

struct Ivars {
    window: Weak<NSWindow>,
    page: Weak<WKWebView>,
    bar: RefCell<Option<Retained<NSView>>>,
    /// Holds the bar while it is visible.
    shown: RefCell<Option<Retained<NSTitlebarAccessoryViewController>>>,
}

define_class!(
    /// Where the find bar is.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "PouchFindBarPlace"]
    #[ivars = Ivars]
    struct Place;

    unsafe impl NSObjectProtocol for Place {}

    unsafe impl NSTextFinderBarContainer for Place {
        #[unsafe(method_id(findBarView))]
        fn find_bar_view(&self) -> Option<Retained<NSView>> {
            self.ivars().bar.borrow().clone()
        }

        #[unsafe(method(setFindBarView:))]
        fn set_find_bar_view(&self, bar: Option<&NSView>) {
            self.hide();
            *self.ivars().bar.borrow_mut() = bar.map(Retained::from);
        }

        #[unsafe(method(isFindBarVisible))]
        fn is_find_bar_visible(&self) -> bool {
            self.ivars().shown.borrow().is_some()
        }

        #[unsafe(method(setFindBarVisible:))]
        fn set_find_bar_visible(&self, visible: bool) {
            if visible {
                self.show();
            } else {
                self.hide();
                self.return_to_page();
            }
        }

        #[unsafe(method(findBarViewDidChangeHeight))]
        fn find_bar_view_did_change_height(&self) {
            if self.ivars().shown.borrow().is_some() {
                self.hide();
                self.show();
            }
        }

        #[unsafe(method_id(contentView))]
        fn content_view(&self) -> Option<Retained<NSView>> {
            self.ivars().page.load().map(Retained::into_super)
        }
    }
);

impl Place {
    fn new(mtm: MainThreadMarker, window: &NSWindow, view: &WKWebView) -> Retained<Self> {
        let place = Self::alloc(mtm).set_ivars(Ivars {
            window: Weak::from(window),
            page: Weak::from(view),
            bar: RefCell::default(),
            shown: RefCell::default(),
        });
        // SAFETY: `NSObject`'s initialiser.
        unsafe { msg_send![super(place), init] }
    }

    fn show(&self) {
        let bar = self.ivars().bar.borrow().clone();
        let Some((window, bar)) = self.ivars().window.load().zip(bar) else {
            return;
        };
        if self.ivars().shown.borrow().is_some() {
            return;
        }
        let accessory = NSTitlebarAccessoryViewController::new(self.mtm());
        accessory.setView(&bar);
        accessory.setLayoutAttribute(NSLayoutAttribute::Bottom);
        window.addTitlebarAccessoryViewController(&accessory);
        *self.ivars().shown.borrow_mut() = Some(accessory);
    }

    fn hide(&self) {
        if let Some(accessory) = self.ivars().shown.take() {
            accessory.removeFromParentViewController();
        }
    }

    /// Give the keyboard back to the page.
    fn return_to_page(&self) {
        let ivars = self.ivars();
        if let Some((window, page)) = ivars.window.load().zip(ivars.page.load()) {
            window.makeFirstResponder(Some(&page));
        }
    }
}
