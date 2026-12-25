[![Build](https://github.com/leaker/pouch/actions/workflows/build.yml/badge.svg?branch=main)](https://github.com/leaker/pouch/actions/workflows/build.yml?query=branch%3Amain)
[![License](https://img.shields.io/github/license/leaker/pouch)](LICENSE)

# Pouch

> Desktop browser for tweaking any site — inject scripts, swap resources, persist overrides.

Pouch turns any web page into a standalone desktop app on macOS and Windows, then lets you stack your own changes on top: drop in a userscript and it runs at `document_start`; save a tweaked copy of any served file and Pouch serves it back on the next reload. Cookies, origin, and session behavior match the live site exactly — you're not rewriting the page, you're layering on top of it.

## Features

- Run any web page as a standalone desktop app — one entry in a config file, no wrapper code to write.
- Open multiple pages at once; each gets its own window, all sharing the same cookies and storage.
- Inject your own JavaScript with Tampermonkey-style `@match` rules — runs before the page's own scripts.
- Replace any served file (JS, CSS, image, HTML…) with a local copy, just by editing the file on disk.
- Tweaks survive reloads automatically — no DevTools session to keep open, no rebuild step.
- Skip the cache on chosen hosts or URL patterns (analytics, telemetry, CDNs) so they always hit the network.
- Configure startup URLs, window size, and ignore rules in a single TOML file with inline docs.
- DevTools available with F12. On macOS, three titlebar buttons add reveal-folder / reload-from-config / toggle-devtools shortcuts.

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

Press **F12** any time to open DevTools. On macOS, the right side of the title bar carries three shortcut buttons — reveal the Pouch data folder in Finder, reload from config (`Cmd+R`), toggle DevTools (`F12`) — and `Cmd+N` opens a "new window" prompt with a URL combobox that remembers recent destinations.

Downloads go to your Downloads folder. On macOS the title bar shows how far they are, and a file is called `<name>.part` until it is complete.

### First run on Windows after upgrading from v2.0.x

Since v2.1.0, Pouch keeps its data in `%APPDATA%\Pouch\` instead of next to `pouch.exe`. If you put the new `pouch.exe` in place of the old one, its first launch copies your `hook.conf.toml`, `inject/` and `overrides/` there; the old files stay where they are. Scoop gives every version a folder of its own, so copy the three yourself, from `~\scoop\apps\pouch\2.0.1\`.

## Configuration

Pouch reads a single TOML file on launch. On macOS, edit it and hit Reload (`Cmd+R`, or View → Reload from Config) to apply. On Windows, quit and relaunch to pick up changes.

| Platform | Path |
|---|---|
| macOS | `~/Library/Application Support/Pouch/hook.conf.toml` |
| Windows | `%APPDATA%\Pouch\hook.conf.toml` |

Pouch writes a fully commented one on first launch and never changes it afterwards — open it in your editor and tweak in place. To get a new copy, delete it and start Pouch again.

### Fields at a glance

- `startup_urls` — the addresses to open at launch, a window for each. The windows share cookies and storage. You can leave out `https://` (`example.com`); a server on your computer or local network then opens with `http` (`localhost:3000`).
- `window_dimensions` — `"inherit"` (default; restore last session's geometry), `"default"` (1280×960), `"maximized"`, `"fullscreen"`, or `{ width = 1600, height = 1000 }`.
- `ignore_urls` — URL patterns Pouch passes through without caching. Useful for analytics endpoints, font CDNs, or anything you don't want sitting in `overrides/`. Four match modes:
  - `suffix` — host suffix including the apex (`{ suffix = "gstatic.com" }` matches both `gstatic.com` and `fonts.gstatic.com`).
  - `wildcard` — host glob; `*` matches one label and does not cross `.` (`{ wildcard = "*.google.com" }` matches `fonts.google.com` but not `google.com`).
  - `url_wildcard` — full-URL glob; `*` matches any characters including `/`. Anchored at both ends.
  - `url_regex` — raw regex against the full URL; you control the anchors.
- `service_workers` — whether pages may use service workers. Default `false`, because a page that loads its files through one may not show what you change in `overrides/`, and on Windows Pouch cannot stash those files either. Set it to `true` for a site that needs them, for example to work offline.
- `updater.auto_check` — whether Pouch silently checks for updates ~5 seconds after launch and again every 24 hours. Default `true`. On macOS, setting it to `false` keeps the "Check for Updates…" menu item available for an on-demand check; on Windows there is no manual entry, so `false` means **no checks at all**.

See the [sample `hook.conf.toml`](hook.conf.toml) at the project root for inline documentation on every field.

If something in the file is wrong, Pouch leaves out only that setting or list entry and tells you at launch which line to correct. Two usual slips: a regular expression belongs in single quotes, and settings other than `auto_check` belong above the line `[updater]`.

## Updates

Pouch checks GitHub for new releases about five seconds after launch and again every 24 hours while the app is running. The check is silent — you only see a prompt if a newer version is published.

You can disable both the post-startup check and the 24-hour re-check in `hook.conf.toml`:

```toml
[updater]
auto_check = false
```

### macOS

The Pouch menu hosts a **Check for Updates…** entry (right after About) for on-demand checks, and the entry remains available even with `auto_check = false`. When you accept the prompt, Pouch downloads the signed update and restarts. Your data in `~/Library/Application Support/Pouch/` is preserved across updates.

### Windows

Pouch runs entirely in the background on Windows — there's no menu, no manual entry point. When the silent check finds a newer release you'll see a dialog automatically:

- **Scoop install** — the dialog offers a **Copy command** button that copies `scoop update pouch` to your clipboard. Paste it in PowerShell to upgrade.
- **Portable** (single `.exe` / `.zip`) — the dialog offers an **Open release page** button that opens the GitHub releases page in your default browser, where you can download the new `Pouch-<version>.exe` or `Pouch-<version>.zip` and replace your existing copy.

Pouch never downloads or installs the update for you on Windows — this avoids broken installs from interrupted downloads and keeps your portable layout intact if you've placed `pouch.exe` somewhere specific.

Because there's no menu fallback on Windows, setting `auto_check = false` disables update checks entirely; in that case visit the [releases page](https://github.com/leaker/pouch/releases/latest) yourself to grab a newer build.

## Customize a site

Pouch keeps everything you can tweak inside its data folder:

| Platform | Data folder |
|---|---|
| macOS | `~/Library/Application Support/Pouch/` |
| Windows | `%APPDATA%\Pouch\` |

Use the title bar's reveal-folder button (or `View → Reveal Pouch Folder`, `Cmd+Shift+O` on macOS) to jump straight there.

### Inject your own scripts

Put a `.js` file anywhere under `inject/` and declare which URLs it runs on with a Tampermonkey-style header. Pouch scans `inject/` recursively at launch, so feel free to organize by host, by feature, or however you like — what decides the match is the `@match` line, not the folder name. Replace `example.com` below with the site you want to customize.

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

Rules:

- **`@match`** — required. Glob form by default (`*` matches any characters, crossing `/`); prefix with `regex:` to switch to a real regex (`@match regex:^https://(api|cdn)\.example\.com/`). Multiple `@match` lines are allowed; any one matching triggers the rule.
- **`@name`** — optional label for messages in the console.
- **No `@match` line** → file is skipped at scan time with a warning. Comment out every `@match` to disable a script temporarily without deleting it.
- Scripts run at **document_start**, before the page's own JavaScript, one after another in the order of their paths. A site's Content Security Policy does not stop them. An error in one script, even a typo, never breaks the others; the inspector's console shows it.
- A frame inside a page only runs the scripts whose `@match` lines match the frame's own address.
- A bare `@match *` is the top-frame startup fallback only. It does not run in iframes; add an explicit iframe URL glob or regex when you want a script to run inside a frame.
- SPA route changes do **not** re-trigger scripts. Hook the History API yourself if you need that.

A safer default than `@match *` is `@match https://*`, which skips `about:blank` and `data:` frames.

### Replace served files (overrides)

The first time Pouch fetches a resource it stashes the response under `overrides/<host>/<path>`, with a small `.meta.json` sidecar holding the original headers. On the next load Pouch serves the file straight from disk — no network request.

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

Hosts and URL patterns listed in `ignore_urls` are fetched but never written to `overrides/`, which is the right setting for analytics endpoints and other things you don't want to freeze.

On Windows, WebView2 limits what Pouch can reach:

- The page of a frame that belongs to another site, and files loaded by web workers, are not stashed automatically. Put the file in `overrides/` yourself and Pouch serves it.
- When such a frame contains a frame of yet another site, the files in that inner frame are neither stashed nor replaced.

## Uninstall

### macOS (Homebrew)

```bash
brew uninstall --cask pouch         # remove the app only
brew uninstall --cask --zap pouch   # remove the app AND your data
```

> **Warning**: `--zap` permanently deletes your inject scripts, overrides cache, and `hook.conf.toml` — everything under `~/Library/Application Support/Pouch/` plus related WebView caches. Back up your `inject/` folder first if you want to keep your work. Drop `--zap` to keep your data and reinstall later.

If you never ran a version newer than 2.1.3, a trusted certificate stays in your Keychain. Open Keychain Access, search for "Pouch Root CA", and delete it.

### Windows

- **Scoop**: `scoop uninstall pouch`.
- **Portable**: delete `pouch.exe` (and the surrounding folder if you extracted the zip).

In all cases, your data in `%APPDATA%\Pouch\` is left in place. Delete that folder manually if you want a clean slate.

### Manual install (macOS)

Drag `Pouch.app` to the Trash. Remove `~/Library/Application Support/Pouch/` if you want to wipe your tweaks too.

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
