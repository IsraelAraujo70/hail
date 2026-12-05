<img src="packaging/icon.svg" width="64" height="64" alt="">

# Voice Browser

A web browser you drive with your voice. Put in an OpenRouter key, then just talk: "open YouTube", "search for flights to Lisbon", "scroll down", "open the second result", "what is this page about?", "go back".

It's a small native Mac app, not Electron: Rust, with its own window drawn by [Rune](https://github.com/anomalyco/rune) on the GPU and each page in the Mac's own WebKit. It looks and behaves like a Mac app: Safari-style toolbar, tabs on top or in a sidebar, a Settings window, light and dark themes, and an assistant panel you can type into.

## Install (macOS)

1. Download `Voice-Browser-macOS.zip` from the latest [release](../../releases/latest) and unzip it.
2. Move **Voice Browser** to Applications. The first time, right-click it → **Open** → **Open** (it isn't notarized yet). After that it updates itself.
3. Allow the microphone when macOS asks.
4. Paste your [OpenRouter key](https://openrouter.ai/keys) in Settings → Assistant (it opens by itself the first time).
5. Optional: Settings → Import brings your Chrome bookmarks, history, passwords and sign-ins.

## Using it

By default it's always listening: speak normally, then pause, and it acts when you stop. Settings → Voice has two other modes, both on a global shortcut (⌥Space by default, works in any app):

- **Toggle**: press the shortcut to start listening, press it again to stop.
- **Push to talk**: hold the shortcut while you speak; letting go sends it at once, with no wait for silence.

When the mic isn't listening, macOS's mic indicator is off. You can also type: the sparkle button (⇧⌘A) opens the assistant panel on the right, where you type requests and read everything it hears, does and says. The status line under the toolbar is the other option.

| Say | It does |
| --- | --- |
| "open hacker news" / "go to gmail" | opens the site |
| "search for …" | Google search, or the site's own search box when you name it |
| "click sign in" / "open the second result" | clicks what you mean on the screen |
| "type hello world" / "search the page for…" | types into the field |
| "scroll down" / "go to the top" / "go back" | navigates |
| "what does this page say?" / "read the first headline" | answers out loud |
| "stop" / "cancel" | stops what it's doing |
| "open YouTube in a new tab" / "switch to tab two" / "close this tab" | tabs |
| "sign me in" | fills the password saved for this site, then signs in |
| "stop listening" / "start listening" | pauses and resumes (also the mic button) |

### Filling forms by voice

Dictate fields by name, one or several per sentence; "next" saves:

> "Title code F A N" → searches the title dropdown and shows FAN1…FAN4, then waits: *"Which Fantastic Four?"*
> "Fantastic Four 1998" (or "fan two") → picks FAN2
> "Issue number twelve" · "grade nine point eight" · "price twenty five dollars"
> "Issue forty two, grade nine point four, price eighteen dollars fifty" (all at once works too)
> "Next" → clicks Save & next

When a partial code matches several titles it never guesses: it asks and leaves the list open until you name one. Spoken numbers become digits. Searchable dropdowns (select2) and plain dropdowns both work. If your site uses its own words (say "next" should click "Commit row"), write that under **Notes for the assistant** in settings.

`examples/stock-entry/` is a stand-in stock-entry form (select2 title search against a server, issue, grade, price) for trying this out: `python3 examples/stock-entry/server.py 8765`, then `cargo run -- --url http://127.0.0.1:8765/`. `tests/fixtures/stock/*.wav` replays a three-comic session against it.

Background talk it can tell isn't meant for it gets ignored. It never types passwords or card numbers itself: "sign me in" fills the password saved for that exact site (from the macOS Keychain) straight into the page, and the model only learns that it was filled. The key button in the address bar does the same.

### The browser

- **Tabs** on top (Safari) or on the side (a Chrome-style strip of site icons that expands into a Safari sidebar), Settings → General. ⌘T, ⌘W, ⌘1–9, ⌃Tab, ⌘L, ⇧⌘L for the sidebar.
- **Start page** with your Favorites and the sites you visit most; the address bar suggests from history and favorites.
- **Import from Chrome** (Settings → Import): bookmarks, history, saved passwords (into the Keychain) and sign-ins (cookies), from any Chrome profile. macOS asks once for permission to read "Chrome Safe Storage".
- **Appearance**: follow the system, or light or dark, plus the macOS accent colors.

## How it works

```
mic ─► voice detection ─► speech to text ─► model picks actions ─► page
       (on device)        OpenRouter         OpenRouter            WebKit
                          parakeet-ultra     DeepSeek V4.1 Flash
```

- Voice detection runs locally and learns the room's noise, so only your speech is sent.
- Each request reads the page (the visible buttons, links and fields plus the visible text) and sends it with what you said. The model answers with tool calls (`navigate`, `click`, `type_text`, `scroll`, `say`…); most requests finish in a single call.
- The model request asks OpenRouter for the fastest provider right now (`provider.sort = throughput`). Measured: ~0.6–1 s to transcribe, ~0.5 s for the model to act.
- The window is a Rune view (toolbar, tabs, sidebar, assistant panel, voice HUD) over the system's sidebar vibrancy, with each tab's WebKit view laid over the hole it leaves for the page (`src/web.rs` keeps those views on the UI thread). The address suggestions open in a small panel above the page. Settings is a second Rune window over the same state. Colors and type sizes live in `src/theme.rs`, where a test holds every text color to WCAG contrast minimums in light and dark.
- Settings live in `~/Library/Application Support/voice-browser/config.json` (readable only by you), history and favorites in `library.json` next to it, saved passwords in one Keychain item (`dev.voicebrowser.app.logins`). `OPENROUTER_API_KEY` in the environment overrides the saved OpenRouter key.

## Providers

The model that drives the browser (Settings → Assistant) and the speech-to-text engine (Settings → Voice) are each picked from a list of providers, independently. Today that list is OpenRouter, the default for both. Provider keys sit in `config.json` under `providers.<id>` (an old top-level `key` is moved to `providers.openrouter.key` on first launch).

To add one, write `src/providers/<name>.rs` with a `PROVIDER` (id, name, the settings it needs, and a chat and/or speech side with default model, model list and a constructor) implementing `ChatProvider` (OpenAI chat-completions shape in and out; translate inside the file) and/or `SpeechProvider` (WAV in, text out), then add it to `REGISTRY` in `src/providers/mod.rs`. The agent loop and the Settings pages need no changes. Providers with an OpenAI-compatible endpoint (Vertex AI has one) can reuse `OpenAiCompat` from `openrouter.rs`.

## Develop

```sh
cargo run                      # needs a mic; signs the binary first (scripts/run-signed.sh) so permissions survive rebuilds
cargo run -- url1 url2         # opens each URL in a tab
cargo test
cargo run -- --simulate tests/fixtures/*.wav   # feeds recorded commands instead of the mic, then quits
cargo run -- --url http://127.0.0.1:8765/ --simulate tests/fixtures/stock/*.wav   # the stock-entry session
scripts/bundle-macos.sh        # builds dist/Voice Browser.app (universal) on a Mac
target/debug/voice-browser --rune --snap out.png --scene side-panel   # draws the window headless (debug builds; scenes in src/ui.rs)
```

macOS only. (It used to compile on Linux, but the page never sat in the right place there.) The toolchain is pinned in `rust-toolchain.toml` to the one Rune needs; `VOICE_BROWSER_BACKGROUND=1` opens the window without taking focus from the app you're in (a `--simulate` run always does).

## Releases and auto-update

Every push to `main` publishes the next patch release (`.github/workflows/release.yml`) with `Voice-Browser-macOS.zip`. The app checks GitHub Releases, downloads the new zip next to the installed `Voice Browser.app`, verifies GitHub's SHA-256 and that the new app is signed by the **same identity** as the running one, then swaps it in and relaunches. The old app is kept until the new one confirms its window is up; if it quits first, the old one is put back. The module is `src/updater.rs`; hidden flags `--check-update` and `--self-update` drive it from a terminal. `VOICE_BROWSER_UPDATE_TAG=v0.1.1-rc.N` opts a run into a specific prerelease. While the repo is private, requests use `GH_TOKEN`/`GITHUB_TOKEN` or `gh auth token`; the token only goes to api.github.com.

### Release signing

Releases are signed with a self-signed certificate, "Voice Browser Release", so the microphone permission and Keychain access survive updates (ad-hoc signatures change on every build, and an ad-hoc app refuses to auto-update). CI imports it from the secrets `VB_SIGNING_P12_BASE64` / `VB_SIGNING_P12_PASSWORD`. Local builds of `scripts/bundle-macos.sh` use `~/Library/Keychains/voice-browser-signing.keychain-db`, whose password sits in the login keychain (service `voice-browser-signing-keychain`), so signing never prompts. **That keychain file is the only backup of the identity: if it is lost, the next release is signed by a different identity and existing installs cannot auto-update to it (they must be reinstalled by hand).** Without the identity the script falls back to ad-hoc with a warning.
