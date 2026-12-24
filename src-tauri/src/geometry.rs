//! Where windows open, and where the user left them.
//!
//! A size is that of the page, a position that of the window's top left corner.
//! Both are in logical pixels: Tauri's window builder takes those, while its
//! getters answer in physical ones.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, WebviewWindow, WindowEvent};
use tauri::{LogicalPosition, LogicalSize};

use crate::config::{WindowDimensions, WindowDimensionsMode};
use crate::storage;
use crate::window::Builder;

/// A comfortable size for the kind of dashboard Pouch is used with.
const DEFAULT_SIZE: LogicalSize<f64> = LogicalSize::new(1280.0, 960.0);
/// The smallest window a page can ask for, as in browsers.
const SMALLEST: f64 = 100.0;
/// New windows open this far right of and below the one before.
const STEP: f64 = 24.0;
/// The height of a title bar on macOS; that on Windows is a little less.
const TITLE_BAR: f64 = 40.0;
/// This much of a title bar is enough to drag the window by it.
const GRIP: f64 = 100.0;
/// How long a window has to stay as it is before that is saved. Dragging it
/// and macOS's zoom animation report every step on the way.
const REST: Duration = Duration::from_secs(1);

const STORAGE_KEY: &str = "geometry";

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Rect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Rect {
    fn new(position: LogicalPosition<f64>, size: LogicalSize<f64>) -> Self {
        Self {
            x: position.x,
            y: position.y,
            width: size.width,
            height: size.height,
        }
    }

    fn right(&self) -> f64 {
        self.x + self.width
    }

    fn bottom(&self) -> f64 {
        self.y + self.height
    }

    /// Whether enough of this window's title bar shows to drag it by.
    fn is_in_reach(&self, screens: &[Rect]) -> bool {
        screens.iter().any(|screen| {
            let showing = self.right().min(screen.right()) - self.x.max(screen.x);
            // One pixel is lost to rounding on some scale factors.
            showing >= GRIP.min(self.width)
                && self.y >= screen.y - 1.0
                && self.y + TITLE_BAR <= screen.bottom()
        })
    }

    /// The size this window can have on `screen`.
    fn size_on(&self, screen: &Rect) -> LogicalSize<f64> {
        LogicalSize::new(
            self.width.min(screen.width),
            self.height.min(screen.height - TITLE_BAR),
        )
    }

    /// The screen this window is on, or the closest one.
    fn screen<'a>(&self, screens: &'a [Rect]) -> Option<&'a Rect> {
        let x = self.x + self.width / 2.0;
        let y = self.y + self.height / 2.0;
        let distance = |screen: &Rect| {
            let across = (screen.x - x).max(x - screen.right()).max(0.0);
            let down = (screen.y - y).max(y - screen.bottom()).max(0.0);
            across.hypot(down)
        };
        screens
            .iter()
            .min_by(|a, b| distance(a).total_cmp(&distance(b)))
    }
}

/// How a window is shown, and what it goes back to from there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Geometry {
    /// Where the window is when it is neither maximised nor fullscreen.
    normal: Option<Rect>,
    maximized: bool,
    fullscreen: bool,
}

/// A window as it is at the moment.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Reading {
    rect: Rect,
    maximized: bool,
    fullscreen: bool,
}

impl Reading {
    /// `None` for a minimised window, which on Windows is far off the screen.
    fn of(window: &WebviewWindow) -> Option<Self> {
        if window.is_minimized().ok()? {
            return None;
        }
        let scale = window.scale_factor().ok()?;
        let position = window.outer_position().ok()?.to_logical(scale);
        let size = page_size(window)?;
        Some(Self {
            rect: Rect::new(position, size),
            maximized: window.is_maximized().ok()?,
            fullscreen: window.is_fullscreen().ok()?,
        })
    }
}

impl Geometry {
    /// What to remember of a window that now looks like `now`.
    fn after(self, now: Reading) -> Self {
        if now.fullscreen {
            Self {
                fullscreen: true,
                ..self
            }
        } else if now.maximized {
            Self {
                maximized: true,
                fullscreen: false,
                ..self
            }
        } else {
            Self {
                normal: Some(now.rect),
                maximized: false,
                fullscreen: false,
            }
        }
    }
}

/// The geometry for the next window. Managed as Tauri state.
pub(crate) struct Memory(Mutex<Remembered>);

#[derive(Default)]
struct Remembered {
    saved: Geometry,
    /// The last change, until the window has come to rest.
    latest: Option<Reading>,
    changes: u64,
}

impl Remembered {
    fn geometry(&self) -> Geometry {
        self.latest
            .map_or(self.saved, |latest| self.saved.after(latest))
    }
}

impl Memory {
    /// What the session before has left.
    pub(crate) fn load() -> Self {
        Self(Mutex::new(Remembered {
            saved: storage::get(STORAGE_KEY).unwrap_or_default(),
            ..Remembered::default()
        }))
    }

    /// Save the last change without waiting. Call it before Pouch quits.
    pub(crate) fn save(&self) {
        let mut memory = self.lock();
        let geometry = memory.geometry();
        memory.latest = None;
        if geometry != memory.saved {
            memory.saved = geometry;
            storage::set(STORAGE_KEY, &geometry);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Remembered> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Remember where the user moves `window` and how they resize it, for the
/// windows opened after it.
pub(crate) fn remember(window: &WebviewWindow) {
    // The place Pouch chose for it is not the user's doing.
    let last = Mutex::new(Reading::of(window));
    let watched = window.clone();
    window.on_window_event(move |event| {
        if !matches!(event, WindowEvent::Moved(_) | WindowEvent::Resized(_)) {
            return;
        }
        let now = Reading::of(&watched);
        let Ok(mut last) = last.lock() else {
            return;
        };
        if now.is_some() && now != *last {
            *last = now;
            changed(watched.app_handle(), now);
        }
    });
}

fn changed(app: &AppHandle, now: Option<Reading>) {
    let state = app.state::<Memory>();
    let mut memory = state.lock();
    memory.latest = now;
    memory.changes += 1;
    let change = memory.changes;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(REST).await;
        let memory = app.state::<Memory>();
        if memory.lock().changes == change {
            memory.save();
        }
    });
}

/// Where and how a new window opens.
#[derive(Debug, PartialEq)]
pub(crate) struct Placement {
    size: LogicalSize<f64>,
    /// `None` leaves it to the system; macOS centres the window.
    position: Option<LogicalPosition<f64>>,
    maximized: bool,
    fullscreen: bool,
}

impl Placement {
    /// For a window without wishes of its own: what `window_dimensions` in
    /// `hook.conf.toml` says.
    pub(crate) fn usual(app: &AppHandle, dimensions: WindowDimensions) -> Self {
        let geometry = app.state::<Memory>().lock().geometry();
        Self::next(dimensions, geometry, &open_windows(app), &screens(app))
    }

    /// For a page that names a size or a place itself. It gets them, but the
    /// window stays on the screen and large enough to be seen.
    pub(crate) fn asked(
        app: &AppHandle,
        size: Option<LogicalSize<f64>>,
        position: Option<LogicalPosition<f64>>,
    ) -> Self {
        Self::popup(size.unwrap_or(DEFAULT_SIZE), position, &screens(app))
    }

    pub(crate) fn apply<'a>(&self, builder: Builder<'a>) -> Builder<'a> {
        let builder = builder
            .inner_size(self.size.width, self.size.height)
            .maximized(self.maximized)
            .fullscreen(self.fullscreen);
        match self.position {
            Some(position) => builder.position(position.x, position.y),
            None => builder,
        }
    }

    fn next(
        dimensions: WindowDimensions,
        geometry: Geometry,
        others: &[Rect],
        screens: &[Rect],
    ) -> Self {
        // Every mode has a size, for when the window leaves fullscreen.
        let mut placement = Self {
            size: DEFAULT_SIZE,
            position: None,
            maximized: false,
            fullscreen: false,
        };
        match dimensions {
            WindowDimensions::Mode(WindowDimensionsMode::Default) => {}
            WindowDimensions::Mode(WindowDimensionsMode::Maximized) => placement.maximized = true,
            WindowDimensions::Mode(WindowDimensionsMode::Fullscreen) => placement.fullscreen = true,
            WindowDimensions::Mode(WindowDimensionsMode::Inherit) => {
                placement.fullscreen = geometry.fullscreen;
                placement.maximized = geometry.maximized && !geometry.fullscreen;
                // The screen it was on may be gone, or a smaller one by now.
                if let Some(rect) = geometry.normal {
                    placement.size = rect
                        .screen(screens)
                        .map_or(DEFAULT_SIZE, |screen| rect.size_on(screen));
                    placement.position = rect
                        .is_in_reach(screens)
                        .then_some(LogicalPosition::new(rect.x, rect.y));
                }
            }
            WindowDimensions::Size { width, height } if width > 0 && height > 0 => {
                placement.size = LogicalSize::new(width.into(), height.into());
            }
            WindowDimensions::Size { width, height } => {
                tracing::warn!(
                    target: "hook",
                    "[window] window_dimensions {width}x{height} is no size; opening maximised"
                );
                placement.maximized = true;
            }
        }
        if !placement.maximized && !placement.fullscreen {
            placement.position = beside(others, placement.size, screens).or(placement.position);
        }
        placement
    }

    fn popup(
        size: LogicalSize<f64>,
        position: Option<LogicalPosition<f64>>,
        screens: &[Rect],
    ) -> Self {
        let LogicalPosition { x, y } = position.unwrap_or_default();
        let wish = Rect {
            x,
            y,
            width: size.width.max(SMALLEST),
            height: size.height.max(SMALLEST),
        };
        let Some(screen) = wish.screen(screens) else {
            return Self {
                size,
                position,
                maximized: false,
                fullscreen: false,
            };
        };
        let size = wish.size_on(screen);
        let furthest_x = screen.right() - size.width;
        let furthest_y = screen.bottom() - size.height - TITLE_BAR;
        Self {
            size,
            position: position.map(|_| {
                LogicalPosition::new(
                    x.min(furthest_x).max(screen.x),
                    y.min(furthest_y).max(screen.y),
                )
            }),
            maximized: false,
            fullscreen: false,
        }
    }
}

/// A place next to the last of the `others`, so that every window shows.
/// Windows line up towards the bottom right and then start over in the corner.
fn beside(
    others: &[Rect],
    size: LogicalSize<f64>,
    screens: &[Rect],
) -> Option<LogicalPosition<f64>> {
    let last = others.last()?;
    let screen = last.screen(screens)?;
    let line = |x: f64, y: f64| {
        (0..20)
            .map(|step| f64::from(step) * STEP)
            .map(move |offset| LogicalPosition::new(x + offset, y + offset))
    };
    line(last.x + STEP, last.y + STEP)
        .take_while(|place| {
            place.x + size.width <= screen.right()
                && place.y + size.height + TITLE_BAR <= screen.bottom()
        })
        .chain(line(screen.x, screen.y))
        .find(|place| {
            !others.iter().any(|other| {
                (other.x - place.x).abs() < STEP / 2.0 && (other.y - place.y).abs() < STEP / 2.0
            })
        })
}

/// How much of the page a window shows. On macOS this is less than Tauri's
/// inner size, which includes the title bar: the web view reaches underneath.
#[cfg(target_os = "macos")]
fn page_size(window: &WebviewWindow) -> Option<LogicalSize<f64>> {
    let window = window.ns_window().ok()?.cast::<objc2_app_kit::NSWindow>();
    // SAFETY: this window's live NSWindow, on the main thread, where Pouch
    // opens windows and Tauri reports their events.
    let size = unsafe { window.as_ref()? }.contentLayoutRect().size;
    Some(LogicalSize::new(size.width, size.height))
}

#[cfg(not(target_os = "macos"))]
fn page_size(window: &WebviewWindow) -> Option<LogicalSize<f64>> {
    let scale = window.scale_factor().ok()?;
    Some(window.inner_size().ok()?.to_logical(scale))
}

/// The windows a new one should not cover, in the order they were opened.
fn open_windows(app: &AppHandle) -> Vec<Rect> {
    let mut windows: Vec<_> = app
        .webview_windows()
        .into_iter()
        .filter_map(|(label, window)| Some((crate::window::number(&label)?, window)))
        .collect();
    windows.sort_by_key(|(number, _)| *number);
    windows
        .iter()
        .filter_map(|(_, window)| Reading::of(window))
        .filter(|window| !window.maximized && !window.fullscreen)
        .map(|window| window.rect)
        .collect()
}

/// The parts of the screens that windows can use, without menu bar and Dock.
/// Tauri's own list is empty while the displays sleep, and pages open windows
/// then as well.
#[cfg(target_os = "macos")]
fn screens(_app: &AppHandle) -> Vec<Rect> {
    let Some(mtm) = objc2_foundation::MainThreadMarker::new() else {
        return Vec::new();
    };
    let screens = objc2_app_kit::NSScreen::screens(mtm);
    // AppKit counts upwards from the bottom of the first screen.
    let Some(top) = screens.firstObject().map(|first| first.frame().max().y) else {
        return Vec::new();
    };
    screens
        .iter()
        .map(|screen| {
            let area = screen.visibleFrame();
            Rect {
                x: area.origin.x,
                y: top - area.max().y,
                width: area.size.width,
                height: area.size.height,
            }
        })
        .collect()
}

/// The parts of the screens that windows can use, without the taskbar.
#[cfg(not(target_os = "macos"))]
fn screens(app: &AppHandle) -> Vec<Rect> {
    app.available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|monitor| {
            let area = monitor.work_area();
            let scale = monitor.scale_factor();
            Rect::new(area.position.to_logical(scale), area.size.to_logical(scale))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAPTOP: Rect = rect(0.0, 37.0, 1512.0, 945.0);
    const DESK: Rect = rect(1512.0, 25.0, 3840.0, 2135.0);
    const INHERIT: WindowDimensions = WindowDimensions::Mode(WindowDimensionsMode::Inherit);

    const fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn at(x: f64, y: f64) -> Option<LogicalPosition<f64>> {
        Some(LogicalPosition::new(x, y))
    }

    fn left_at(rect: Rect) -> Geometry {
        Geometry {
            normal: Some(rect),
            ..Geometry::default()
        }
    }

    #[test]
    fn maximising_keeps_the_size_to_go_back_to() {
        let normal = rect(100.0, 100.0, 800.0, 600.0);
        let zoomed = Reading {
            rect: LAPTOP,
            maximized: true,
            fullscreen: false,
        };
        let maximized = left_at(normal).after(zoomed);
        assert_eq!(maximized.normal, Some(normal));
        assert!(maximized.maximized);

        // Whatever a system says about "maximised" in fullscreen.
        for says_maximized in [true, false] {
            let fullscreen = maximized.after(Reading {
                maximized: says_maximized,
                fullscreen: true,
                ..zoomed
            });
            assert_eq!(fullscreen.normal, Some(normal));
            assert!(fullscreen.fullscreen && fullscreen.maximized);
            assert_eq!(fullscreen.after(zoomed), maximized);
        }

        let moved = rect(50.0, 60.0, 700.0, 500.0);
        let restored = maximized.after(Reading {
            rect: moved,
            maximized: false,
            fullscreen: false,
        });
        assert_eq!(restored, left_at(moved));
    }

    #[test]
    fn a_window_opens_where_the_last_one_was() {
        let last = rect(1600.0, 300.0, 1000.0, 700.0);
        let next = Placement::next(INHERIT, left_at(last), &[], &[LAPTOP, DESK]);
        assert_eq!(next.position, at(1600.0, 300.0));
        assert_eq!(next.size, LogicalSize::new(1000.0, 700.0));

        let first = Placement::next(INHERIT, Geometry::default(), &[], &[LAPTOP]);
        assert_eq!((first.position, first.size), (None, DEFAULT_SIZE));
    }

    #[test]
    fn a_window_comes_back_from_a_screen_that_is_gone() {
        let on_desk = rect(2000.0, 300.0, 3000.0, 1800.0);
        let next = Placement::next(INHERIT, left_at(on_desk), &[], &[LAPTOP]);
        assert_eq!(next.position, None);
        assert_eq!(next.size, LogicalSize::new(1512.0, 945.0 - TITLE_BAR));
    }

    #[test]
    fn a_title_bar_is_in_reach_when_enough_of_it_shows() {
        let screens = [LAPTOP, DESK];
        let size = (800.0, 600.0);
        let window = |x, y| rect(x, y, size.0, size.1).is_in_reach(&screens);
        assert!(window(0.0, 37.0));
        assert!(window(0.0, 36.5), "off by a rounding error");
        assert!(window(-700.0, 400.0), "100 pixels are left");
        assert!(!window(-701.0, 400.0));
        assert!(window(1400.0, 900.0), "across two screens");
        assert!(!window(100.0, 970.0), "below the first screen");
        assert!(!window(100.0, 0.0), "under the menu bar");
        assert!(!window(-32000.0, -32000.0), "minimised on Windows");
        assert!(!rect(0.0, 100.0, 800.0, 600.0).is_in_reach(&[]));
    }

    #[test]
    fn windows_do_not_cover_each_other() {
        let first = rect(100.0, 100.0, 800.0, 600.0);
        let mut windows = vec![first];
        for _ in 0..30 {
            let next = Placement::next(INHERIT, left_at(first), &windows, &[LAPTOP]);
            let Some(place) = next.position else { break };
            windows.push(rect(place.x, place.y, next.size.width, next.size.height));
        }
        assert_eq!((windows[1].x, windows[1].y), (124.0, 124.0));
        // Ten steps fit: 100 + 10 * 24 + 600 + 32 is just above the Dock.
        assert_eq!((windows[10].x, windows[10].y), (340.0, 340.0));
        assert_eq!((windows[11].x, windows[11].y), (LAPTOP.x, LAPTOP.y));
        let places: std::collections::HashSet<_> = windows
            .iter()
            .map(|window| (window.x as i32, window.y as i32))
            .collect();
        assert_eq!(places.len(), windows.len(), "every place is used once");
        assert!(windows.len() > 20);
    }

    #[test]
    fn a_window_as_large_as_the_screen_makes_room_too() {
        let full = rect(LAPTOP.x, LAPTOP.y, LAPTOP.width, LAPTOP.height - TITLE_BAR);
        let next = Placement::next(INHERIT, left_at(full), &[full], &[LAPTOP]);
        assert_eq!(next.position, at(LAPTOP.x + STEP, LAPTOP.y + STEP));
    }

    #[test]
    fn window_dimensions_decide_how_a_window_opens() {
        let geometry = Geometry {
            normal: Some(rect(200.0, 200.0, 500.0, 400.0)),
            maximized: true,
            fullscreen: true,
        };
        let others = [rect(300.0, 300.0, 500.0, 400.0)];
        let open = |dimensions| Placement::next(dimensions, geometry, &others, &[LAPTOP]);

        let default = open(WindowDimensions::Mode(WindowDimensionsMode::Default));
        assert_eq!(default.size, DEFAULT_SIZE);
        assert!(!default.maximized && !default.fullscreen);

        let maximized = open(WindowDimensions::Mode(WindowDimensionsMode::Maximized));
        assert!(maximized.maximized && maximized.position.is_none());

        let fullscreen = open(WindowDimensions::Mode(WindowDimensionsMode::Fullscreen));
        assert!(fullscreen.fullscreen && fullscreen.position.is_none());

        let inherited = open(INHERIT);
        assert!(inherited.fullscreen && !inherited.maximized);
        assert_eq!(inherited.size, LogicalSize::new(500.0, 400.0));

        let (width, height) = (640, 480);
        let fixed = open(WindowDimensions::Size { width, height });
        assert_eq!(fixed.size, LogicalSize::new(640.0, 480.0));
        assert_eq!(fixed.position, at(324.0, 324.0));

        let nothing = open(WindowDimensions::Size { width: 0, height });
        assert!(nothing.maximized);
    }

    #[test]
    fn a_popup_gets_what_its_page_asks_for() {
        let popup = Placement::popup(LogicalSize::new(400.0, 300.0), at(50.0, 60.0), &[LAPTOP]);
        assert_eq!(popup.size, LogicalSize::new(400.0, 300.0));
        assert_eq!(popup.position, at(50.0, 60.0));

        let popup = Placement::popup(LogicalSize::new(400.0, 300.0), None, &[LAPTOP]);
        assert_eq!(popup.position, None);
    }

    #[test]
    fn a_popup_cannot_hide() {
        let open = |size: (f64, f64), position| {
            Placement::popup(LogicalSize::new(size.0, size.1), position, &[LAPTOP, DESK])
        };
        let tiny = open((1.0, 1.0), at(10.0, 100.0));
        assert_eq!(tiny.size, LogicalSize::new(SMALLEST, SMALLEST));

        let far_away = open((300.0, 200.0), at(99999.0, 99999.0));
        assert_eq!(
            far_away.position,
            at(DESK.right() - 300.0, DESK.bottom() - 200.0 - TITLE_BAR)
        );
        let other_way = open((300.0, 200.0), at(-99999.0, -99999.0));
        assert_eq!(other_way.position, at(LAPTOP.x, LAPTOP.y));

        let huge = open((1600.0, 1600.0), at(-500.0, -500.0));
        assert_eq!(huge.position, at(LAPTOP.x, LAPTOP.y));
        assert_eq!(
            huge.size,
            LogicalSize::new(LAPTOP.width, LAPTOP.height - TITLE_BAR)
        );
    }
}
