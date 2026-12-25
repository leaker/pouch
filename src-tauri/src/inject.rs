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
//! - `@match` is glob (`*` matches anything) or `regex:<pattern>` prefix. The
//!   two forms that everyone knows from Tampermonkey mean the same here, see
//!   [`globs`].
//! - Missing `@match` ⇒ leave the file out and say so (no implicit "match all").
//! - Empty / missing `inject/` ⇒ no initialization script (zero overhead).
//! - An error in one file, even one of syntax, does not stop the others.
//! - `@grant` / `@require` / `@run-at` / `@noframes` / `@version` and other
//!   Tampermonkey extensions are intentionally **not** parsed; lines starting
//!   with `// @<word>` we don't recognise are ignored, which lets the user
//!   paste typical userscripts without us erroring out. The log names those
//!   that a script may rely on.
//! - A bare `@match *` is treated as the top-frame startup fallback. It does
//!   not match subframes; iframe rules must name the iframe URL explicitly
//!   (glob or regex) so the default sample script does not run once per frame.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use tracing::{debug, info, warn};

use crate::util::{pretty_path, user_data_path, UserDataKind};

/// Runs the code of a file if the document has an address that the file is for.
///
/// A popup begins as an empty document, `about:blank`. A bare `@match *` waits
/// there for the page, see [`NEXT_DOCUMENT`]; the window can be the same for
/// both, and the file would run in it twice.
///
/// A page that opens a popup or a frame of its own site can change the built-in
/// functions there before this runs, and it must not get hold of files that are
/// for other sites. So:
/// - Addresses are compared with a glob without calling any function, and
///   `location.href` cannot be changed.
/// - The code is strict. A function that it calls could otherwise reach the
///   caller and its arguments, and with them the text of the file.
///
/// Regular expressions need the built-in functions. A page that replaces them
/// can make a file with `regex:` run.
const RUNNER: &str = r#"(function (name, everywhere, globs, expressions, run) {
  'use strict';
  var Expression = RegExp, exec = Expression.prototype.exec, apply = Reflect.apply;
  function fits(glob, site, text) {
    var g = 0, t = 0, star = -1, taken = 0, c;
    while (t < text.length) {
      if (g < glob.length && glob[g] === '*') { star = g++; taken = t; }
      else if (g < glob.length && glob[g] === text[t]) { g++; t++; }
      else {
        if (star < 0) return false;
        c = text[taken];
        if (star < site && (c === ':' || c === '/' || c === '?' || c === '#' || c === '@')) return false;
        g = star + 1; t = ++taken;
      }
    }
    while (g < glob.length && glob[g] === '*') g++;
    return g === glob.length;
  }
  function matches() {
    var address = location.href, i;
    if (everywhere && window === window.top && !(window.opener && address === 'about:blank')) return true;
    for (i = 0; i < globs.length; i++) if (fits(globs[i][0], globs[i][1], address)) return true;
    for (i = 0; i < expressions.length; i++) {
      try { if (apply(exec, new Expression(expressions[i]), [address])) return true; }
      catch (e) { console.error('[hook-inject] "' + name + '": bad regular expression', expressions[i], e); }
    }
    return false;
  }
  function start() {
    if (!matches()) return;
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

/// What is in `inject/`.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Scripts {
    /// The initialization scripts for every window.
    pub(crate) sources: Vec<String>,
    /// The files they are made from.
    files: Vec<String>,
    /// Files that are left out, and why.
    unused: Vec<(String, Unused)>,
    /// The other files with lines in the header that have no effect.
    ignored: Vec<(String, Vec<String>)>,
}

/// Why a file does not run.
#[derive(Debug, PartialEq)]
enum Unused {
    /// The user has commented out its `@match` lines.
    SwitchedOff,
    /// Something that the user should hear of.
    Mistake(String),
}

impl From<&str> for Unused {
    fn from(mistake: &str) -> Self {
        Self::Mistake(mistake.to_owned())
    }
}

impl Scripts {
    /// Write to the log what became of each file.
    pub(crate) fn log(&self) {
        for file in &self.files {
            info!(target: "hook", "[inject] loaded {file}");
        }
        for (file, lines) in &self.ignored {
            let lines = lines.join(", ");
            warn!(target: "hook", "[inject] {file} may not work: Pouch does not know {lines}");
        }
        for (file, reason) in &self.unused {
            match reason {
                Unused::SwitchedOff => info!(target: "hook", "[inject] {file} is switched off"),
                Unused::Mistake(what) => warn!(target: "hook", "[inject] skipped {file}: {what}"),
            }
        }
    }

    /// The files that do not run although the user may expect it.
    pub(crate) fn mistakes(&self) -> Vec<String> {
        let mistakes = self.unused.iter();
        mistakes
            .filter_map(|(file, reason)| match reason {
                Unused::SwitchedOff => None,
                Unused::Mistake(what) => Some(format!("{file}: {what}")),
            })
            .collect()
    }
}

pub(crate) fn load() -> Scripts {
    // A folder next to where Pouch was started is the last resort, as it is for
    // the config file.
    let usual = user_data_path(UserDataKind::Inject);
    let folder = usual.into_iter().chain([PathBuf::from("inject")]);
    match folder.into_iter().find(|folder| folder.is_dir()) {
        Some(folder) => scan(&folder),
        None => Scripts::default(),
    }
}

/// Make scripts from the files in `folder`. They run in the order of their
/// paths, which is the same on every system.
fn scan(folder: &Path) -> Scripts {
    debug!(target: "hook", "[inject] scanning {}", pretty_path(folder).display());
    let mut scripts = Scripts::default();
    let mut files = Vec::new();
    // The names in messages, with the same slashes on every system.
    let place = |path: &Path| {
        let place = path.strip_prefix(folder).unwrap_or(path);
        if place.as_os_str().is_empty() {
            return "inject".to_owned();
        }
        place.display().to_string().replace('\\', "/")
    };
    find_files(folder, &mut files, &mut |path, reason| {
        scripts.unused.push((place(path), Unused::Mistake(reason)));
    });
    files.sort();
    for file in files {
        let place = place(&file);
        let text = std::fs::read_to_string(&file).map_err(|e| match e.kind() {
            ErrorKind::InvalidData => "it is not saved as UTF-8 text".into(),
            _ => Unused::Mistake(e.to_string()),
        });
        match text.and_then(|text| script(&place, &text)) {
            Ok((source, ignored)) => {
                scripts.sources.push(source);
                if !ignored.is_empty() {
                    scripts.ignored.push((place.clone(), ignored));
                }
                scripts.files.push(place);
            }
            Err(reason) => scripts.unused.push((place, reason)),
        }
    }
    scripts
}

/// Collect the `.js` files in `folder` and the folders below it, so that scripts
/// can be sorted by site or by project. Links to folders are left out: one that
/// leads back up would never end. `skip` hears of what is left out, and why.
fn find_files(folder: &Path, files: &mut Vec<PathBuf>, skip: &mut impl FnMut(&Path, String)) {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) => return skip(folder, e.to_string()),
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.is_dir() {
            if path.is_symlink() {
                skip(&path, "it is a link to a folder".into());
            } else {
                find_files(&path, files, skip);
            }
        } else if let Some(extension) = path.extension() {
            if extension.eq_ignore_ascii_case("js") {
                files.push(path);
            } else if extension.eq_ignore_ascii_case("css") {
                // Some similar tools take style sheets.
                skip(
                    &path,
                    "Pouch only runs .js files. A script can add styles, see README.md".into(),
                );
            }
        }
    }
}

/// What the web view runs in every document for the file `text`, which is at
/// `place` in `inject/`, and the lines of its header that have no effect.
fn script(place: &str, text: &str) -> Result<(String, Vec<String>), Unused> {
    let mut lines: Vec<&str> = text.trim_start_matches('\u{feff}').lines().collect();
    let header = Header::read(&lines)?;
    let name = header.name.unwrap_or_else(|| place.to_owned());
    // The inspector shows the script under this name. It takes the place of the
    // first line of the header, and no line break comes before the code, so that
    // errors name the line of the file.
    let place = place.replace(|c: char| c.is_whitespace() || c == '"' || c == '\'', "_");
    let source_url = format!("//# sourceURL=inject/{place}");
    lines[header.first_line] = &source_url;
    let globs: Vec<_> = header.globs.iter().flat_map(|rule| globs(rule)).collect();
    let source = format!(
        "{runner}({name}, {everywhere}, {globs}, {expressions}, function () {{{code}\n}});",
        runner = RUNNER.replace('\n', ""),
        name = serde_json::json!(name),
        everywhere = header.everywhere,
        globs = serde_json::json!(globs),
        expressions = serde_json::json!(header.expressions),
        code = lines.join("\n"),
    );
    Ok((source, header.ignored))
}

/// What [`RUNNER`] compares an address with, for a `@match` line without
/// `regex:`. The number says how many characters at the start name the site. A
/// `*` among them stands for a part of the protocol or of the host name, any
/// other `*` for anything.
///
/// - `*://` is any protocol.
/// - `https://*.example.com/` is `example.com` and all hosts below it.
/// - `<all_urls>` is every address that has a protocol.
/// - `https://example.com` is the whole site.
/// - A host without a port is that host with any port.
/// - `example.com` and `*.example.com` are the same with any protocol.
///
/// Otherwise `https://other.example/?://www.example.com/` would get the scripts
/// for `*://www.example.com/*`, and so would a frame of that site with
/// `about:blank#://www.example.com/`.
fn globs(rule: &str) -> Vec<(String, usize)> {
    // JavaScript counts in UTF-16.
    let length = |text: &str| text.encode_utf16().count();
    // Such as `*example*`: whatever has that in it.
    let is_text = rule.starts_with('*') && !rule.starts_with("*.");
    let is_page_of_no_site = ["about:", "blob:", "data:"]
        .iter()
        .any(|protocol| rule.starts_with(protocol));
    let (protocol, rest) = match rule.split_once("://") {
        Some(parts) => parts,
        None if rule == "<all_urls>" => ("*", "*"),
        None if is_text || is_page_of_no_site => return vec![(rule.to_owned(), 0)],
        None => ("*", rule),
    };
    let whole_site = !rest.contains('/') && !rest.ends_with('*');
    let rest = &format!("{rest}{}", if whole_site { "/*" } else { "" });
    let Some((host, path)) = rest.split_once('/') else {
        return vec![(format!("{protocol}://{rest}"), length(protocol))];
    };
    // `[::1]` has colons of its own.
    let has_port = host.rsplit(']').next().is_some_and(|end| end.contains(':'));
    let domain = host.strip_prefix("*.");
    let mut globs = Vec::new();
    for host in [host].into_iter().chain(domain) {
        let site = format!("{protocol}://{host}");
        let named = if domain.is_some() { &site } else { protocol };
        globs.push((format!("{site}/{path}"), length(named)));
        if !has_port && !host.ends_with('*') {
            let site = format!("{site}:*");
            globs.push((format!("{site}/{path}"), length(&site)));
        }
    }
    globs
}

/// What the comment lines from `==UserScript==` to `==/UserScript==` say.
#[derive(Debug, Default, PartialEq)]
struct Header {
    first_line: usize,
    /// For messages in the console.
    name: Option<String>,
    /// There is a bare `@match *`.
    everywhere: bool,
    /// The other `@match` lines, in which `*` stands for anything.
    globs: Vec<String>,
    /// The `@match` lines with `regex:`.
    expressions: Vec<String>,
    /// Lines that mean something to Tampermonkey, one of each kind.
    ignored: Vec<String>,
}

impl Header {
    fn read(lines: &[&str]) -> Result<Self, Unused> {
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
        let lines = &lines[..end.unwrap_or(lines.len())];
        let fields = lines
            .iter()
            .filter_map(|line| comment(line)?.strip_prefix('@'))
            .map(|field| field.split_once(char::is_whitespace).unwrap_or((field, "")))
            .map(|(key, value)| (key, value.trim()));
        let mut seen = HashSet::new();
        for (key, value) in fields {
            match (key, value.strip_prefix("regex:")) {
                ("noframes", _) => header.ignored.push("@noframes".to_owned()),
                _ if value.is_empty() => {}
                ("name", _) => header.name = Some(value.to_owned()),
                ("match", Some(pattern)) => header.expressions.push(pattern.trim().to_owned()),
                ("match", None) if value == "*" => header.everywhere = true,
                ("match", None) => header.globs.push(value.to_owned()),
                ("grant", _) if value == "none" => {}
                ("run-at", _) if value == "document-start" => {}
                ("grant" | "run-at", _) if seen.insert(key) => {
                    header.ignored.push(format!("@{key} {value}"));
                }
                ("exclude" | "exclude-match" | "include" | "require" | "resource", _)
                    if seen.insert(key) =>
                {
                    header.ignored.push(format!("@{key}"));
                }
                _ => {}
            }
        }
        if !header.everywhere && header.globs.is_empty() && header.expressions.is_empty() {
            let mut comments = lines.iter().filter_map(|line| comment(line));
            let switched_off = |line| comment(line).is_some_and(|line| line.starts_with("@match"));
            return Err(if comments.clone().any(switched_off) {
                Unused::SwitchedOff
            } else if comments.any(|line| line.starts_with("@include")) {
                "its header has no @match line, and Pouch does not know @include".into()
            } else {
                "its header has no @match line".into()
            });
        }
        Ok(header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = "// ==UserScript==\n";
    const END: &str = "// ==/UserScript==\n";

    fn header(text: &str) -> Result<Header, Unused> {
        Header::read(&text.lines().collect::<Vec<_>>())
    }

    fn rules(text: &str) -> Vec<String> {
        header(text).expect("a header").globs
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
            globs: vec!["https://example.com/*".into()],
            expressions: vec![r"^https://(a|b)\.example\.com/".into()],
            ignored: vec!["@noframes".into()],
        };
        assert_eq!(header(&text), Ok(wanted));
    }

    #[test]
    fn lines_that_have_no_effect_are_named_once() {
        let text = format!(
            "{START}// @version 1\n// @match *\n// @require https://a.example/1.js\n\
             // @require https://a.example/2.js\n// @grant GM_addStyle\n// @grant GM_log\n\
             // @run-at document-idle\n// @exclude\n{END}"
        );
        let ignored = header(&text).expect("a header").ignored;
        let wanted = ["@require", "@grant GM_addStyle", "@run-at document-idle"];
        assert_eq!(ignored, wanted);
    }

    #[test]
    fn the_header_may_be_written_carelessly() {
        let text = "//==UserScript==  \r\n//\t@name\tmine \r\n//@match https://example.com/* \r\n\
                    // ==/UserScript== \r\n// @match https://other.example/*\r\n";
        let header = header(text).expect("a header");
        assert_eq!(header.name.as_deref(), Some("mine"));
        assert_eq!(header.globs, ["https://example.com/*"]);
    }

    #[test]
    fn comments_in_the_code_are_not_part_of_the_header() {
        let line = "// @match https://example.com/*\n";
        let other = "// @match https://other.example/*\n";
        let wanted = ["https://example.com/*"];
        assert_eq!(rules(&format!("{START}{line}{END}{other}")), wanted);
        // Without the closing line.
        let text = format!("{START}{line}\nrun();\n{other}");
        assert_eq!(rules(&text), wanted);
    }

    #[test]
    fn a_star_alone_means_every_page_but_no_frame() {
        let header = header(&format!("{START}// @match *\n{END}")).expect("a header");
        assert!(header.everywhere);
        assert!(header.globs.is_empty() && header.expressions.is_empty());
    }

    #[test]
    fn a_file_without_addresses_is_left_out() {
        let no_header = "it has no line \"// ==UserScript==\"";
        let no_match = "its header has no @match line";
        for (text, reason) in [
            ("run();".into(), no_header),
            ("// @match https://example.com/*\n".into(), no_header),
            (format!("{START}// @name mine\n{END}"), no_match),
            (format!("{START}// @match\n{END}"), no_match),
        ] {
            assert_eq!(header(&text), Err(reason.into()), "{text}");
        }
        let text = format!("{START}// @include https://example.com/*\n{END}");
        let Err(Unused::Mistake(reason)) = header(&text) else {
            panic!("a header without @match");
        };
        assert!(reason.contains("@include"), "{reason}");
    }

    #[test]
    fn a_file_can_be_switched_off_without_a_message() {
        for line in ["// // @match *", "//// @match https://example.com/*"] {
            let text = format!("{START}{line}\n{END}run();");
            assert_eq!(header(&text), Err(Unused::SwitchedOff), "{line}");
        }
        let unused = vec![
            ("off.js".to_owned(), Unused::SwitchedOff),
            ("notes.js".to_owned(), "it is empty".into()),
        ];
        let scripts = Scripts {
            unused,
            ..Scripts::default()
        };
        assert_eq!(scripts.mistakes(), ["notes.js: it is empty"]);
    }

    #[test]
    fn a_style_sheet_is_a_mistake_but_not_other_files() {
        let folder = tempfile::TempDir::new().unwrap();
        for name in ["dark.CSS", "notes.txt", "data.json", "script"] {
            std::fs::write(folder.path().join(name), "x").unwrap();
        }
        let expected =
            ["dark.CSS: Pouch only runs .js files. A script can add styles, see README.md"];
        assert_eq!(scan(folder.path()).mistakes(), expected);
    }

    /// The addresses at which a file with this `@match` line runs, found out by
    /// running its script.
    #[cfg(target_os = "macos")]
    fn runs_at(rule: &str, addresses: &[&str]) -> Vec<bool> {
        runs_at_after("", rule, addresses)
    }

    /// The same in a window where a page has run the code `before`.
    #[cfg(target_os = "macos")]
    fn runs_at_after(before: &str, rule: &str, addresses: &[&str]) -> Vec<bool> {
        let text = format!("{START}// @match {rule}\n{END}ran = true;");
        let (script, _) = script("a.js", &text).expect("a script");
        let program = format!(
            "var window = {{}}, location, ran; window.top = window;
             var console = {{ error: function () {{}} }};
             function addEventListener() {{}}
             {before}
             JSON.stringify({addresses}.map(function (href) {{
               ran = false; location = {{ href: href }};
               {script}
               return ran;
             }}));",
            addresses = serde_json::json!(addresses),
        );
        let output = std::process::Command::new("/usr/bin/osascript")
            .args(["-l", "JavaScript", "-e", &program])
            .output()
            .expect("osascript");
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)))
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_star_stands_for_anything() {
        for (rule, hits, misses) in [
            (
                "https://*.example.com/*",
                &[
                    "https://a.b.example.com/c/d",
                    "https://a.example.com/",
                    "https://example.com/c",
                ][..],
                &[
                    "https://aXexample.com/",
                    "https://a.example.com",
                    "http://a.example.com/",
                    "https://other.example/a.example.com/",
                    "https://other.example/?.example.com/",
                    "https://a.example.com.other.example/",
                ][..],
            ),
            (
                "*://*.example.com/*",
                &["https://a.example.com/", "http://example.com/b"],
                &[
                    "https://other.example/https://a.example.com/",
                    "https://other.example/?://example.com/",
                    "about:blank#://a.example.com/",
                    "https://user:.example.com/",
                    "https://example.com:x@other.example/",
                ],
            ),
            (
                "*://www.example.com/a*c",
                &[
                    "https://www.example.com/abc",
                    "http://www.example.com/a/b/c",
                ],
                &[
                    "https://other.example/?://www.example.com/abc",
                    "about:blank?://www.example.com/abc",
                    "about:blank#x://www.example.com/abc",
                    "data:,x://www.example.com/abc",
                    "blob:https://www.example.com/abc",
                ],
            ),
            (
                "<all_urls>",
                &["https://example.com/", "http://localhost:3000/a"],
                &["about:blank", "about:blank#://a.example.com/"],
            ),
            (
                "https://example.com",
                &["https://example.com/", "https://example.com/a?b"],
                &["https://example.com.other.example/", "http://example.com/"],
            ),
            (
                "*://*.example.com",
                &["https://example.com/", "http://a.example.com/b"],
                &["https://example.com.other.example/"],
            ),
            (
                "http://localhost/a*",
                &["http://localhost/a", "http://localhost:3000/ab"],
                &[
                    "http://localhost:3000/b",
                    "http://localhost.other.example/a",
                    "http://localhost:x@other.example/a",
                    "http://localhost:3000@other.example/a",
                    "http://localhost:3000?/a",
                ],
            ),
            (
                "http://localhost:3000/*",
                &["http://localhost:3000/"],
                &["http://localhost/", "http://localhost:4000/"],
            ),
            (
                "http://[::1]/",
                &["http://[::1]/", "http://[::1]:3000/"],
                &["http://[::1:2]/"],
            ),
            (
                "http://[::1]:3000/",
                &["http://[::1]:3000/"],
                &["http://[::1]/", "http://[::1]:4000/"],
            ),
            (
                "localhost:3000",
                &["http://localhost:3000/", "http://localhost:3000/a"],
                &[
                    "http://localhost:30000/",
                    "https://a.example/localhost:3000/",
                ],
            ),
            (
                "www.example.com/a*",
                &["https://www.example.com/ab", "http://www.example.com/a"],
                &["https://www.example.com/b"],
            ),
            (
                "*.example.com",
                &["https://a.example.com/", "https://example.com/b"],
                &[
                    "https://other.example/a.example.com/",
                    "https://other.example/?a.example.com",
                    "https://other.example/#.example.com",
                    "about:blank#a.example.com",
                ],
            ),
            (
                "*.example.com/a*",
                &["https://a.example.com/ab", "http://example.com/a"],
                &[
                    "https://a.example.com/b",
                    "https://other.example/?.example.com/a",
                ],
            ),
            (
                "*example*",
                &["https://example.com/", "https://a.test/?example"],
                &["https://a.test/"],
            ),
            ("about:blank", &["about:blank"], &["about:blank#a"]),
            (
                "https://*/a",
                &["https://x.example/a", "https://x.example/b/a"],
                &["https://x.example/ab"],
            ),
            (
                "https://example.com/",
                &["https://example.com/"],
                &[
                    "https://example.com/more",
                    "https://example.com",
                    "xhttps://example.com/",
                ],
            ),
            (
                "*/a+b?c=(1)&d=[2]$",
                &["https://x.example/a+b?c=(1)&d=[2]$", "/a+b?c=(1)&d=[2]$"],
                &[
                    "https://x.example/aab?c=(1)&d=[2]$",
                    "https://x.example/a+b?c=(1)&d=[2]$$",
                ],
            ),
            (
                "*ab*abc**",
                &["ababc", "xabxxababcx", "aababcabc"],
                &["abc", "ababd", "ab*", ""],
            ),
            ("**", &["", "https://example.com/", "about:blank"], &[]),
            (
                r"regex:^https://(a|b)\.example\.com/",
                &["https://a.example.com/", "https://b.example.com/c"],
                &["https://c.example.com/", "xhttps://a.example.com/"],
            ),
            ("regex:(", &[], &["https://example.com/", "("]),
        ] {
            assert_eq!(
                runs_at(rule, hits),
                vec![true; hits.len()],
                "{rule}: {hits:?}"
            );
            assert_eq!(
                runs_at(rule, misses),
                vec![false; misses.len()],
                "{rule}: {misses:?}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_page_gets_no_files_that_are_for_other_sites() {
        // It says yes to every comparison and looks at the function that asks.
        let spy = "RegExp.prototype.exec = RegExp.prototype.test = function () {
                       var asking = arguments.callee.caller;
                       if (asking) throw new Error('read: ' + asking);
                       return [''];
                   };";
        let mine = &["https://mine.example/"][..];
        assert_eq!(runs_at_after(spy, "https://other.example/*", mine), [false]);
        // What a regular expression cannot prevent, so that the text above
        // RUNNER stays true.
        assert_eq!(runs_at_after(spy, "regex:^https://other", mine), [true]);
    }

    #[test]
    fn the_code_stands_in_the_script_as_it_is() {
        let text = format!("{START}// @match https://example.com/*\n{END}run(`a\\b`) // done");
        let (script, _) = script("my site/it's.js", &text).expect("a script");
        let lines: Vec<&str> = script.lines().collect();
        assert!(lines[0].ends_with(
            "(\"my site/it's.js\", false, \
             [[\"https://example.com/*\",5],[\"https://example.com:*/*\",21]], [], \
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
        let (script, _) = script("a.js", &text).expect("a script");
        let lines: Vec<&str> = script.lines().collect();
        assert!(lines[0].ends_with("function () {/* mine */"));
        assert_eq!(lines[2], "//# sourceURL=inject/a.js");
        assert_eq!(lines[5], "run();");
    }

    #[test]
    fn a_name_cannot_break_out_of_its_quotes() {
        let text = format!("{START}// @name a\"b\\c\n// @match *\n{END}");
        let (script, _) = script("a.js", &text).expect("a script");
        assert!(script.contains(r#"("a\"b\\c", true, [], [], function () {"#));
    }

    fn names(unused: &[(String, Unused)]) -> Vec<&str> {
        unused.iter().map(|(name, _)| name.as_str()).collect()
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
        assert_eq!(
            scripts.files,
            ["a/B.JS", "a/deep/c.js", "b.js", "c.user.js"]
        );
        assert_eq!(scripts.sources.len(), 4);
        assert!(scripts.sources[1].contains("sourceURL=inject/a/deep/c.js\n"));
        assert_eq!(names(&scripts.unused), ["no header.js", "not text.js"]);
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
        let scripts = scan(&inject);
        assert_eq!(scripts.files, ["linked.js"]);
        let mut unused = names(&scripts.unused);
        unused.sort_unstable();
        assert_eq!(unused, ["broken.js", "up"]);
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
        assert_eq!(scripts.files, ["a.js"]);
        assert_eq!(names(&scripts.unused), ["locked"]);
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
