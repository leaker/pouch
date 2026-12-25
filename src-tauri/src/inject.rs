//! The user's own scripts for web pages: the `.js` files below `inject/`.
//!
//! A header like that of a userscript says which addresses a file is for. Every
//! file becomes an initialization script of its own. The web view runs it at the
//! start of each document, before the scripts of the page, and there it
//! compares its header with the address.
//!
//! The code of the file stands in that script as it is. Passing it on as text,
//! to `eval` or `new Function`, fails on every site whose Content Security
//! Policy forbids them.
//!
//! Design decisions (locked — do not relitigate here):
//! - Rules live as files in `inject/`, not in `hook.conf.toml`.
//! - `@match` is glob (`*` matches anything) or `regex:<pattern>` prefix.
//! - Missing `@match` ⇒ skip the file with a warning (no implicit "match all").
//! - Empty / missing `inject/` ⇒ no initialization script (zero overhead).
//! - An error in one file, even one of syntax, does not stop the others.
//! - `@grant` / `@require` / `@run-at` / `@noframes` / `@version` and other
//!   Tampermonkey extensions are intentionally **not** parsed; lines starting
//!   with `// @<word>` we don't recognise are silently ignored, which lets the
//!   user paste typical userscripts without us erroring out.
//! - A bare `@match *` is treated as the top-frame startup fallback. It does
//!   not match subframes; iframe rules must name the iframe URL explicitly
//!   (glob or regex) so the default sample script does not run once per frame.

use std::path::{Path, PathBuf};

use tracing::{info, warn};

use crate::util::{pretty_path, user_data_path, UserDataKind};

/// Runs the code of a file if the document has an address that the file is for.
///
/// A popup begins as an empty document, `about:blank`. A bare `@match *` waits
/// there for the page, see [`NEXT_DOCUMENT`]; the window can be the same for
/// both, and the file would run in it twice.
const RUNNER: &str = r#"(function (name, everywhere, patterns, run) {
  function matches(pattern) {
    try { return new RegExp(pattern).test(location.href); }
    catch (e) { console.error('[hook-inject] "' + name + '": bad regular expression', pattern, e); }
  }
  function start() {
    var empty = window.opener && location.href === 'about:blank';
    if (!(everywhere && window === window.top && !empty) && !patterns.some(matches)) return;
    try { run(); }
    catch (e) { console.error('[hook-inject] "' + name + '" failed:', e); }
  }
  if (location.href === 'about:blank') addEventListener('pouch-next-document', start, { once: true });
  start();
})"#;

/// Starts the files again when an empty popup or frame gets its page (Windows).
///
/// WebView2 runs initialization scripts when a window is new. If a page opens a
/// popup or a frame for its own site, Chromium keeps the window of the empty
/// document for the page that follows, with everything the opener has put
/// there, and the scripts would never see the page.
///
/// No event tells that the page has come before its own scripts run. Between
/// the end of the empty document and those scripts, messages are delivered, so
/// one goes back and forth until the document is another.
#[cfg(target_os = "windows")]
pub(crate) const NEXT_DOCUMENT: &str = r#"(function () {
  if (location.href !== 'about:blank' || (window === window.top && !window.opener)) return;
  var empty = document;
  addEventListener('pagehide', function () {
    var channel = new MessageChannel(), rounds = 0;
    channel.port1.onmessage = function () {
      if (document !== empty) dispatchEvent(new Event('pouch-next-document'));
      else if (++rounds < 10000) channel.port2.postMessage(0);
    };
    channel.port2.postMessage(0);
  }, { once: true });
})();"#;

/// The initialization scripts for every window.
pub(crate) fn load() -> Vec<String> {
    // A folder next to where Pouch was started is the last resort, as it is for
    // the config file.
    let usual = user_data_path(UserDataKind::Inject);
    let folder = usual.into_iter().chain([PathBuf::from("inject")]);
    match folder.into_iter().find(|folder| folder.is_dir()) {
        Some(folder) => scan(&folder),
        None => Vec::new(),
    }
}

/// Make scripts from the files in `folder`. They run in the order of their
/// paths, which is the same on every system.
fn scan(folder: &Path) -> Vec<String> {
    info!(target: "hook", "[inject] scanning {}", pretty_path(folder).display());
    let mut files = Vec::new();
    find_files(folder, &mut files);
    files.sort();
    files
        .iter()
        .filter_map(|file| {
            let place = file.strip_prefix(folder).unwrap_or(file).display();
            let place = place.to_string().replace('\\', "/");
            let text = std::fs::read_to_string(file).map_err(|e| e.to_string());
            match text.and_then(|text| script(&place, &text)) {
                Ok(script) => {
                    info!(target: "hook", "[inject] loaded {place}");
                    Some(script)
                }
                Err(reason) => {
                    warn!(target: "hook", "[inject] skipped {place}: {reason}");
                    None
                }
            }
        })
        .collect()
}

/// Collect the `.js` files in `folder` and the folders below it, so that scripts
/// can be sorted by site or by project. Links to folders are left out: one that
/// leads back up would never end.
fn find_files(folder: &Path, files: &mut Vec<PathBuf>) {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) => {
            warn!(target: "hook", "[inject] skipped {}: {e}", pretty_path(folder).display());
            return;
        }
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.is_dir() {
            if path.is_symlink() {
                let path = pretty_path(&path);
                warn!(target: "hook", "[inject] skipped {}: a link to a folder", path.display());
            } else {
                find_files(&path, files);
            }
        } else if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("js"))
        {
            files.push(path);
        }
    }
}

/// What the web view runs in every document for the file `text`, which is at
/// `place` in `inject/`.
fn script(place: &str, text: &str) -> Result<String, String> {
    let mut lines: Vec<&str> = text.trim_start_matches('\u{feff}').lines().collect();
    let header = Header::read(&lines)?;
    let name = header.name.unwrap_or_else(|| place.to_owned());
    // The inspector shows the script under this name. It takes the place of the
    // first line of the header, and no line break comes before the code, so that
    // errors name the line of the file.
    let place = place.replace(|c: char| c.is_whitespace() || c == '"' || c == '\'', "_");
    let source_url = format!("//# sourceURL=inject/{place}");
    lines[header.first_line] = &source_url;
    Ok(format!(
        "{runner}({name}, {everywhere}, {patterns}, function () {{{code}\n}});",
        runner = RUNNER.replace('\n', ""),
        name = serde_json::json!(name),
        everywhere = header.everywhere,
        patterns = serde_json::json!(header.patterns),
        code = lines.join("\n"),
    ))
}

/// What the comment lines from `==UserScript==` to `==/UserScript==` say.
#[derive(Debug, Default, PartialEq)]
struct Header {
    first_line: usize,
    /// For messages in the console.
    name: Option<String>,
    /// There is a bare `@match *`.
    everywhere: bool,
    /// The other `@match` lines as regular expressions.
    patterns: Vec<String>,
}

impl Header {
    fn read(lines: &[&str]) -> Result<Self, String> {
        /// The text of a line that is nothing but a comment.
        fn comment(line: &str) -> Option<&str> {
            line.trim().strip_prefix("//").map(str::trim_start)
        }
        let marker = |marker| move |line: &&str| comment(line) == Some(marker);
        let first_line = lines.iter().position(marker("==UserScript=="));
        let first_line = first_line.ok_or("it has no line \"// ==UserScript==\"")?;
        let lines = &lines[first_line..];
        // Without the closing line, the header ends where the code begins.
        let is_code = |line: &&str| comment(line).is_none() && !line.trim().is_empty();
        let end = lines
            .iter()
            .position(marker("==/UserScript=="))
            .or_else(|| lines.iter().position(is_code));

        let mut header = Self {
            first_line,
            ..Self::default()
        };
        let fields = lines[..end.unwrap_or(lines.len())]
            .iter()
            .filter_map(|line| comment(line)?.strip_prefix('@'))
            .filter_map(|field| field.split_once(char::is_whitespace))
            .map(|(key, value)| (key, value.trim()))
            .filter(|(_, value)| !value.is_empty());
        for (key, value) in fields {
            match (key, value.strip_prefix("regex:")) {
                ("name", _) => header.name = Some(value.to_owned()),
                ("match", Some(pattern)) => header.patterns.push(pattern.trim().to_owned()),
                ("match", None) if value == "*" => header.everywhere = true,
                ("match", None) => header.patterns.push(glob(value)),
                _ => {}
            }
        }
        if !header.everywhere && header.patterns.is_empty() {
            return Err("its header has no @match line".into());
        }
        Ok(header)
    }
}

/// A regular expression for a whole address in which `*` stands for anything.
fn glob(pattern: &str) -> String {
    format!("^{}$", regex::escape(pattern).replace(r"\*", ".*"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = "// ==UserScript==\n";
    const END: &str = "// ==/UserScript==\n";

    fn header(text: &str) -> Result<Header, String> {
        Header::read(&text.lines().collect::<Vec<_>>())
    }

    fn patterns(text: &str) -> Vec<String> {
        header(text).expect("a header").patterns
    }

    #[test]
    fn the_header_names_the_script_and_its_addresses() {
        let text = format!(
            "{START}// @name    my script\n// @grant   none\n// @noframes\n\
             // @match   https://example.com/*\n// @match   regex:^https://(a|b)\\.example\\.com/\n\
             // @run-at  document-start\n{END}run();\n"
        );
        let wanted = Header {
            first_line: 0,
            name: Some("my script".into()),
            everywhere: false,
            patterns: vec![
                glob("https://example.com/*"),
                r"^https://(a|b)\.example\.com/".into(),
            ],
        };
        assert_eq!(header(&text), Ok(wanted));
    }

    #[test]
    fn the_header_may_be_written_carelessly() {
        let text = "//==UserScript==  \r\n//\t@name\tmine \r\n//@match https://example.com/* \r\n\
                    // ==/UserScript== \r\n// @match https://other.example/*\r\n";
        let header = header(text).expect("a header");
        assert_eq!(header.name.as_deref(), Some("mine"));
        assert_eq!(header.patterns, [glob("https://example.com/*")]);
    }

    #[test]
    fn comments_in_the_code_are_not_part_of_the_header() {
        let line = "// @match https://example.com/*\n";
        let other = "// @match https://other.example/*\n";
        let wanted = [glob("https://example.com/*")];
        assert_eq!(patterns(&format!("{START}{line}{END}{other}")), wanted);
        // Without the closing line.
        let text = format!("{START}{line}\nrun();\n{other}");
        assert_eq!(patterns(&text), wanted);
    }

    #[test]
    fn a_star_alone_means_every_page_but_no_frame() {
        let header = header(&format!("{START}// @match *\n{END}")).expect("a header");
        assert!(header.everywhere);
        assert!(header.patterns.is_empty());
    }

    #[test]
    fn a_file_without_addresses_is_left_out() {
        let no_header = "it has no line \"// ==UserScript==\"";
        let no_match = "its header has no @match line";
        for (text, reason) in [
            ("run();".into(), no_header),
            ("// @match https://example.com/*\n".into(), no_header),
            (format!("{START}// @name mine\n{END}"), no_match),
            (format!("{START}// // @match *\n{END}"), no_match),
            (format!("{START}// @match\n{END}"), no_match),
        ] {
            assert_eq!(header(&text), Err(reason.into()), "{text}");
        }
    }

    #[test]
    fn a_star_stands_for_anything() {
        let hits = |pattern: &str, url: &str| {
            let pattern = regex::Regex::new(&glob(pattern)).expect("a regular expression");
            pattern.is_match(url)
        };
        assert!(hits(
            "https://*.example.com/*",
            "https://a.b.example.com/c/d"
        ));
        assert!(!hits("https://*.example.com/*", "https://example.com/"));
        assert!(!hits("https://example.com/", "https://example.com/more"));
        assert!(!hits("https://example.com/*", "https://exampleXcom/"));
        assert!(hits(
            "*/a+b?c=(1)&d=[2]$",
            "https://x.example/a+b?c=(1)&d=[2]$"
        ));
    }

    #[test]
    fn the_code_stands_in_the_script_as_it_is() {
        let text = format!("{START}// @match https://example.com/*\n{END}run(`a\\b`) // done");
        let script = script("my site/it's.js", &text).expect("a script");
        let lines: Vec<&str> = script.lines().collect();
        assert!(lines[0].ends_with(
            "(\"my site/it's.js\", false, [\"^https://example\\\\.com/.*$\"], \
             function () {//# sourceURL=inject/my_site/it_s.js"
        ));
        let rest = [
            "// @match https://example.com/*",
            "// ==/UserScript==",
            "run(`a\\b`) // done",
            "});",
        ];
        assert_eq!(lines[1..], rest);
    }

    #[test]
    fn the_lines_of_the_file_keep_their_numbers() {
        let text = format!("\u{feff}/* mine */\r\n\r\n{START}// @match *\n{END}run();");
        let script = script("a.js", &text).expect("a script");
        let lines: Vec<&str> = script.lines().collect();
        assert!(lines[0].ends_with("function () {/* mine */"));
        assert_eq!(lines[2], "//# sourceURL=inject/a.js");
        assert_eq!(lines[5], "run();");
    }

    #[test]
    fn a_name_cannot_break_out_of_its_quotes() {
        let text = format!("{START}// @name a\"b\\c\n// @match *\n{END}");
        let script = script("a.js", &text).expect("a script");
        assert!(script.contains(r#"("a\"b\\c", true, [], function () {"#));
    }

    #[test]
    fn scripts_are_found_in_all_folders_and_run_in_order() {
        let folder = tempfile::tempdir().expect("a folder");
        let write = |place: &str, text: &str| {
            let file = folder.path().join(place);
            std::fs::create_dir_all(file.parent().expect("a folder")).expect("a folder");
            std::fs::write(file, text).expect("a file");
        };
        let text = format!("{START}// @match *\n{END}");
        for place in ["b.js", "a/deep/c.js", "a/B.JS", "c.user.js"] {
            write(place, &text);
        }
        write("a/README.md", &text);
        write("no header.js", "run();");
        write("not text.js", "");
        std::fs::write(folder.path().join("not text.js"), [0xff, 0xfe]).expect("a file");
        let scripts = scan(folder.path());
        let places: Vec<&str> = scripts
            .iter()
            .filter_map(|script| script.split_once("sourceURL=inject/"))
            .filter_map(|(_, rest)| rest.lines().next())
            .collect();
        assert_eq!(places, ["a/B.JS", "a/deep/c.js", "b.js", "c.user.js"]);
    }

    #[cfg(unix)]
    #[test]
    fn links_to_files_count_but_not_links_to_folders() {
        use std::os::unix::fs::symlink;
        let folder = tempfile::tempdir().expect("a folder");
        let inject = folder.path().join("inject");
        std::fs::create_dir(&inject).expect("a folder");
        let text = format!("{START}// @match *\n{END}");
        std::fs::write(folder.path().join("mine.js"), text).expect("a file");
        symlink("../mine.js", inject.join("linked.js")).expect("a link");
        symlink("..", inject.join("up")).expect("a link");
        symlink("nowhere", inject.join("broken.js")).expect("a link");
        assert_eq!(scan(&inject).len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_read_does_not_stop_the_others() {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().expect("a folder");
        let text = format!("{START}// @match *\n{END}");
        std::fs::write(folder.path().join("a.js"), text).expect("a file");
        let locked = folder.path().join("locked");
        std::fs::create_dir(&locked).expect("a folder");
        let allow = |mode| std::fs::set_permissions(&locked, PermissionsExt::from_mode(mode));
        allow(0o000).expect("a locked folder");
        let scripts = scan(folder.path());
        allow(0o700).expect("an open folder");
        assert_eq!(scripts.len(), 1);
    }

    #[test]
    fn the_scripts_that_come_with_pouch_are_valid() {
        for text in [
            include_str!("../../inject/global.js"),
            include_str!("../../inject/www.leelib.com/leelib.js"),
        ] {
            assert!(header(text).is_ok());
        }
    }
}
