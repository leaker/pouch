//! What Pouch logs, and where to.

mod file;

use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::fmt::{self, time::LocalTime};
use tracing_subscriber::layer::{Layer as _, SubscriberExt as _};
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::EnvFilter;

/// The target of entries about every single file. They would fill the log file
/// in no time.
pub(crate) const TRAFFIC: &str = "hook::traffic";

const DEFAULT_APP_LOG_FILTER: &str = "hook=info,pouch_lib=info,pouch=info";
const APP_LOG_TARGETS: &[&str] = &["hook", "pouch_lib", "pouch"];

/// Start the log on the terminal and in `logs/pouch.log`, with panics in it.
///
/// Reads `TAURI_HOOK_LOG` (application targets only) and falls back to
/// `hook=info,pouch_lib=info,pouch=info`. Set `POUCH_LOG_FILTER` for a raw
/// advanced `EnvFilter` when dependency logs are explicitly needed. Using
/// `try_init` so a host application that already installed a subscriber
/// (tests, embedding) doesn't panic.
pub(crate) fn start() {
    let timer = LocalTime::new(time::macros::format_description!(
        "[year]-[month]-[day] [hour]:[minute]:[second]"
    ));
    let (file, no_file) = match file::LogFile::create() {
        Ok(file) => (Some(file), None),
        Err(e) => (None, Some(e)),
    };
    let file = file.map(|file| {
        let layer = fmt::layer().with_ansi(false).with_writer(file);
        layer
            .with_timer(timer.clone())
            .with_filter(filter_fn(|entry| entry.target() != TRAFFIC))
    });
    let _ = tracing_subscriber::registry()
        .with(tracing_filter_from_env())
        .with(fmt::layer().with_timer(timer))
        .with(file)
        .try_init();
    install_panic_hook();
    if let Some(e) = no_file {
        tracing::warn!(target: "hook", "[log] there is no log file: {e}");
    }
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
mod tests {
    use super::*;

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
