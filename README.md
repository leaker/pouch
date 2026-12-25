[![Build](https://github.com/leaker/pouch/actions/workflows/build.yml/badge.svg?branch=main)](https://github.com/leaker/pouch/actions/workflows/build.yml?query=branch%3Amain)
[![License](https://img.shields.io/github/license/leaker/pouch)](LICENSE)

# Pouch

> Desktop browser for tweaking any site — inject scripts, swap resources, persist overrides.

Pouch turns any web page into a standalone desktop app on macOS and Windows, then lets you stack your own changes on top: drop in a userscript and it runs at `document_start`; change the copy that Pouch keeps of a file and the page gets yours on the next reload. The page keeps its address, its cookies and your login.

## Features

- Run any web page as a standalone desktop app — one entry in a config file, no wrapper code to write.
- Open multiple pages at once; each gets its own window, all sharing the same cookies and storage.
- Inject your own JavaScript with Tampermonkey-style `@match` rules — runs before the page's own scripts.
- Replace the files a page loads (JS, CSS, images, fonts…), just by editing the copies on disk. Pages and JSON too, if you [say so](#replace-served-files-overrides).
- Tweaks survive reloads automatically — no DevTools session to keep open, no rebuild step.
- Skip the cache on chosen hosts or URL patterns (analytics, telemetry, CDNs) so they always hit the network.
- Configure startup URLs, window size, and ignore rules in a single TOML file with inline docs.
- DevTools with F12, and the usual keys of a browser. On macOS, three titlebar buttons open the Pouch folder, reload the page and toggle DevTools.

## Install

### macOS — Homebrew (recommended)

Pouch needs macOS 14 (Sonoma) or later.

```bash
brew install --cask leaker/tap/pouch
```

Updating:

```bash
brew upgrade --cask pouch
```

Versions up to 2.1.3 made your Mac trust a certificate of their own. Newer ones work without it and offer to remove it when they first start. macOS then asks for your password once.

### Windows — Scoop (recommended)

Scoop downloads Pouch through PowerShell as a portable zip — Windows does not flag it with SmartScreen.

```pwsh
scoop bucket add leaker https://github.com/leaker/scoop-bucket
scoop install pouch
```

Updating:

```pwsh
scoop update pouch
```

Scoop installs the portable `pouch.exe`. Pouch does not ship a Windows installer; `scoop update pouch` is the upgrade path.

### Direct download

For users without Homebrew or Scoop, grab the latest build from the [releases page](https://github.com/leaker/pouch/releases/latest).

**Pick one to install:**

- **macOS** — `Pouch-<version>.dmg` (universal binary, signed and notarized)
- **Windows portable** — `Pouch-<version>.exe` (single binary, double-click to run) or `Pouch-<version>.zip` (the same program, zipped)

**Ignore these — they're used by Pouch's built-in updater (macOS only):**

- `Pouch-<version>.app.tar.gz` + `.sig` (macOS update payload)
- `latest.json` (updater channel manifest)

## First run

On launch Pouch reads `hook.conf.toml` and opens every URL listed in `startup_urls` as its own window. The default config opens `https://www.leelib.com` — replace it with the site you actually want.

- **macOS**: if `startup_urls` is empty Pouch pops a native prompt asking for a URL.
- **Windows**: if `startup_urls` is empty Pouch says so and offers to open the folder with the file. Add an address, then start Pouch again.

Press **F12** any time to open DevTools. On macOS, three buttons on the right of the title bar reveal the Pouch data folder in Finder, reload the page and toggle DevTools.

### Keys

| | macOS | Windows |
|---|---|---|
| New window (asks for an address, remembers the last ones) | `Cmd+N` | – |
| Reload the page | `Cmd+R` | `Ctrl+R`, `F5` |
| Reload the page and get everything from the site again, except what you have edited | `Shift+Cmd+R` | `Ctrl+Shift+R`, `Ctrl+F5` |
| Read `hook.conf.toml` again (restarts Pouch) | `Option+Cmd+R` | quit and start again |
| Back, forward | `Cmd+[`, `Cmd+]` | `Alt+Left`, `Alt+Right` |
| Zoom in, zoom out, actual size | `Cmd++`, `Cmd+-`, `Cmd+0` | `Ctrl++`, `Ctrl+-`, `Ctrl+0` |
| Find in the page | `Cmd+F` | `Ctrl+F` |
| Print | `Cmd+P` | `Ctrl+P` |
| DevTools | `F12` (on a MacBook `fn+F12`) | `F12` |
| Reveal the Pouch folder | `Shift+Cmd+O` | – |

Up to version 2.1.3, `Cmd+R` restarted Pouch. If you want that back, or other keys: on macOS, every menu entry can get its own key in System Settings > Keyboard > Keyboard Shortcuts > App Shortcuts.

Links for other apps, such as a mail address or a meeting, open there. Pouch asks first, except for a mail address that you click on macOS.

Downloads go to your Downloads folder. On macOS the title bar shows how far they are, and a file is called `<name>.part` until it is complete.

### First run on Windows after upgrading from v2.0.x

Since v2.1.0, Pouch keeps its data in `%APPDATA%\Pouch\` instead of next to `pouch.exe`. If you put the new `pouch.exe` in place of the old one, its first launch copies your `hook.conf.toml`, `inject/` and `overrides/` there; the old files stay where they are. Scoop gives every version a folder of its own, so copy the three yourself, from `~\scoop\apps\pouch\2.0.1\`.

## Configuration

Pouch reads a single TOML file on launch. On macOS, edit it and choose View → Restart and Reload Config (`Option+Cmd+R`) to apply it. On Windows, quit and relaunch to pick up changes.

| Platform | Path |
|---|---|
| macOS | `~/Library/Application Support/Pouch/hook.conf.toml` |
| Windows | `%APPDATA%\Pouch\hook.conf.toml` |

Pouch writes a fully commented one on first launch and never changes it afterwards — open it in your editor and tweak in place. To get a new copy, delete it and start Pouch again.

### Fields at a glance

- `startup_urls` — the addresses to open at launch, a window for each. The windows share cookies and storage. You can leave out `https://` (`example.com`); a server on your computer or local network then opens with `http` (`localhost:3000`).
- `window_dimensions` — `"inherit"` (default; restore last session's geometry), `"default"` (1280×960), `"maximized"`, `"fullscreen"`, or `{ width = 1600, height = 1000 }`.
- `static_files_only` — whether Pouch stashes only static files: scripts, styles, images, fonts, sound and video. Default `true`: Pouch uses them for as long as the site allows and then asks it for a newer version; pages, data and whatever a site forbids to keep come from the site each time, so most sites work as in any other browser. With `false`, Pouch stashes pages and data as well, for you to edit, and everything stays as it was stashed. See [Replace served files](#replace-served-files-overrides).
- `ignore_urls` — URL patterns Pouch passes through without caching. Useful for analytics endpoints, font CDNs, or anything you don't want sitting in `overrides/`. Four match modes:
  - `suffix` — host suffix including the apex (`{ suffix = "gstatic.com" }` matches both `gstatic.com` and `fonts.gstatic.com`).
  - `wildcard` — host glob; `*` matches one label and does not cross `.` (`{ wildcard = "*.google.com" }` matches `fonts.google.com` but not `google.com`).
  - `url_wildcard` — full-URL glob; `*` matches any characters including `/`. Anchored at both ends.
  - `url_regex` — raw regex against the full URL; you control the anchors.
- `service_workers` — whether pages may use service workers. Default `false`, because a page that loads its files through one may not show what you change in `overrides/`, and on Windows Pouch cannot stash those files either. Set it to `true` for a site that needs them, for example to work offline.
- `updater.auto_check` — whether Pouch looks for updates by itself. Default `true`. See [Updates](#updates).

See the [sample `hook.conf.toml`](hook.conf.toml) at the project root for inline documentation on every field.

If something in the file is wrong, Pouch leaves out only that setting or list entry and tells you at launch which line to correct. Two usual slips: a regular expression belongs in single quotes, and settings other than `auto_check` belong above the line `[updater]`.

## Updates

Pouch looks for a new release on GitHub about five seconds after launch, and again every 24 hours while it is running. You only hear about it if there is one. Choose **Later**, and Pouch does not mention that version for the next 20 hours, however often you start it.

To switch these checks off, set this in `hook.conf.toml`:

```toml
[updater]
auto_check = false
```

### macOS

**Update** downloads the new version while you go on; the title bar shows how far it is. Pouch checks the signature, puts the new version in place and asks before it restarts. Your data in `~/Library/Application Support/Pouch/` stays as it is.

**Check for Updates…** in the Pouch menu looks at once, also with `auto_check = false`.

Pouch cannot update a copy of itself that you opened straight from the disk image or the Downloads folder. Move it to the Applications folder first.

### Windows

Pouch tells you that there is a new version, and you update it yourself:

- **Scoop** — **Copy command** puts `scoop update pouch` on your clipboard. Close Pouch, then paste it in PowerShell: Scoop does not update a program that is running.
- **Portable** (`.exe` or `.zip`) — **Open releases page** opens the page in your browser. Download the new version, close Pouch and replace the file that the message names.

There is no menu on Windows, so with `auto_check = false` Pouch never looks. Have a look at the [releases page](https://github.com/leaker/pouch/releases/latest) from time to time.

## Customize a site

Pouch keeps everything you can tweak inside its data folder:

| Platform | Data folder |
|---|---|
| macOS | `~/Library/Application Support/Pouch/` |
| Windows | `%APPDATA%\Pouch\` |

Use the title bar's reveal-folder button (or `View → Reveal Pouch Folder`, `Cmd+Shift+O` on macOS) to jump straight there.

### Inject your own scripts

Put a `.js` file anywhere under `inject/` and declare which URLs it runs on with a Tampermonkey-style header. Pouch looks through `inject/` with all its folders, so feel free to organize by host, by feature, or however you like — what decides the match is the `@match` line, not the folder name. Replace `example.com` below with the site you want to customize.

```js
// ==UserScript==
// @name   tweak example
// @match  https://www.example.com/*
// ==/UserScript==

(function () {
  console.log('[tweak] running on', location.host);
  // your tweaks here
})();
```

On macOS, reload the page (`Cmd+R`) to run what you have changed or added. On Windows, start Pouch again.

To add styles, use this as the body of the script. It works at once, while the page still has no elements:

```js
const styles = new CSSStyleSheet();
styles.replaceSync(`
  body { background: #111; color: #ddd; }
`);
document.adoptedStyleSheets.push(styles);
```

Rules:

- **`@match`** — required. Glob form by default: `*` matches any characters, crossing `/`. As in Tampermonkey, `https://*.example.com/*` includes `example.com` itself, `*://` is any protocol, and `<all_urls>` is every page and frame. A rule that starts with `*.` names a site as well: `*.example.com`. An address without a path, such as `https://example.com`, is the whole site. Without a port, a rule is for every port of the site: `http://localhost/*` includes `http://localhost:3000/`. Prefix with `regex:` to switch to a real regex (`@match regex:^https://(api|cdn)\.example\.com/`). Multiple `@match` lines are allowed; any one matching triggers the rule. If a script holds something private, such as a token, use the glob form with the whole host name: a page that is out to read your scripts can fool a regex, but not a glob.
- **`@name`** — optional label for messages in the console.
- **No `@match` line** → the file does not run, and Pouch tells you so once. Comment out every `@match` to disable a script temporarily without deleting it.
- Scripts run at **document_start**, before the page's own JavaScript, one after another in the order of their paths. A site's Content Security Policy does not stop them. An error in one script, even a typo, never breaks the others; the inspector's console shows it.
- A frame inside a page only runs the scripts whose `@match` lines match the frame's own address.
- A bare `@match *` is the top-frame startup fallback only. It does not run in iframes; add an explicit iframe URL glob or regex when you want a script to run inside a frame.
- SPA route changes do **not** re-trigger scripts. Hook the History API yourself if you need that.
- Scripts share `window` with the page. When they start, the page has no elements yet: wait for `DOMContentLoaded`, or use a `MutationObserver`.
- Pouch reads `@match` and `@name`. Other lines of a Tampermonkey header, such as `@exclude`, `@include`, `@require`, `@resource`, `@run-at`, `@noframes` or `@grant`, have no effect, and there are no `GM_` functions. The log file names the scripts that have such lines.

A safer default than `@match *` is `@match https://*`, which skips `about:blank` and `data:` frames.

### Replace served files (overrides)

When a page loads a script, a style sheet, an image, a font, a sound or a video for the first time, Pouch stashes it under `overrides/<host>/<path>`, with a small `.meta.json` sidecar holding the original headers. On the next load Pouch serves the file straight from disk — no network request, for as long as the site says that the file can be used.

```
overrides/
  cdn.example.com/
    static/
      bundle.js
      bundle.js.meta.json
      site.css
      site.css.meta.json
```

URLs with a query string get a hashed suffix in the filename: `?v=1` makes `bundle.js` land as `bundle.js.__qs_<8-char-hash>__.js`. Different queries map to different files so a stale signed URL never replaces the live one. The trailing `.js` (or `.css`, `.png`, ...) is repeated so your editor still picks the right syntax highlighting.

Two more names you may come across: when an address is both a page and a folder, like `/blog` and `/blog/post`, whichever comes second is stored as `blog.__file__` or in `blog.__dir__/`. And names of more than 245 characters are shortened to `<beginning>.__cut_<8-char-hash>__.<extension>`.

To customize a response, edit the file on disk and reload. To fall back to the live response, delete the file (and its `.meta.json`) — Pouch will refetch and re-cache on the next load.

To customize a page itself, or data such as JSON, set `static_files_only = false` in `hook.conf.toml`, restart Pouch and open the page once. If the site allows it, the file is then in `overrides/`, too; if not, make it yourself. Pouch always uses the files that you have changed or added, so you can set it back to `true` afterwards.

Once the time for which the site lets a stashed file be used is over, or if the site names none, Pouch asks it whether there is a newer version. If so, it replaces the stashed file, unless you have changed that; your own files stay and answer without asking. On macOS, the stashed file also answers when the site cannot be reached. Files that version 2.1.3 or an older one stashed are not replaced, because Pouch cannot be sure that you have not changed them: the page gets the newer version, the file in `overrides/` stays. To get new ones there, too, delete them or the folder of the site.

If a page looks out of date before that, press `Shift+Cmd+R` (Windows: `Ctrl+Shift+R`): Pouch gets everything again that the page loads while it opens, and replaces the files that you have not changed. With `static_files_only = false`, this is the only way to a newer version: Pouch goes on using what it has stashed, pages and data included. Only for those two, it also asks the site again when your cookies for it have changed, for example because you have signed in.

Hosts and URL patterns listed in `ignore_urls` are fetched but never written to `overrides/`, which is the right setting for analytics endpoints and other things you don't want to freeze.

Some things are never stashed: errors and redirects, answers to anything but `GET`, answers that the site does not want stored (`Cache-Control` with `private`, `no-store`, `no-cache` or `max-age=0`), streams, downloads, and files of more than 512 MB. With `static_files_only = true`, these are not stashed either:

- pages and data, such as HTML, JSON and plain text;
- answers that the site forbids to keep in an older way (`Expires` in the past, `Pragma: no-cache`) or with `Vary: *`;
- scripts, images and the like that the server may have made for this one request: their address does not end like that of a file (`.js`, `.png`), and the site does not say how long they can be kept.

Copies of these from an older version stay in `overrides/`, but Pouch does not use them, unless you have changed them.

If you want to replace one of them and its address has no `?`, make the file yourself. Pages from your own computer (`localhost`, `127.0.0.1`) load without Pouch in between.

Good to know when you make or edit files:

- The address `https://example.com/blog/` is the file `overrides/example.com/blog/index.html`. Without the slash at the end, `https://example.com/blog` is a file called `blog`, with no extension.
- A site with a port has a folder of its own: `http://nas.example:8080/` is `overrides/nas.example_8080/`.
- A file you make yourself needs no sidecar. Save text as UTF-8.
- The first time that Pouch uses one of your files, it adds a line to its [log file](#if-something-goes-wrong): `[overrides] in use: example.com/blog/index.html`. If that line is missing, the page asks for a file with another name, or `ignore_urls` covers the address.
- The sidecar's `forwarded_headers` are the response headers that the page sees. Change them there, or write a sidecar with only the ones you need.
- An empty file blocks a request.
- If the page names a checksum for a file (`integrity="sha384-…"`), the browser refuses your version. Remove that attribute from the page, as described above.
- If a page of another site loads a data file of yours, such as JSON, the file needs this sidecar: `{"forwarded_headers": [["Access-Control-Allow-Origin", "*"]]}`.

On Windows, WebView2 limits what Pouch can reach:

- The page of a frame that belongs to another site, and files loaded by web workers, are not stashed automatically. Put the file in `overrides/` yourself and Pouch serves it.
- When such a frame contains a frame of yet another site, the files in that inner frame are neither stashed nor replaced.

## Move to another computer

Copy `hook.conf.toml`, `inject/` and `overrides/` from the data folder to the one on the other computer. Logins and cookies stay behind; sign in again there.

## If something goes wrong

Pouch writes what it does to `logs/pouch.log` in its data folder, and keeps the log of the run before as `pouch-before.log`. Please [open an issue](https://github.com/leaker/pouch/issues) and attach the log of the run in which it happened. Queries, passwords and your user name are left out, but the log names your scripts, the files you have changed and the sites that had problems, so have a look at it first.

## Uninstall

### macOS (Homebrew)

```bash
brew uninstall --cask pouch         # remove the app only
brew uninstall --cask --zap pouch   # remove the app AND your data
```

> **Warning**: `--zap` moves everything under `~/Library/Application Support/Pouch/` to the Trash — your scripts, `overrides/` and `hook.conf.toml` — and your logins and cookies, too. Take what you want to keep out of the Trash before you empty it. Drop `--zap` to keep your data and reinstall later.

If you never ran a version newer than 2.1.3, a trusted certificate stays in your Keychain. Open Keychain Access, search for "Pouch Root CA", and delete it.

### Windows

- **Scoop**: `scoop uninstall pouch`.
- **Portable**: delete `pouch.exe` (and the surrounding folder if you extracted the zip).

In all cases, your data stays: scripts, `overrides/` and `hook.conf.toml` in `%APPDATA%\Pouch\`, logins and cookies in `%LOCALAPPDATA%\com.leelib.pouch\`. Delete both folders if you want a clean slate.

### Manual install (macOS)

Drag `Pouch.app` to the Trash. If you want to wipe your data, too, remove these from `~/Library/`:

- `Application Support/Pouch` — scripts, `overrides/` and `hook.conf.toml`
- `WebKit/com.leelib.pouch`, `HTTPStorages/com.leelib.pouch` and `Caches/com.leelib.pouch` — logins, cookies and the web view's cache
- `Preferences/com.leelib.pouch.plist` and `Saved Application State/com.leelib.pouch.savedState`

## Build from source

Requires [rustup](https://rustup.rs/), the Tauri CLI (`cargo install tauri-cli --locked`), and the [Tauri v2 prerequisites](https://v2.tauri.app/start/prerequisites/) for your platform. rustup installs the Rust version named in `rust-toolchain.toml` on first use.

```bash
git clone https://github.com/leaker/pouch
cd pouch

cargo dev               # development with hot-reload
cargo start             # run the release binary without bundling
cargo build-app         # release binary into src-tauri/target/release/
cargo bundle            # host-arch bundle (macOS .dmg; quick local check)
cargo bundle-universal  # universal macOS .dmg, matches CI's release artifact
```

See `.cargo/config.toml` for the full alias list.

Before sending a change, run `scripts/check.sh`. It runs the same checks as CI (format, clippy, tests), and from an Apple Silicon Mac it also checks the Windows build. The top of the script lists the tools it needs.

## License

[MIT](LICENSE).
