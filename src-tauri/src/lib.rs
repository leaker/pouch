//! Pouch — library entry point.
//!
//! [`run`] sets everything up in this order: user data, `hook.conf.toml`, the
//! proxy (macOS), the `inject/` rules, and then one window per startup address
//! (see [`window`]). There is no front-end of our own: every window goes
//! straight to a website.
//!
//! Requests are intercepted by the proxy on macOS (`mitm`) and by a WebView2
//! handler on Windows ([`hook::platform`]).

mod address;
#[cfg(target_os = "macos")]
mod alert;
mod bootstrap;
#[cfg(target_os = "macos")]
mod browse;
mod cache_store;
#[cfg(target_os = "macos")]
mod challenge;
mod config;
mod dialog;
#[cfg(target_os = "macos")]
mod downloads;
mod external;
#[cfg(target_os = "macos")]
mod failed_page;
#[cfg(target_os = "macos")]
mod find;
mod geometry;
mod hook;
mod inject;
#[cfg(target_os = "macos")]
mod menu;
#[cfg(any(windows, test))]
mod migrate;
#[cfg(target_os = "macos")]
mod mitm;
#[cfg(target_os = "macos")]
mod objc;
#[cfg(target_os = "macos")]
mod prompt;
#[cfg(target_os = "macos")]
mod recent;
#[cfg(target_os = "macos")]
mod sign_in;
mod storage;
#[cfg(target_os = "macos")]
mod titlebar;
mod updater;
mod util;
#[cfg(target_os = "macos")]
mod webkit;
#[cfg(target_os = "windows")]
mod webview2;
mod window;

use tauri::{AppHandle, Manager};

use std::time::Duration;

use tracing_subscriber::{fmt::time::LocalTime, EnvFilter};

const DEFAULT_APP_LOG_FILTER: &str = "hook=info,pouch_lib=info,pouch=info";
const APP_LOG_TARGETS: &[&str] = &["hook", "pouch_lib", "pouch"];

pub fn run() {
    init_tracing();
    install_panic_hook();

    let builder = tauri::Builder::default();

    // `updater.rs` uses it; its settings are in `tauri.conf.json`.
    #[cfg(target_os = "macos")]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());

    #[cfg(target_os = "macos")]
    let builder = builder.menu(menu::build).on_menu_event(menu::choose);

    let build_result = builder
        .setup(|app| {
            #[cfg(target_os = "macos")]
            if let Some(mtm) = objc2_foundation::MainThreadMarker::new() {
                menu::complete(mtm);
            }

            // The user's files have to be in place before anything reads them.
            #[cfg(windows)]
            migrate::migrate_legacy_windows_data();
            bootstrap::bootstrap_user_dir();

            let cfg = config::load();
            tracing::info!(
                target: "hook",
                "[startup] {} startup address(es)",
                cfg.startup_urls.len()
            );
            let cache = cache_store::Cache::open();

            // The proxy that the web views go through. A window learns its
            // address when it is built.
            #[cfg(target_os = "macos")]
            {
                if let Err(e) = mitm::start(cache) {
                    tracing::error!(target: "hook", "[mitm] start failed: {e}");
                }
                mitm::empty_outdated_web_view_cache();
            }

            #[cfg(target_os = "windows")]
            app.manage(cache);

            // The user's own scripts.
            let scripts = inject::load();
            scripts.log();
            let unused_scripts = scripts.mistakes();
            app.manage(window::Settings::new(&cfg, scripts));
            app.manage(geometry::Memory::load());

            // A window for every address in the config file.
            let mut mistakes = cfg.mistakes();
            for url in cfg.startup_urls {
                if let Err(e) = window::open(app.handle(), url) {
                    tracing::error!(target: "hook", "[startup] no window: {e}");
                }
            }
            if app.webview_windows().is_empty() {
                match first_address(app.handle(), mistakes.take()) {
                    Some(url) => window::open(app.handle(), url)?,
                    None => {
                        tracing::info!(target: "hook", "[startup] no address to open; exiting");
                        std::process::exit(0)
                    }
                };
            }
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if let Some(mistakes) = mistakes {
                    show_mistakes(&handle, &mistakes).await;
                }
                show_unused_scripts(handle, unused_scripts).await;
            });

            #[cfg(target_os = "macos")]
            tauri::async_runtime::spawn(mitm::old_root::remove(app.handle().clone()));

            // Look for an update soon after the first page, and then about
            // once a day for those who leave Pouch open.
            if cfg.auto_check {
                let app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    loop {
                        updater::check_silent(app.clone()).await;
                        tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
                    }
                });
            }

            Ok(())
        })
        .build(tauri::generate_context!());

    match build_result {
        Ok(app) => app.run(|app, event| match event {
            // Pouch ends with its last window.
            #[cfg(target_os = "macos")]
            tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::CloseRequested { api, .. },
                ..
            } => {
                let windows = app.webview_windows();
                let page_agrees = windows.get(&label).is_none_or(webkit::may_close);
                if !page_agrees || (windows.len() == 1 && !downloads::may_stop("Quit")) {
                    api.prevent_close();
                }
            }
            // The last window was closed, or an update wants a restart. Tauri
            // does the latter itself once its event loop has ended. Otherwise
            // leave at once: the threads of the proxy (macOS) and of the
            // request handler (Windows) never end on their own.
            tauri::RunEvent::ExitRequested { code, .. } => {
                before_exit(app);
                if code != Some(tauri::RESTART_EXIT_CODE) {
                    std::process::exit(code.unwrap_or(0));
                }
            }
            // Cmd+Q comes straight here.
            tauri::RunEvent::Exit => before_exit(app),
            _ => {}
        }),
        Err(e) => {
            tracing::error!(target: "hook", "tauri build failed: {e}");
            std::process::exit(1);
        }
    }
}

/// Leave everything in order, whichever way Pouch ends.
fn before_exit(app: &AppHandle) {
    app.state::<geometry::Memory>().save();
    #[cfg(target_os = "macos")]
    downloads::discard();
}

/// The config file names no address that opens, so ask for one.
#[cfg(target_os = "macos")]
fn first_address(_app: &AppHandle, mistakes: Option<String>) -> Option<url::Url> {
    prompt::welcome(mistakes)
}

/// The config file names no address that opens, so say what to do about it.
#[cfg(target_os = "windows")]
fn first_address(app: &AppHandle, mistakes: Option<String>) -> Option<url::Url> {
    let todo = match mistakes {
        Some(mistakes) => {
            format!("There are mistakes in hook.conf.toml:\n\n{mistakes}\n\nCorrect the file")
        }
        None => "Add the address of a website to \"startup_urls\" in hook.conf.toml".to_owned(),
    };
    let message = format!("{todo}, then start Pouch again.");
    let question = ask_to_open_folder(app, "Pouch has no page to open", &message);
    tauri::async_runtime::block_on(question);
    None
}

/// Tell the user what is wrong in `hook.conf.toml`.
async fn show_mistakes(app: &AppHandle, mistakes: &str) {
    let again = if cfg!(target_os = "macos") {
        "choose View > Reload from Config"
    } else {
        "start Pouch again"
    };
    let message =
        format!("{mistakes}\n\nPouch uses the rest of the file. After correcting it, {again}.");
    ask_to_open_folder(app, "Mistakes in hook.conf.toml", &message).await;
}

/// Tell the user which files in `inject/` do not run and why, unless they have
/// heard of all of them before.
pub(crate) async fn show_unused_scripts(app: AppHandle, unused: Vec<String>) {
    const TOLD: &str = "unused_scripts";
    let told: Vec<String> = storage::get(TOLD).unwrap_or_default();
    if unused != told {
        storage::set(TOLD, &unused);
    }
    if unused.iter().any(|file| !told.contains(file)) {
        let message = format!(
            "{}\n\nThe other files in the folder \"inject\" are not affected.",
            util::list(&unused)
        );
        ask_to_open_folder(&app, "Some scripts do not run", &message).await;
    }
}

/// Show a message about the user's files with a way to get to them.
async fn ask_to_open_folder(app: &AppHandle, title: &str, message: &str) {
    if dialog::ask(app, title, message, "Open Folder", "Close").await {
        if let Err(e) = util::reveal_pouch_folder() {
            tracing::warn!(target: "hook", "[startup] the folder did not open: {e}");
        }
    }
}

/// Read `hook.conf.toml` and `inject/` again, by starting Pouch anew.
#[cfg(target_os = "macos")]
pub(crate) fn reload_from_config(app: &AppHandle) {
    restart(app, "Reload");
}

/// End Pouch and start what is in its place now, unless the user wants to keep
/// the downloads that this would cut off. `action` is the button for it.
#[cfg(target_os = "macos")]
pub(crate) fn restart(app: &AppHandle, action: &str) {
    if !downloads::may_stop(action) {
        return;
    }
    tracing::info!(target: "hook", "[restart] {action}");
    before_exit(app);
    // `AppHandle::restart` does the same, but has the app open behind the
    // others (`open -g`). It is for development builds, which are no app.
    if let Some(bundle) = util::macos_app_bundle() {
        let mut open = std::process::Command::new("/usr/bin/open");
        match open.arg("-n").arg(bundle).status() {
            Ok(status) if status.success() => std::process::exit(0),
            other => tracing::warn!(target: "hook", "[restart] open: {other:?}"),
        }
    }
    app.restart();
}

/// Initialise the global tracing subscriber.
///
/// Reads `TAURI_HOOK_LOG` (application targets only) and falls back to
/// `hook=info,pouch_lib=info,pouch=info`. Set `POUCH_LOG_FILTER` for a raw
/// advanced `EnvFilter` when dependency logs are explicitly needed. Using
/// `try_init` so a host application that already installed a subscriber
/// (tests, embedding) doesn't panic.
fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_timer(LocalTime::new(time::macros::format_description!(
            "[year]-[month]-[day] [hour]:[minute]:[second]"
        )))
        .with_env_filter(tracing_filter_from_env())
        .try_init();
}

fn tracing_filter_from_env() -> EnvFilter {
    if let Ok(raw_filter) = std::env::var("POUCH_LOG_FILTER") {
        if let Ok(filter) = EnvFilter::try_new(raw_filter.trim()) {
            return filter;
        }
        tracing::warn!(
            target: "hook",
            "invalid POUCH_LOG_FILTER ignored; falling back to TAURI_HOOK_LOG application filter"
        );
    }

    let filter = app_log_filter_directives(std::env::var("TAURI_HOOK_LOG").ok().as_deref());
    EnvFilter::try_new(filter).unwrap_or_else(|_| EnvFilter::new(DEFAULT_APP_LOG_FILTER))
}

fn app_log_filter_directives(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return DEFAULT_APP_LOG_FILTER.to_string();
    };

    if is_level_directive(raw) {
        return app_targets_at(raw);
    }

    let mut directives = Vec::new();
    for token in raw
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        if is_level_directive(token) {
            directives.push(app_targets_at(token));
        } else if is_app_target_directive(token) {
            directives.push(token.to_string());
        }
    }

    if directives.is_empty() {
        DEFAULT_APP_LOG_FILTER.to_string()
    } else {
        directives.join(",")
    }
}

fn app_targets_at(level: &str) -> String {
    APP_LOG_TARGETS
        .iter()
        .map(|target| format!("{target}={level}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn is_level_directive(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "off" | "error" | "warn" | "info" | "debug" | "trace"
    )
}

fn is_app_target_directive(value: &str) -> bool {
    let target = value
        .split_once('=')
        .map(|(target, _)| target)
        .unwrap_or(value);
    let target = target
        .split_once('[')
        .map(|(target, _)| target)
        .unwrap_or(target)
        .trim();

    APP_LOG_TARGETS
        .iter()
        .any(|app_target| target == *app_target || target.starts_with(&format!("{app_target}::")))
}

/// Write a panic to the log like everything else, whichever thread it is on. A
/// release build ends after that (`panic = "abort"` in `Cargo.toml`).
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        tracing::error!(target: "hook", "[panic] {info}");
    }));
}

#[cfg(test)]
mod tracing_filter_tests {
    use super::{app_log_filter_directives, DEFAULT_APP_LOG_FILTER};
    use tracing_subscriber::EnvFilter;

    #[test]
    fn default_filter_is_application_scoped() {
        let filter = app_log_filter_directives(None);

        assert_eq!(filter, DEFAULT_APP_LOG_FILTER);
        EnvFilter::try_new(filter).expect("default app log filter should parse");
    }

    #[test]
    fn bare_level_expands_to_application_targets_only() {
        let filter = app_log_filter_directives(Some("debug"));

        assert_eq!(filter, "hook=debug,pouch_lib=debug,pouch=debug");
        assert!(!filter.contains("h2"));
        assert!(!filter.contains("hyper"));
        assert!(!filter.contains("tokio_util"));
        EnvFilter::try_new(filter).expect("expanded bare level should parse");
    }

    #[test]
    fn application_directive_does_not_enable_dependency_targets() {
        let filter = app_log_filter_directives(Some("hook=trace"));

        assert_eq!(filter, "hook=trace");
        assert!(!filter.contains("h2"));
        assert!(!filter.contains("hyper"));
        assert!(!filter.contains("tokio_util"));
        EnvFilter::try_new(filter).expect("hook directive should parse");
    }

    #[test]
    fn tauri_hook_log_drops_dependency_frame_directives() {
        let filter = app_log_filter_directives(Some("hook=trace,h2::codec=debug,hyper=trace"));

        assert_eq!(filter, "hook=trace");
        assert!(!filter.contains("h2"));
        assert!(!filter.contains("hyper"));
        EnvFilter::try_new(filter).expect("sanitized app log filter should parse");
    }

    #[test]
    fn dependency_only_tauri_hook_log_falls_back_to_app_default() {
        let filter = app_log_filter_directives(Some("h2::codec=debug,tokio_util=trace"));

        assert_eq!(filter, DEFAULT_APP_LOG_FILTER);
        EnvFilter::try_new(filter).expect("fallback app log filter should parse");
    }
}
