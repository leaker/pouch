//! What the user sets in `hook.conf.toml`.
//!
//! The file is read once, at startup; "Restart and Reload Config" starts Pouch anew.
//! Each setting and each entry of a list stands for itself: Pouch uses what it
//! understands, leaves out the rest, and tells the user which line to correct.

use std::io::ErrorKind;
use std::path::PathBuf;

use serde::Deserialize;
use toml::de::{DeString, DeTable, DeValue, ValueDeserializer};
use toml::Spanned;
use tracing::{info, warn};
use url::Url;

use crate::address;
use crate::hook::ignore_filter::{self, Rule};
use crate::hook::policy;
use crate::util::{pretty_path, user_data_path, UserDataKind};

/// What the file says, with defaults for what it leaves out.
#[derive(Debug)]
pub(crate) struct Config {
    /// The addresses to open at startup, a window for each.
    pub(crate) startup_urls: Vec<Url>,
    pub(crate) window_dimensions: WindowDimensions,
    /// Whether pages may use service workers.
    pub(crate) service_workers: bool,
    /// Whether to keep copies of static files only, or of pages and data, too.
    static_files_only: bool,
    ignore_urls: Vec<Rule>,
    /// Whether to look for updates without being asked.
    pub(crate) auto_check: bool,
    /// What the user has to correct, line by line.
    problems: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            startup_urls: Vec::new(),
            window_dimensions: WindowDimensions::Mode(WindowDimensionsMode::Inherit),
            service_workers: false,
            static_files_only: true,
            ignore_urls: Vec::new(),
            auto_check: true,
            problems: Vec::new(),
        }
    }
}

/// How windows open; see the comments in `hook.conf.toml`.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum WindowDimensions {
    Mode(WindowDimensionsMode),
    /// In logical pixels. A zero opens the window maximised.
    Size {
        width: u32,
        height: u32,
    },
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum WindowDimensionsMode {
    Default,
    /// The way the user left the last window; see [`crate::geometry`].
    Inherit,
    Maximized,
    Fullscreen,
}

/// Read the config file. Its rules for the copies in `overrides/` apply from
/// now on.
pub(crate) fn load() -> Config {
    warn_if_legacy_json_present();
    let mut config = candidate_config_paths()
        .into_iter()
        .find_map(|path| {
            let config = match std::fs::read_to_string(&path) {
                Ok(text) => Config::read(&text),
                Err(e) if e.kind() == ErrorKind::NotFound => return None,
                Err(e) if e.kind() == ErrorKind::InvalidData => {
                    Config::unusable("The file has to be saved as UTF-8.".into())
                }
                Err(e) => Config::unusable(format!("The file cannot be read: {e}.")),
            };
            info!(target: "hook", "[config] {}", pretty_path(&path).display());
            Some(config)
        })
        .unwrap_or_default();
    for problem in &config.problems {
        warn!(target: "hook", "[config] {problem}");
    }
    ignore_filter::set(std::mem::take(&mut config.ignore_urls));
    policy::set_static_files_only(config.static_files_only);
    config
}

/// What some text editors make of quotes.
const CURLY_QUOTES: [char; 5] = ['\u{201c}', '\u{201d}', '\u{201e}', '\u{2018}', '\u{2019}'];

/// Everything that can stand in the file.
const SETTINGS: [&str; 7] = [
    "startup_urls",
    "window_dimensions",
    "service_workers",
    "static_files_only",
    "ignore_urls",
    "updater",
    "auto_check",
];

/// Where the list begins that lacks its bracket at the end, if this is why the
/// parser fails at `place`: it takes the next setting for an entry.
fn unclosed_list(text: &str, settings: &DeTable, place: usize) -> Option<usize> {
    let start = text.get(..place)?.rfind('\n').map_or(0, |end| end + 1);
    let line = text[start..].lines().next().unwrap_or_default().trim();
    let is_next_setting = line.starts_with("[updater]")
        || line
            .split_once('=')
            .is_some_and(|(name, _)| SETTINGS.contains(&name.trim()));
    if !is_next_setting && !text[place..].trim().is_empty() {
        return None;
    }
    let lists = settings.values().filter(|value| value.get_ref().is_array());
    lists
        .map(|list| list.span())
        .find(|list| list.start < start && place <= list.end)
        .map(|list| list.start)
}

fn is_unclosed_text(error: &toml::de::Error) -> bool {
    let kinds = [
        "basic string, expected `\"`",
        "literal string, expected `'`",
    ];
    let kind = error.message().strip_prefix("invalid ");
    kind.is_some_and(|kind| kinds.contains(&kind))
}

impl Config {
    fn unusable(reason: String) -> Self {
        Self {
            problems: vec![reason],
            ..Self::default()
        }
    }

    fn read(text: &str) -> Self {
        // One mistake can upset the parser several times: name the first place.
        let (settings, errors) = DeTable::parse_recoverable(text);
        let place = |error: &toml::de::Error| error.span().map_or(0, |span| span.start);
        let mut reader = Reader {
            config: Self::default(),
            broken: errors.iter().map(place).collect(),
            problems: Vec::new(),
        };
        if let Some(first) = errors.iter().min_by_key(|error| place(error)) {
            let mut start = place(first);
            let (before, after) = text.split_at_checked(start).unwrap_or((text, ""));
            let mut there = errors.iter().filter(|error| place(error) == start);
            let problem = if before.ends_with('\\') {
                "In double quotes, write \\\\ for a backslash. Single quotes take it as it is."
            } else if after.starts_with(CURLY_QUOTES) {
                "Write straight quotes, \"like these\"."
            } else if there.any(is_unclosed_text) {
                "A closing quote is missing."
            } else if let Some(list) = unclosed_list(text, settings.get_ref(), start) {
                start = list;
                "The list that begins here needs a ] at its end."
            } else {
                first.message()
            };
            reader.problems.push((start, format!(": {problem}")));
        }

        for (name, value) in settings.get_ref().iter() {
            match value.get_ref().as_table() {
                Some(updater) if name.get_ref() == "updater" => {
                    for (name, value) in updater.iter() {
                        reader.setting(true, name, value);
                    }
                }
                _ => reader.setting(false, name, value),
            }
        }

        let Reader {
            mut config,
            mut problems,
            ..
        } = reader;
        problems.sort_by_key(|(place, _)| *place);
        for (place, problem) in problems {
            let lines = text.bytes().take(place).filter(|byte| *byte == b'\n');
            let line = lines.count() + 1;
            config.problems.push(format!("Line {line}{problem}"));
        }
        config
    }

    /// What the user has to correct, if anything, as a text to show.
    pub(crate) fn mistakes(&self) -> Option<String> {
        (!self.problems.is_empty()).then(|| crate::util::list(&self.problems))
    }
}

/// Collects what the file says.
struct Reader {
    config: Config,
    /// Where the syntax errors are. A value with one inside is not used.
    broken: Vec<usize>,
    /// Where something is wrong, and what.
    problems: Vec<(usize, String)>,
}

impl Reader {
    /// Take over a setting, `in_updater` if it stands below `[updater]`.
    fn setting(&mut self, in_updater: bool, name: &Spanned<DeString>, value: &Spanned<DeValue>) {
        let place = name.span().start;
        let name = name.get_ref().as_ref();
        let problem = match (in_updater, name) {
            (false, "startup_urls") => {
                self.config.startup_urls = self.list(name, value, startup_url);
                return;
            }
            (false, "window_dimensions") => {
                if let Some(dimensions) = self.value(name, value, window_dimensions) {
                    self.config.window_dimensions = dimensions;
                }
                return;
            }
            (false, "service_workers") => {
                if let Some(on) = self.value(name, value, on_or_off) {
                    self.config.service_workers = on;
                }
                return;
            }
            (false, "static_files_only") => {
                if let Some(on) = self.value(name, value, on_or_off) {
                    self.config.static_files_only = on;
                }
                return;
            }
            (false, "ignore_urls") => {
                self.config.ignore_urls = self.list(name, value, Rule::new);
                return;
            }
            (true, "auto_check") => {
                if let Some(on) = self.value(name, value, on_or_off) {
                    self.config.auto_check = on;
                }
                return;
            }
            // Everything below [updater] belongs to it, up to the end of the
            // file, where one would add a setting.
            (
                true,
                "startup_urls" | "window_dimensions" | "service_workers" | "static_files_only"
                | "ignore_urls",
            ) => "Move this up, above the line [updater].".into(),
            (false, "auto_check") => "Move this down, below the line [updater].".into(),
            (false, "updater") => "Write auto_check = false below a line [updater].".into(),
            _ => match similar_setting(name) {
                Some(similar) => format!("Pouch has no such setting. Do you mean {similar}?"),
                None => "Pouch has no such setting.".into(),
            },
        };
        self.problems.push((place, format!(", {name}: {problem}")));
    }

    /// What `read` makes of a value. It says what is wrong in words for the
    /// user.
    fn value<T>(
        &mut self,
        name: &str,
        value: &Spanned<DeValue>,
        read: impl Fn(&DeValue) -> Result<T, String>,
    ) -> Option<T> {
        let place = value.span();
        if self
            .broken
            .iter()
            .any(|error| (place.start..=place.end).contains(error))
        {
            return None;
        }
        match read(value.get_ref()) {
            Ok(value) => Some(value),
            Err(problem) => {
                self.problems
                    .push((place.start, format!(", {name}: {problem}")));
                None
            }
        }
    }

    /// The entries of a list that `read` understands.
    fn list<T>(
        &mut self,
        name: &str,
        value: &Spanned<DeValue>,
        read: impl Fn(&DeValue) -> Result<T, String>,
    ) -> Vec<T> {
        let Some(entries) = value.get_ref().as_array() else {
            let no_list = |_: &DeValue| Err::<T, _>("Write a list, in square brackets.".into());
            self.value(name, value, no_list);
            return Vec::new();
        };
        entries
            .iter()
            .filter_map(|entry| self.value(name, entry, &read))
            .collect()
    }
}

/// The setting that the user means by `name`, if that is a slip of the pen.
fn similar_setting(name: &str) -> Option<&'static str> {
    let slips = |setting: &&str| edits(&name.to_lowercase(), setting);
    let best = SETTINGS.into_iter().min_by_key(slips)?;
    (slips(&best) <= 3).then_some(best)
}

/// How many letters to add, remove or replace to get from `a` to `b`
/// (Levenshtein).
fn edits(a: &str, b: &str) -> usize {
    let mut row: Vec<usize> = (0..=b.chars().count()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diagonal = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.chars().enumerate() {
            let replaced = diagonal + usize::from(x != y);
            diagonal = row[j + 1];
            row[j + 1] = replaced.min(diagonal + 1).min(row[j] + 1);
        }
    }
    row[b.chars().count()]
}

fn startup_url(value: &DeValue) -> Result<Url, String> {
    let typed = value.as_str().ok_or("Write addresses in quotes.")?;
    address::parse(typed).map_err(|e| e.to_string())
}

fn window_dimensions(value: &DeValue) -> Result<WindowDimensions, String> {
    let value = ValueDeserializer::from(Spanned::new(0..0, value.clone()));
    WindowDimensions::deserialize(value).map_err(|_| {
        "Write \"default\", \"inherit\", \"maximized\", \"fullscreen\" \
         or { width = 1280, height = 800 }."
            .into()
    })
}

fn on_or_off(value: &DeValue) -> Result<bool, String> {
    value
        .as_bool()
        .ok_or_else(|| "Write true or false.".to_owned())
}

/// Where the file can be. The first one that exists counts.
fn candidate_config_paths() -> Vec<PathBuf> {
    // The second one is in the current folder.
    let usual = user_data_path(UserDataKind::Config);
    usual
        .into_iter()
        .chain([PathBuf::from("hook.conf.toml")])
        .collect()
}

/// Best-effort one-line WARN at startup if a legacy `hook.config.json` is
/// found alongside (or instead of) the new `hook.conf.toml`. We deliberately
/// do NOT auto-rewrite the file — TOML serialisation would lose any inline
/// comments the user may have added, and the schema is small enough that
/// hand-migration is the right call. The user's old JSON is left untouched
/// so they can copy values across at their own pace.
fn warn_if_legacy_json_present() {
    let mut legacy_candidates: Vec<PathBuf> = Vec::new();
    if let Some(primary) = user_data_path(UserDataKind::Config) {
        if let Some(parent) = primary.parent() {
            legacy_candidates.push(parent.join("hook.config.json"));
        }
    }
    legacy_candidates.push(PathBuf::from("hook.config.json"));

    for legacy in legacy_candidates {
        if legacy.is_file() {
            warn!(
                target: "hook",
                "[config] legacy {} found; the user-config format moved to hook.conf.toml in v2.0.0. \
                 Please port your settings to hook.conf.toml — the old JSON is no longer read.",
                pretty_path(&legacy).display()
            );
            return; // one warn is enough
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INHERIT: WindowDimensions = WindowDimensions::Mode(WindowDimensionsMode::Inherit);

    fn addresses(config: &Config) -> Vec<&str> {
        config.startup_urls.iter().map(Url::as_str).collect()
    }

    /// The only problem in a file that otherwise opens "https://a.example/"
    /// and does not look for updates.
    fn problem(text: &str) -> String {
        let config = Config::read(text);
        assert_eq!(addresses(&config), ["https://a.example/"], "{text}");
        assert!(!config.auto_check, "{text}");
        let [problem] = &config.problems[..] else {
            panic!("{text}: {:?}", config.problems)
        };
        problem.clone()
    }

    #[test]
    fn an_empty_file_leaves_the_defaults() {
        for text in ["", "# nothing\n", "[updater]\n"] {
            let config = Config::read(text);
            assert!(config.startup_urls.is_empty() && config.ignore_urls.is_empty());
            assert_eq!(config.window_dimensions, INHERIT);
            assert!(!config.service_workers && config.static_files_only && config.auto_check);
            assert_eq!(config.mistakes(), None, "{text}");
        }
    }

    /// New users get this file.
    #[test]
    fn the_sample_has_no_mistakes() {
        let config = Config::read(include_str!("../../hook.conf.toml"));
        assert_eq!(config.mistakes(), None);
        assert!(!config.startup_urls.is_empty() && !config.ignore_urls.is_empty());
    }

    #[test]
    fn every_setting_is_read() {
        // As Notepad saves it.
        let config = Config::read(
            "\u{feff}startup_urls = [\"a.example\", \"http://b.example/x\"]\r\n\
             window_dimensions = { width = 1280, height = 800 }\r\n\
             service_workers = true\r\n\
             static_files_only = false\r\n\
             ignore_urls = [{ suffix = \"c.example\" }, { url_regex = '^x\\.' }]\r\n\
             [updater]\r\n\
             auto_check = false\r\n",
        );
        assert_eq!(config.mistakes(), None);
        assert_eq!(
            addresses(&config),
            ["https://a.example/", "http://b.example/x"]
        );
        let (width, height) = (1280, 800);
        assert_eq!(
            config.window_dimensions,
            WindowDimensions::Size { width, height }
        );
        assert!(config.service_workers && !config.static_files_only && !config.auto_check);
        assert_eq!(config.ignore_urls.len(), 2);
    }

    #[test]
    fn windows_open_in_one_of_four_ways_or_with_a_size() {
        let read = |value: &str| {
            let config = Config::read(&format!("window_dimensions = {value}"));
            (config.window_dimensions, config.problems)
        };
        for (value, mode) in [
            (r#""default""#, WindowDimensionsMode::Default),
            (r#""inherit""#, WindowDimensionsMode::Inherit),
            (r#""maximized""#, WindowDimensionsMode::Maximized),
            (r#""fullscreen""#, WindowDimensionsMode::Fullscreen),
        ] {
            assert_eq!(read(value), (WindowDimensions::Mode(mode), vec![]));
        }
        for value in [
            r#""Maximized""#,
            r#""screen""#,
            "true",
            "{ width = 1280 }",
            "{ width = 1280, height = -1 }",
            "{ width = 1280, height = 800.5 }",
            "{ width = 1280, height = 800, x = 0 }",
        ] {
            let (dimensions, problems) = read(value);
            assert_eq!(dimensions, INHERIT, "{value}");
            assert_eq!(
                problems,
                [
                    "Line 1, window_dimensions: Write \"default\", \"inherit\", \"maximized\", \
                     \"fullscreen\" or { width = 1280, height = 800 }."
                ],
                "{value}"
            );
        }
    }

    #[test]
    fn a_mistake_costs_only_the_entry_it_is_in() {
        let rules = "startup_urls = [\"a.example\"]\n\
                     ignore_urls = [\n  \
                       { suffix = \"b.example\" },\n  \
                       { sufix = \"c.example\" },\n  \
                       { suffix = \"d.example\" },\n]\n\
                     updater.auto_check = false\n";
        assert!(problem(rules).starts_with("Line 4, ignore_urls: Give each entry one of"));
        assert_eq!(Config::read(rules).ignore_urls.len(), 2);

        let addresses = "startup_urls = [\n  \"ftp://b.example\",\n  \"a.example\",\n]\n\
                         updater.auto_check = false\n";
        assert_eq!(
            problem(addresses),
            "Line 2, startup_urls: Pouch opens only http and https addresses, not \u{201c}ftp:\u{201d}."
        );
    }

    #[test]
    fn a_setting_says_what_it_expects() {
        for (line, expected) in [
            (
                "service_workers = \"yes\"",
                ", service_workers: Write true or false.",
            ),
            (
                "ignore_urls = \"b.example\"",
                ", ignore_urls: Write a list, in square brackets.",
            ),
            (
                "startup_url = \"b.example\"",
                ", startup_url: Pouch has no such setting. Do you mean startup_urls?",
            ),
            (
                "auto_check = true",
                ", auto_check: Move this down, below the line [updater].",
            ),
        ] {
            let text =
                format!("startup_urls = [\"a.example\"]\n{line}\n[updater]\nauto_check = false\n");
            assert_eq!(problem(&text), format!("Line 2{expected}"));
        }
        assert_eq!(
            problem("startup_urls = [\"a.example\", 5]\nupdater.auto_check = false\n"),
            "Line 1, startup_urls: Write addresses in quotes."
        );
        let config = Config::read("updater = false");
        assert_eq!(
            config.problems,
            ["Line 1, updater: Write auto_check = false below a line [updater]."]
        );
    }

    /// The end of the file is where one would add a setting.
    #[test]
    fn a_setting_below_the_updater_section_is_pointed_out() {
        let text = "startup_urls = [\"a.example\"]\n[updater]\nauto_check = false\n\
                    service_workers = true\n";
        assert_eq!(
            problem(text),
            "Line 4, service_workers: Move this up, above the line [updater]."
        );
        let text = "startup_urls = [\"a.example\"]\n[updater]\nauto_check = false\nbeta = 1\n";
        assert_eq!(problem(text), "Line 4, beta: Pouch has no such setting.");
    }

    #[test]
    fn the_rest_of_a_file_with_a_syntax_error_counts() {
        let file = |line: &str| {
            format!("startup_urls = [\"a.example\"]\n{line}\n[updater]\nauto_check = false\n")
        };
        assert_eq!(
            problem(&file("service_workers = yes")),
            "Line 2: string values must be quoted, expected literal string"
        );
        for unclosed in ["\"default", "'default"] {
            assert_eq!(
                problem(&file(&format!("window_dimensions = {unclosed}"))),
                "Line 2: A closing quote is missing."
            );
        }
        for quoted in [
            "\u{201c}default\u{201d}",
            "\u{2018}default\u{2019}",
            "\u{201d}default\u{201d}",
        ] {
            assert_eq!(
                problem(&file(&format!("window_dimensions = {quoted}"))),
                "Line 2: Write straight quotes, \"like these\"."
            );
        }
        assert_eq!(
            problem(&file("startup_urls = [\"b.example\"]")),
            "Line 2: duplicate key"
        );
        // The usual one: a regular expression in the wrong quotes.
        let rule =
            file("ignore_urls = [{ url_regex = \"b\\.example\" }, { suffix = \"c.example\" }]");
        assert_eq!(
            problem(&rule),
            "Line 2: In double quotes, write \\\\ for a backslash. Single quotes take it as it is."
        );
        assert_eq!(Config::read(&rule).ignore_urls.len(), 1);
    }

    /// The rest of the file then looks like more of the list.
    #[test]
    fn a_list_without_an_end_is_one_mistake() {
        let more = "service_workers = true\n[updater]\nauto_check = false\n";
        let no_bracket = "Line 1: The list that begins here needs a ] at its end.";
        for (list, expected) in [
            ("startup_urls = [\"a.example\"\n", no_bracket),
            ("startup_urls = [\n  \"a.example\",\n\n# more\n", no_bracket),
            (
                "startup_urls = [\"a.example\", \"b.example]\n",
                "Line 1: A closing quote is missing.",
            ),
            (
                "startup_urls = [\"a.example\", \"b.example\u{201d}]\n",
                "Line 1: A closing quote is missing.",
            ),
            (
                "startup_urls = ['a.example', 'b.example]\n",
                "Line 1: A closing quote is missing.",
            ),
        ] {
            let config = Config::read(&format!("{list}{more}"));
            assert_eq!(addresses(&config), ["https://a.example/"]);
            assert_eq!(config.problems, [expected]);
        }
        for (rest, line) in [("", 2), ("[updater]\nauto_check = false\n", 2)] {
            let text = format!("\nignore_urls = [\n  {{ suffix = \"b.example\" }},\n{rest}");
            let expected = format!("Line {line}: The list that begins here needs a ] at its end.");
            assert_eq!(Config::read(&text).problems, [expected]);
        }
        // Not every mistake in a list is this one.
        let text =
            "ignore_urls = [\n  { suffix = \"b.example\" }\n  { suffix = \"c.example\" }\n]\n";
        assert_eq!(
            Config::read(text).problems,
            ["Line 3: missing comma between array elements, expected `,`"]
        );
    }

    #[test]
    fn something_else_entirely_is_one_mistake() {
        for text in [
            "{\n  \"startup_urls\": [\"https://a.example/\"]\n}\n",
            "https://a.example/",
            "\0\u{1}\u{fffd}",
        ] {
            let config = Config::read(text);
            assert_eq!(config.problems.len(), 1, "{text}: {:?}", config.problems);
            assert!(config.problems[0].starts_with("Line 1: "));
        }
    }

    #[test]
    fn a_slip_of_the_pen_is_recognised() {
        for (name, setting) in [
            ("startup_url", Some("startup_urls")),
            ("startupUrls", Some("startup_urls")),
            ("window-dimension", Some("window_dimensions")),
            ("autocheck", Some("auto_check")),
            ("theme", None),
            ("user_agent", None),
        ] {
            assert_eq!(similar_setting(name), setting, "{name}");
        }
        assert_eq!(edits("kitten", "sitting"), 3);
        assert_eq!(edits("", "abc"), 3);
        let config = Config::read("startup_url = []");
        assert_eq!(
            config.problems,
            ["Line 1, startup_url: Pouch has no such setting. Do you mean startup_urls?"]
        );
    }

    #[test]
    fn mistakes_are_listed_from_top_to_bottom() {
        let config = Config::read("a = 1\nz = 2\nstartup_urls = [5]\nb = 3\n");
        let lines: Vec<_> = config.problems.iter().map(|text| &text[..6]).collect();
        assert_eq!(lines, ["Line 1", "Line 2", "Line 3", "Line 4"]);
        assert_eq!(config.mistakes().unwrap().split("\n\n").count(), 4);
    }
}
